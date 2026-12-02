use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_object_index::{
    Commit,
    citation::{BindingOutcome, verify_binding_with_value},
};
use covalence_cas_trait::Cas;
use covalence_lib_cid::Codec;
use covalence_lib_dasl::Value;

use super::{Arena, Entity, Row, Rows, object_id_for_slug, read_rows};
use crate::{
    AtCutCitation, EntityRef, Error, ObjectId, Operation,
    artifact::{body_text, inline_body, verify_artifact_with_budget},
    indexes::{self, IndexKind},
    invalid,
    model::*,
    parse_inline_refs,
    validation::{edge_key, split_selector},
    wire,
};

type Dedup = BTreeMap<(IndexKind, String), BTreeSet<ObjectId>>;

fn dedup_keys(entity: &Entity) -> Vec<(IndexKind, String)> {
    let slug = format!("{}:{}", entity.kind().label(), entity.slug());
    let mut keys = vec![(IndexKind::Slug, slug)];
    if let Entity::Work(work) = entity {
        keys.extend(
            indexes::work_keys(work)
                .into_iter()
                .filter(|(kind, _)| *kind != IndexKind::ArtifactSha256),
        );
    }
    keys
}

fn insert_keys(
    dedup: &mut Dedup,
    keys: impl IntoIterator<Item = (IndexKind, String)>,
    id: ObjectId,
) {
    for key in keys {
        dedup.entry(key).or_default().insert(id);
    }
}

