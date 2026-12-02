use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_object_index::{
    Commit, ObjectIndex,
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
    validation::edge_key,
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

fn moria_id(entity: &Entity) -> Option<&str> {
    match entity {
        Entity::Work(work) if work.moria_record.is_some() => work.external_ids.moria_id.as_deref(),
        _ => None,
    }
}

pub(super) struct Staged {
    pub(super) state: ObjectIndex,
    pub(super) rows: Rows,
    pub(super) changed: BTreeSet<ObjectId>,
    previous_refs: BTreeMap<ObjectId, Vec<InlineRef>>,
    texts: BTreeMap<ObjectId, String>,
}

impl Arena {
    /// Apply all manifest changes to this head as one immutable commit.
    ///
    /// A batch that leaves records and relations unchanged returns the original head.
    pub fn commit_batch(&self, batch: BatchManifest) -> Result<Self, Error> {
        self.commit_with_message(batch, None)
    }

    pub(crate) fn commit_with_message(
        &self,
        mut batch: BatchManifest,
        message: Option<String>,
    ) -> Result<Self, Error> {
        let mut remaining_xorb_bytes = u64::MAX;
        for work in &batch.works {
            for artifact in work
                .artifacts
                .iter()
                .chain(work.moria_artifacts.iter().flatten())
            {
                verify_artifact_with_budget(self.cas.clone(), artifact, &mut remaining_xorb_bytes)?;
            }
        }
        let relations = std::mem::take(&mut batch.relations);
        let Staged {
            mut state,
            mut rows,
            changed,
            previous_refs,
            texts,
        } = self.stage(batch)?;
        if changed.iter().any(|id| match &rows[id].entity {
            Entity::Work(work) => work.moria_record.is_some(),
            Entity::Collection(collection) => collection.moria_record.is_some(),
            _ => false,
        }) {
            super::moria::validate_catalogue(&*self.cas, &rows)?;
        }
        let selectors = super::ingest::Selectors::new(&rows);
        let mut resolved = BTreeMap::new();
        let mut staged_cut = None;
        let mut base_selectors = None;
        for (id, text) in texts {
            let mut refs = parse_inline_refs(&text);
            for (position, reference) in refs.iter_mut().enumerate() {
                let (target, locator) = selectors.resolve(&reference.token)?;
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
                    let matches_base = if base_cid == Some(row.cid) {
                        if base_selectors.is_none() {
                            let base_rows =
                                read_rows(self.cas.clone(), &self.state, self.domain())?;
                            base_selectors = Some(super::ingest::Selectors::new(&base_rows));
                        }
                        base_selectors
                            .as_ref()
                            .expect("base selectors initialized")
                            .resolve(&reference.token)
                            .is_ok_and(|binding| binding == (target, locator.clone()))
                    } else {
                        false
                    };
                    if matches_base {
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
        explicit.extend(relations);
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
            message,
        )
    }

    pub(in crate::arena) fn stage(&self, batch: BatchManifest) -> Result<Staged, Error> {
        let mut state = self.state.clone();
        let mut rows = read_rows(self.cas.clone(), &state, self.domain())?;
        let mut dedup = Dedup::new();
        let mut moria_ids = BTreeMap::<String, BTreeSet<ObjectId>>::new();
        for (id, row) in &rows {
            insert_keys(&mut dedup, dedup_keys(&row.entity), *id);
            if let Some(moria_id) = moria_id(&row.entity) {
                moria_ids.entry(moria_id.into()).or_default().insert(*id);
            }
        }

        let mut works = batch.works;
        for work in &mut works {
            work.external_ids.normalize()?;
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
            let imported_id = moria_id(&entity);
            let candidates = match imported_id {
                Some(id) => moria_ids
                    .get(id)
                    .or_else(|| dedup.get(&keys[0]))
                    .cloned()
                    .unwrap_or_default(),
                None => keys
                    .iter()
                    .filter_map(|key| dedup.get(key))
                    .flatten()
                    .copied()
                    .collect(),
            };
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
                if let (Entity::Work(work), Entity::Work(previous)) = (&mut entity, &old.entity)
                    && previous.moria_record.is_some()
                {
                    if work.moria_record.is_some() {
                        if work.external_ids.moria_id != previous.external_ids.moria_id {
                            return Err(invalid("slug belongs to a different Moria work"));
                        }
                        work.slug.clone_from(&previous.slug);
                    } else {
                        work.moria_record = previous.moria_record;
                        work.moria_notes = previous.moria_notes;
                        work.external_ids
                            .moria_id
                            .clone_from(&previous.external_ids.moria_id);
                        work.moria_artifacts = Some(previous.archived_artifacts().to_vec());
                    }
                }
                if let (Entity::Note(note), Entity::Note(previous)) = (&mut entity, &old.entity)
                    && note.moria_work.is_none()
                    && let Some(owner) = previous.moria_work
                {
                    note.moria_work = Some(owner);
                    if !note
                        .targets
                        .iter()
                        .any(|target| target.target.object == owner)
                    {
                        note.targets.extend(
                            previous
                                .targets
                                .iter()
                                .filter(|target| target.target.object == owner)
                                .cloned(),
                        );
                    }
                }
                previous_refs
                    .entry(id)
                    .or_insert_with(|| old.entity.refs().to_vec());
            }
            // Keep earlier identity keys until the whole batch is resolved.
            insert_keys(&mut dedup, dedup_keys(&entity), id);
            if let Some(moria_id) = moria_id(&entity) {
                moria_ids.entry(moria_id.into()).or_default().insert(id);
            }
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
        Ok(Staged {
            state,
            rows,
            changed,
            previous_refs,
            texts,
        })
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
            if let Some(id) = n.moria_work
                && (!matches!(rows.get(&id).map(|row| &row.entity),
                    Some(Entity::Work(work)) if work.moria_record.is_some())
                    || !n.targets.iter().any(|target| target.target.object == id))
            {
                return Err(invalid("invalid Moria note work association"));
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
            if let Some(guide) = c.guide_link {
                body_text(cas.clone(), guide, BodyEncoding::Raw, None)?;
            }
            if let Some(record) = c.moria_record {
                crate::artifact::raw(&*cas, record)?;
            }
        }
        Entity::Work(w) => {
            if let Some(record) = w.moria_record {
                crate::artifact::raw(&*cas, record)?;
            }
            if let Some(notes) = w.moria_notes {
                body_text(cas.clone(), notes, BodyEncoding::Raw, None)?;
            }
        }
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