impl Arena {
    /// Apply all manifest changes to this head as one immutable commit.
    ///
    /// A batch that leaves records and relations unchanged returns the original head.
    pub fn commit_batch(&self, batch: BatchManifest) -> Result<Self, Error> {
        let mut state = self.state.clone();
        let mut rows = read_rows(self.cas.clone(), &state, self.domain())?;
        let mut dedup = Dedup::new();
        for (id, row) in &rows {
            insert_keys(&mut dedup, dedup_keys(&row.entity), *id);
        }

        let mut remaining_xorb_bytes = u64::MAX;
        let mut works = batch.works;
        for work in &mut works {
            work.external_ids.normalize()?;
            for artifact in &work.artifacts {
                verify_artifact_with_budget(self.cas.clone(), artifact, &mut remaining_xorb_bytes)?;
            }
        }
        let entities = works
            .into_iter()
            .map(|w| Entity::Work(Box::new(w)))
            .chain(batch.notes.into_iter().map(|n| Entity::Note(Box::new(n))))
            .chain(
                batch
                    .distillations
                    .into_iter()
                    .map(|d| Entity::Distillation(Box::new(d))),
            )
            .chain(
                batch
                    .collections
                    .into_iter()
                    .map(|c| Entity::Collection(Box::new(c))),
            );
        let mut changed = BTreeSet::new();
        let mut previous_refs = BTreeMap::new();
        let mut texts = BTreeMap::new();
        for mut entity in entities {
            let keys = dedup_keys(&entity);
            let candidates: BTreeSet<_> = keys
                .iter()
                .filter_map(|k| dedup.get(k))
                .flatten()
                .copied()
                .collect();
            if candidates.len() > 1 {
                return Err(invalid("identifiers match different works"));
            }
            let id = if let Some(&id) = candidates.first() {
                id
            } else {
                let id = object_id_for_slug(entity.kind(), entity.slug());
                if rows.contains_key(&id) {
                    return Err(invalid("derived object identity is already in use"));
                }
                id
            };
            let old = rows.get(&id);
            if let Some(old) = old {
                if old.entity.kind() != entity.kind() {
                    return Err(invalid("object identity belongs to a different family"));
                }
                previous_refs
                    .entry(id)
                    .or_insert_with(|| old.entity.refs().to_vec());
            }
            // Keep earlier identity keys until the whole batch is resolved.
            insert_keys(&mut dedup, keys, id);
            if let Some((cid, encoding, inline)) = entity.body() {
                let text = body_text(self.cas.clone(), cid, encoding, inline)?;
                let retained = old
                    .filter(|row| {
                        row.entity
                            .body()
                            .is_some_and(|(old_cid, _, _)| old_cid == cid)
                    })
                    .map_or_else(Vec::new, |row| row.entity.refs().to_vec());
                set_body(&mut entity, inline_body(encoding, &text), retained);
                texts.insert(id, text);
            }
            let value = entity.to_value()?;
            state = state.put(id, &value).context("write entity")?;
            let (next, number) = state
                .attach(self.domain(), id)
                .context("allocate arena number")?;
            state = next;
            rows.insert(
                id,
                Row {
                    entity,
                    number,
                    cid: value.cid().context("compute entity CID")?,
                },
            );
            changed.insert(id);
        }
        let mut slugs = BTreeMap::<_, Vec<_>>::new();
        let mut numbers = BTreeMap::new();
        for (id, row) in &rows {
            slugs
                .entry(row.entity.slug().to_owned())
                .or_default()
                .push(*id);
            numbers.insert(row.number, *id);
        }
        let mut resolved = BTreeMap::new();
        let mut staged_cut = None;
        for (id, text) in texts {
            let mut refs = parse_inline_refs(&text);
            for (position, reference) in refs.iter_mut().enumerate() {
                let (selector, locator) =
                    split_selector(&reference.token).ok_or_else(|| invalid("inline selector"))?;
                let target = if let Some(number) = selector.strip_prefix('#') {
                    let number = number.parse().context("parse arena number")?;
                    numbers
                        .get(&number)
                        .copied()
                        .ok_or_else(|| invalid("unknown inline number"))?
                } else {
                    let Some([target]) = slugs.get(selector).map(Vec::as_slice) else {
                        return Err(invalid("unknown or ambiguous inline slug"));
                    };
                    *target
                };
                let row = &rows[&target];
                let base_cid = self
                    .state
                    .content_cid(target)
                    .context("read base citation binding")?;
                let old = previous_refs
                    .get(&id)
                    .and_then(|refs| refs.get(position))
                    .filter(|r| r.token == reference.token)
                    .and_then(|r| r.resolved.as_ref())
                    .filter(|r| r.target.object == target && r.locator == locator)
                    .and_then(|r| r.at_cut.as_ref())
                    .filter(|cut| cut.value == row.cid || base_cid == Some(row.cid));
                let profile = Some(row.entity.tag().into());
                let at_cut = if let Some(old) = old {
                    old.clone()
                } else {
                    if base_cid == Some(row.cid) {
                        AtCutCitation {
                            commit: self.head,
                            object: target,
                            value: row.cid,
                            profile: profile.clone(),
                        }
                    } else {
                        let cut = match staged_cut {
                            Some(cut) => cut,
                            None => {
                                let cut = Commit {
                                    state: state.root(),
                                    parents: vec![self.head],
                                    metadata: Value::Null,
                                }
                                .store(&*self.cas)
                                .context("write same-batch citation cut")?;
                                staged_cut = Some(cut);
                                cut
                            }
                        };
                        AtCutCitation {
                            commit: cut,
                            object: target,
                            value: row.cid,
                            profile: profile.clone(),
                        }
                    }
                };
                reference.resolved = Some(AnchoredRef {
                    target: EntityRef {
                        object: target,
                        expected_profile: profile,
                    },
                    at_cut: Some(at_cut),
                    locator,
                });
            }
            resolved.insert(id, refs);
        }
        for (id, refs) in resolved {
            let row = rows.get_mut(&id).expect("staged entity");
            let inline = row
                .entity
                .body()
                .and_then(|(_, _, inline)| inline.map(str::to_owned));
            set_body(&mut row.entity, inline, refs);
            let value = row.entity.to_value()?;
            state = state.put(id, &value).context("write resolved entity")?;
            row.cid = value.cid().context("compute resolved entity CID")?;
        }
        for id in changed {
            validate_links(
                self.cas.clone(),
                &rows,
                &rows[&id].entity,
                &mut remaining_xorb_bytes,
            )?;
        }
        let old_relations = self.relations()?;
        let mut explicit = old_relations.explicit.clone();
        explicit.extend(batch.relations);
        let relations = derive_relations(&rows, explicit)?;
        if state.root() == self.state.root() && relations == old_relations {
            return Self::open(self.cas.clone(), self.head);
        }
        Self::write(
            self.cas.clone(),
            self.domain(),
            Some(self.head),
            state,
            &rows,
            &relations,
        )
    }
}

fn set_body(entity: &mut Entity, inline: Option<String>, refs: Vec<InlineRef>) {
    match entity {
        Entity::Note(note) => {
            note.body_inline = inline;
            note.outbound_refs = refs;
        }
        Entity::Distillation(distillation) => {
            distillation.body_inline = inline;
            distillation.outbound_refs = refs;
        }
        _ => {}
    }
}

pub(super) fn validate_links(
    cas: Arc<dyn Cas>,
    rows: &Rows,
    entity: &Entity,
    remaining_xorb_bytes: &mut u64,
) -> Result<(), Error> {
    let verify = |target: &EntityRef, cut: Option<&AtCutCitation>| {
        let row = rows
            .get(&target.object)
            .ok_or_else(|| invalid("reference target is absent"))?;
        if target
            .expected_profile
            .as_deref()
            .is_some_and(|profile| profile != row.entity.tag())
        {
            return Err(invalid("reference profile disagrees with target"));
        }
        if let Some(cut) = cut {
            let profiles = [
                Work::PROFILE,
                Note::PROFILE,
                Distillation::PROFILE,
                Collection::PROFILE,
            ];
            let mut citation = cut.clone();
            citation.profile = Some(row.entity.tag().into());
            if cut
                .profile
                .as_ref()
                .is_some_and(|profile| Some(profile) != citation.profile.as_ref())
                || verify_binding_with_value(cas.clone(), &citation, Codec::Drisl, &profiles)
                    .context("verify historical binding")?
                    != BindingOutcome::Verified
            {
                return Err(invalid("historical binding failed verification"));
            }
        }
        Ok(())
    };
    match entity {
        Entity::Note(n) => {
            for r in &n.targets {
                verify(&r.target, r.at_cut.as_ref())?;
            }
        }
        Entity::Distillation(d) => {
            for r in &d.sources {
                verify(&r.target, Some(&r.at_cut))?;
                if let Some(digest) = r.artifact_blake3 {
                    let entity = Entity::from_value(&wire::load(&*cas, r.at_cut.value)?)?;
                    let artifact = match &entity {
                        Entity::Work(work) => work.artifacts.iter().find(|a| a.blake3 == digest),
                        _ => None,
                    }
                    .ok_or_else(|| invalid("pinned artifact is absent from the cited work"))?;
                    verify_artifact_with_budget(cas.clone(), artifact, remaining_xorb_bytes)?;
                }
            }
            for claim in &d.key_claims {
                for r in &claim.source_anchors {
                    verify(&r.target, Some(&r.at_cut))?;
                }
            }
        }
        Entity::Collection(c) => {
            for r in &c.items {
                verify(&r.target, r.at_cut.as_ref())?;
            }
        }
        Entity::Work(_) => {}
    }
    for reference in entity.refs() {
        let r = reference
            .resolved
            .as_ref()
            .ok_or_else(|| invalid("unresolved inline reference"))?;
        verify(&r.target, r.at_cut.as_ref())?;
    }
    Ok(())
}

pub(super) fn derive_relations(
    rows: &Rows,
    mut explicit: Vec<Relation>,
) -> Result<RelationSet, Error> {
    explicit.sort_unstable_by_key(edge_key);
    explicit.dedup();
    let mut edges = explicit.clone();
    for (id, row) in rows {
        let mut push = |to, kind: RelationKind| {
            let (from, to) = if kind == RelationKind::PartOf {
                (to, *id)
            } else {
                (*id, to)
            };
            edges.push(Relation { from, to, kind });
        };
        let merged_into = match &row.entity {
            Entity::Work(w) => {
                for entry in &w.toc {
                    if let Some(child) = entry.child_work {
                        if !matches!(rows.get(&child).map(|r| &r.entity), Some(Entity::Work(_))) {
                            return Err(invalid("table of contents child is not a work"));
                        }
                        // PartOf runs from the child to the containing work.
                        push(child, RelationKind::PartOf);
                    }
                }
                w.status.merged_into
            }
            Entity::Note(n) => {
                for r in &n.targets {
                    push(r.target.object, RelationKind::Annotates);
                }
                n.status.merged_into
            }
            Entity::Distillation(d) => {
                let kind = if matches!(
                    d.distillation_kind,
                    DistillationKind::MultiWorkSynthesis | DistillationKind::LiteratureSurvey
                ) {
                    RelationKind::Synthesizes
                } else {
                    RelationKind::Distills
                };
                for r in &d.sources {
                    push(r.target.object, kind);
                }
                d.status.merged_into
            }
            Entity::Collection(c) => {
                for r in &c.items {
                    push(r.target.object, RelationKind::Collects);
                }
                c.status.merged_into
            }
        };
        if let Some(to) = merged_into {
            push(to, RelationKind::MergedInto);
        }
        for r in row.entity.refs() {
            let r = r
                .resolved
                .as_ref()
                .ok_or_else(|| invalid("unresolved inline reference"))?;
            push(r.target.object, RelationKind::Mentions);
        }
    }
    if edges
        .iter()
        .any(|r| !rows.contains_key(&r.from) || !rows.contains_key(&r.to))
    {
        return Err(invalid("relation endpoint is absent"));
    }
    edges.sort_unstable_by_key(edge_key);
    edges.dedup();
    Ok(RelationSet { explicit, edges })
}
