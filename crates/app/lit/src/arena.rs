use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    sync::Arc,
};

use covalence_cas_object_index::{Commit, Limits, ObjectIndex};
use covalence_cas_prolly::Map;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Format, O256};
use covalence_lib_dasl::Value;

use crate::{
    AtCutCitation, DomainId, Error, ObjectId, Operation,
    artifact::{body_text, inline_body, verify_artifact_with_budget},
    indexes::{self, IndexKind},
    invalid,
    model::*,
    parse_inline_refs, wire,
};

const META_TAG: &str = "vc.cov.lit.commit-meta.v1";
mod archive;
mod bindings;
mod commit;
#[path = "ingest.rs"]
mod ingest;
#[path = "moria.rs"]
mod moria;
mod search;
#[cfg(test)]
mod tests;

pub use covalence_cas_object_index::Limits as ArenaLimits;
pub use ingest::*;
pub use moria::*;

use commit::{derive_relations, validate_links};
use search::build_search;

/// The permanent seed for the default numbering domain.
pub const DEFAULT_DOMAIN_SEED: &str = "hiloop.lit-arena.domain.v1";

/// Return the default shared numbering domain.
pub fn default_domain_id() -> DomainId {
    DomainId(O256::from_bytes(DEFAULT_DOMAIN_SEED))
}

impl EntityKind {
    /// The permanent entity family label used in identity derivation.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Note => "note",
            Self::Distillation => "distillation",
            Self::Collection => "collection",
        }
    }
}

/// Derive an object identity from an entity family and a canonical slug.
pub fn object_id_for_slug(kind: EntityKind, canonical_slug: &str) -> ObjectId {
    ObjectId(O256::from_bytes(format!(
        "hiloop.lit-arena.{}.v1:{canonical_slug}",
        kind.label()
    )))
}

/// A typed arena entity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entity {
    /// A bibliographic record.
    Work(Box<Work>),
    /// A reader note.
    Note(Box<Note>),
    /// A synthesis with pinned sources.
    Distillation(Box<Distillation>),
    /// A curated selection.
    Collection(Box<Collection>),
}

impl Entity {
    /// Return the entity family.
    pub fn kind(&self) -> EntityKind {
        match self {
            Self::Work(_) => EntityKind::Work,
            Self::Note(_) => EntityKind::Note,
            Self::Distillation(_) => EntityKind::Distillation,
            Self::Collection(_) => EntityKind::Collection,
        }
    }

    /// Return the canonical slug.
    pub fn slug(&self) -> &str {
        match self {
            Self::Work(w) => &w.slug,
            Self::Note(n) => &n.slug,
            Self::Distillation(d) => &d.slug,
            Self::Collection(c) => &c.slug,
        }
    }

    pub(crate) fn tags(&self) -> &[String] {
        match self {
            Self::Work(w) => &w.tags,
            Self::Note(n) => &n.tags,
            Self::Distillation(d) => &d.tags,
            Self::Collection(c) => &c.tags,
        }
    }

    fn tag(&self) -> &'static str {
        match self {
            Self::Work(_) => Work::TAG,
            Self::Note(_) => Note::TAG,
            Self::Distillation(_) => Distillation::TAG,
            Self::Collection(_) => Collection::TAG,
        }
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::Map(fields) => match fields.get("$type") {
                Some(Value::String(tag)) => match tag.as_str() {
                    Work::TAG => Work::from_value(value).map(|w| Self::Work(Box::new(w))),
                    Note::TAG => Note::from_value(value).map(|n| Self::Note(Box::new(n))),
                    Distillation::TAG => {
                        Distillation::from_value(value).map(|d| Self::Distillation(Box::new(d)))
                    }
                    Collection::TAG => {
                        Collection::from_value(value).map(|c| Self::Collection(Box::new(c)))
                    }
                    _ => Err(invalid("unknown entity profile")),
                },
                _ => Err(invalid("missing entity profile")),
            },
            _ => Err(invalid("entity record")),
        }
    }

    fn to_value(&self) -> Result<Value, Error> {
        match self {
            Self::Work(w) => w.to_value(),
            Self::Note(n) => n.to_value(),
            Self::Distillation(d) => d.to_value(),
            Self::Collection(c) => c.to_value(),
        }
    }

    fn body(&self) -> Option<(Cid<Bdasl>, BodyEncoding, Option<&str>)> {
        match self {
            Self::Note(n) => {
                let encoding = if n.body_link.format() == Format::DRISL_BLAKE3 {
                    BodyEncoding::FsDir
                } else {
                    BodyEncoding::Raw
                };
                Some((n.body_link, encoding, n.body_inline.as_deref()))
            }
            Self::Distillation(d) => Some((d.body_link, d.body_encoding, d.body_inline.as_deref())),
            _ => None,
        }
    }

    fn refs(&self) -> &[InlineRef] {
        match self {
            Self::Note(n) => &n.outbound_refs,
            Self::Distillation(d) => &d.outbound_refs,
            _ => &[],
        }
    }
}

pub(crate) fn label(value: impl serde::Serialize) -> Result<String, Error> {
    match wire::encode(&value)? {
        Value::String(text) => Ok(text),
        _ => Err(invalid("expected string label")),
    }
}

pub(crate) struct Row {
    pub(crate) entity: Entity,
    pub(crate) number: NonZeroU64,
    cid: Cid<Bdasl>,
}

pub(crate) type Rows = BTreeMap<ObjectId, Row>;

fn read_rows(arena: &Arena, bindings: &bindings::Bindings<'_>) -> Result<Rows, Error> {
    let map = Map::open_read_through(arena.cas.clone(), arena.state.objects_root());
    let mut rows = Rows::new();
    let mut numbers = bindings.read_numbers()?;
    for row in map.range(..).context("scan object map")? {
        let (key, link) = row.context("read object entry")?;
        let id = ObjectId(O256::from_array(
            key.as_ref()
                .try_into()
                .map_err(|_| invalid("object ID length"))?,
        ));
        let Value::Link(cid) = link else {
            return Err(invalid("object entry link"));
        };
        let number = numbers
            .remove(&id)
            .ok_or_else(|| invalid("object has no arena number"))?;
        let entity = Entity::from_value(&wire::load(&*arena.cas, cid)?)?;
        rows.insert(
            id,
            Row {
                entity,
                number,
                cid,
            },
        );
    }
    if !numbers.is_empty() {
        return Err(invalid("arena number has no object"));
    }
    Ok(rows)
}

fn read_rows_with_budget(
    cas: Arc<dyn Cas>,
    state: &ObjectIndex,
    domain: DomainId,
    remaining_rows: &mut u64,
) -> Result<Rows, Error> {
    let map = Map::open_read_through(cas.clone(), state.objects_root());
    let mut rows = Rows::new();
    let mut numbers = BTreeSet::new();
    for row in map.range(..).context("scan object map")? {
        *remaining_rows = remaining_rows
            .checked_sub(1)
            .ok_or_else(|| invalid("cited selector row verification limit exceeded"))?;
        let (key, link) = row.context("read object entry")?;
        let id = ObjectId(O256::from_array(
            key.as_ref()
                .try_into()
                .map_err(|_| invalid("object ID length"))?,
        ));
        let Value::Link(cid) = link else {
            return Err(invalid("object entry link"));
        };
        let number = state
            .slot_for(domain, id)
            .context("read object number")?
            .ok_or_else(|| invalid("object has no arena number"))?;
        if !numbers.insert(number)
            || state
                .identify(domain, number)
                .context("check number binding")?
                != Some(id)
        {
            return Err(invalid("inconsistent arena number binding"));
        }
        let entity = Entity::from_value(&wire::load(&*cas, cid)?)?;
        rows.insert(
            id,
            Row {
                entity,
                number,
                cid,
            },
        );
    }
    if numbers.last().is_some_and(|n| n.get() != rows.len() as u64) {
        return Err(invalid("arena numbers are not dense"));
    }
    Ok(rows)
}

struct CommitBase<'a> {
    arena: &'a Arena,
    old_rows: &'a Rows,
    changed: &'a BTreeSet<ObjectId>,
    relations: &'a RelationSet,
    cold: bool,
}

struct Metadata {
    domain: DomainId,
    relations: Cid<Bdasl>,
    indexes: BTreeMap<String, Cid<Bdasl>>,
    search: Cid<Bdasl>,
    message: Option<String>,
}

fn take_link(fields: &mut BTreeMap<String, Value>, key: &'static str) -> Result<Cid<Bdasl>, Error> {
    match fields.remove(key) {
        Some(Value::Link(cid)) => Ok(cid),
        _ => Err(invalid(key)),
    }
}

impl Metadata {
    fn to_value(&self) -> Value {
        wire::tagged(
            META_TAG,
            BTreeMap::from([
                (
                    "domain".into(),
                    Value::Bytes(self.domain.0.as_bytes().to_vec().into()),
                ),
                ("relations".into(), Value::Link(self.relations)),
                (
                    "indexes".into(),
                    Value::Map(
                        self.indexes
                            .iter()
                            .map(|(key, cid)| (key.clone(), Value::Link(*cid)))
                            .collect(),
                    ),
                ),
                ("search".into(), Value::Link(self.search)),
            ])
            .into_iter()
            .chain(
                self.message
                    .iter()
                    .map(|message| ("message".into(), Value::String(message.clone()))),
            )
            .collect(),
        )
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        let mut fields = wire::untag(value, META_TAG)?;
        let Some(Value::Bytes(domain)) = fields.remove("domain") else {
            return Err(invalid("numbering domain"));
        };
        let domain = DomainId(O256::from_array(
            domain
                .as_ref()
                .try_into()
                .map_err(|_| invalid("numbering domain length"))?,
        ));
        let relations = take_link(&mut fields, "relations")?;
        let search = take_link(&mut fields, "search")?;
        let Some(Value::Map(mut indexes)) = fields.remove("indexes") else {
            return Err(invalid("derived index links"));
        };
        let links = IndexKind::ALL
            .into_iter()
            .map(|kind| Ok((kind.name().into(), take_link(&mut indexes, kind.name())?)))
            .collect::<Result<_, Error>>()?;
        let message = match fields.remove("message") {
            Some(Value::String(message)) => Some(message),
            None => None,
            _ => return Err(invalid("commit message")),
        };
        if !fields.is_empty() || !indexes.is_empty() {
            return Err(invalid("unexpected commit metadata fields"));
        }
        Ok(Self {
            domain,
            relations,
            indexes: links,
            search,
            message,
        })
    }
}

/// An immutable arena cut backed by a content-addressed store.
pub struct Arena {
    cas: Arc<dyn Cas>,
    head: Cid<Bdasl>,
    state: ObjectIndex,
    meta: Metadata,
}

/// A batch staged against a specific arena head.
pub struct ArenaSession<'a> {
    arena: &'a Arena,
    batch: BatchManifest,
}

impl Arena {
    /// Create an empty arena with the selected numbering domain.
    pub fn create(cas: Arc<dyn Cas>, domain: DomainId) -> Result<Self, Error> {
        let state = ObjectIndex::empty(cas.clone()).context("create object index")?;
        Self::write(
            cas,
            domain,
            None,
            state,
            &Rows::new(),
            &RelationSet {
                explicit: vec![],
                edges: vec![],
            },
            None,
        )
    }

    /// Open a known head and read its commit metadata.
    pub fn open(cas: Arc<dyn Cas>, head: Cid<Bdasl>) -> Result<Self, Error> {
        wire::load(&*cas, head)?;
        let commit = Commit::open(&*cas, head).context("open arena commit")?;
        let meta = Metadata::from_value(&commit.metadata)?;
        let state = ObjectIndex::open(cas.clone(), commit.state).context("open object index")?;
        Ok(Self {
            cas,
            head,
            state,
            meta,
        })
    }

    /// Rebuild search for a trusted legacy head and return a child commit.
    ///
    /// The old SQLite index is ignored. Publish the new head separately.
    pub fn migrate_search(cas: Arc<dyn Cas>, head: Cid<Bdasl>) -> Result<Self, Error> {
        let mut commit = Commit::open(&*cas, head).context("open legacy arena commit")?;
        let Value::Map(fields) = &mut commit.metadata else {
            return Err(invalid("legacy commit metadata"));
        };
        let old = take_link(fields, "sqlite_index")?;
        if fields.insert("search".into(), Value::Link(old)).is_some() {
            return Err(invalid("ambiguous legacy search"));
        }
        let meta = Metadata::from_value(&commit.metadata)?;
        let state =
            ObjectIndex::open(cas.clone(), commit.state).context("open legacy object index")?;
        let mut arena = Self {
            cas,
            head,
            state,
            meta,
        };
        let rows = read_rows(&arena, &bindings::Bindings::new(&arena)?)?;
        arena.meta.search = build_search(arena.cas.clone(), arena.state.objects_root(), &rows)?;
        commit.metadata = arena.meta.to_value();
        commit.parents = vec![head];
        arena.head = commit.store(&*arena.cas).context("commit rebuilt search")?;
        Ok(arena)
    }

    /// Return the CID of this immutable cut.
    pub fn head(&self) -> Cid<Bdasl> {
        self.head
    }

    /// Return the domain containing this arena's shared entity numbers.
    pub fn domain(&self) -> DomainId {
        self.meta.domain
    }

    /// Stage an empty batch against this cut.
    pub fn session(&self) -> ArenaSession<'_> {
        ArenaSession {
            arena: self,
            batch: BatchManifest::default(),
        }
    }

    /// Resolve a positive arena number to an object identity.
    pub fn identify(&self, number: NonZeroU64) -> Result<Option<ObjectId>, Error> {
        self.state
            .identify(self.domain(), number)
            .context("resolve arena number")
    }

    /// Look up the number of an entity in this arena.
    pub fn number(&self, id: ObjectId) -> Result<Option<NonZeroU64>, Error> {
        self.state
            .slot_for(self.domain(), id)
            .context("read arena number")
    }

    /// Read an entity at this cut.
    pub fn get(&self, id: ObjectId) -> Result<Option<Entity>, Error> {
        self.state
            .content_cid(id)
            .context("read entity binding")?
            .map(|cid| Entity::from_value(&wire::load(&*self.cas, cid)?))
            .transpose()
    }

    /// Resolve a number, object ID, slug, DOI, arXiv ID, or ISBN at this cut.
    ///
    /// Numbers use the `#123` form and object IDs use 64 hexadecimal digits.
    /// An input that matches more than one object is ambiguous.
    pub fn identify_selector(&self, selector: &str) -> Result<Option<ObjectId>, Error> {
        let selector = selector.trim();
        if let Some(number) = selector.strip_prefix('#') {
            return self.identify(number.parse().context("parse arena number")?);
        }
        let mut ids = BTreeSet::new();
        if selector.len() == 64 && selector.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut bytes = [0; 32];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&selector[i * 2..i * 2 + 2], 16)
                    .context("parse object ID")?;
            }
            let id = ObjectId(O256::from_array(bytes));
            if self.number(id)?.is_some() {
                ids.insert(id);
            }
        }
        for (kind, key) in [
            (IndexKind::Slug, Some(selector.to_owned())),
            (IndexKind::Doi, crate::normalize_doi(selector)),
            (
                IndexKind::Arxiv,
                crate::normalize_arxiv(selector).map(|(base, _)| base),
            ),
            (
                IndexKind::Isbn,
                crate::normalize_isbn(selector.strip_prefix("isbn:").unwrap_or(selector)),
            ),
        ] {
            if let Some(key) = key {
                ids.extend(self.lookup_ids(kind, &key)?);
            }
        }
        if ids.len() > 1 {
            return Err(invalid("ambiguous entity selector"));
        }
        Ok(ids.first().copied())
    }

    /// Read the object IDs in an exact number-list index row.
    ///
    /// Supports every index except backlinks. Use [`Self::get`] to fetch
    /// the matching entities and [`Self::lookup`] to read a backlinks row.
    pub fn lookup_ids(&self, kind: IndexKind, key: &str) -> Result<Vec<ObjectId>, Error> {
        if kind == IndexKind::Backlinks {
            return Err(invalid("backlinks are not a number list"));
        }
        let Some(value) = self.lookup(kind, key)? else {
            return Ok(vec![]);
        };
        indexes::numbers(value)?
            .into_iter()
            .map(|n| {
                let number = u64::try_from(n)
                    .ok()
                    .and_then(NonZeroU64::new)
                    .ok_or_else(|| invalid("derived index number"))?;
                self.identify(number)?
                    .ok_or_else(|| invalid("index refers to unknown number"))
            })
            .collect()
    }

    /// Create a checked binding to an existing entity at this cut.
    pub fn cite(&self, id: ObjectId) -> Result<Option<AtCutCitation>, Error> {
        let Some(value) = self.state.content_cid(id).context("read entity binding")? else {
            return Ok(None);
        };
        let profile = Entity::from_value(&wire::load(&*self.cas, value)?)?
            .tag()
            .into();
        Ok(Some(AtCutCitation {
            commit: self.head,
            object: id,
            value,
            profile: Some(profile),
        }))
    }

    /// Read the explicit and effective edges at this cut.
    pub fn relations(&self) -> Result<RelationSet, Error> {
        RelationSet::from_value(&wire::load(&*self.cas, self.meta.relations)?)
    }

    /// Return the CID of a derived index.
    pub fn index_cid(&self, kind: IndexKind) -> Cid<Bdasl> {
        self.meta.indexes[kind.name()]
    }

    /// Read one exact index row by its string key.
    pub fn lookup(&self, kind: IndexKind, key: &str) -> Result<Option<Value>, Error> {
        indexes::lookup(
            self.cas.clone(),
            self.index_cid(kind),
            kind,
            key,
            self.state.objects_root(),
            self.meta.relations,
        )
    }

    /// Replay the twelve derived indexes and verify their exact CIDs.
    pub fn verify_indexes(&self) -> Result<(), Error> {
        let rows = read_rows(self, &bindings::Bindings::new(self)?)?;
        self.verify_index_rows(&rows)
    }

    fn verify_index_rows(&self, rows: &Rows) -> Result<(), Error> {
        let relations = self.relations()?;
        let replayed = derive_relations(rows, relations.explicit.clone())?;
        if replayed != relations {
            return Err(invalid("relation set differs from replay"));
        }
        indexes::replay(
            self.cas.clone(),
            self.state.objects_root(),
            self.meta.relations,
            rows,
            &relations,
            Some(&self.meta.indexes),
        )?;
        Ok(())
    }

    /// Verify reachable commit data, payloads, relations, and search and derived indexes.
    ///
    /// Decoded Xorb bytes from current artifacts and historical pins are bounded by
    /// `limits.bytes` independently of the stored block bytes. Resolving cited
    /// selectors is independently bounded by `limits.rows`.
    pub fn verify(&self, limits: Limits) -> Result<(), Error> {
        self.verify_with_artifacts(limits, true)
    }

    /// Verify the cut and optionally check current artifact measurements and layouts.
    ///
    /// Historical artifact pins are always verified.
    pub fn verify_with_artifacts(&self, limits: Limits, full_artifacts: bool) -> Result<(), Error> {
        ObjectIndex::admit_history(self.cas.clone(), self.head, limits)
            .context("admit arena history")?;
        let rows = read_rows(self, &bindings::Bindings::new(self)?)?;
        self.verify_index_rows(&rows)?;
        moria::validate_catalogue(&*self.cas, &rows)?;
        let mut remaining_xorb_bytes = limits.bytes;
        let mut remaining_cited_rows = limits.rows;
        let mut cited_headers = BTreeMap::new();
        let mut cited_selectors = BTreeMap::new();
        for row in rows.values() {
            validate_links(
                self.cas.clone(),
                &rows,
                &row.entity,
                &mut remaining_xorb_bytes,
            )?;
            if let Entity::Work(work) = &row.entity
                && full_artifacts
            {
                for artifact in work
                    .artifacts
                    .iter()
                    .chain(work.moria_artifacts.iter().flatten())
                {
                    verify_artifact_with_budget(
                        self.cas.clone(),
                        artifact,
                        &mut remaining_xorb_bytes,
                    )?;
                }
            }
            if let Some((cid, encoding, inline)) = row.entity.body() {
                let text = body_text(self.cas.clone(), cid, encoding, inline)?;
                if inline_body(encoding, &text).as_deref() != inline {
                    return Err(invalid("noncanonical inline body"));
                }
                let parsed = parse_inline_refs(&text);
                if !parsed
                    .iter()
                    .map(|r| &r.token)
                    .eq(row.entity.refs().iter().map(|r| &r.token))
                {
                    return Err(invalid("inline selectors differ from stored body"));
                }
                for reference in row.entity.refs() {
                    let resolved = reference
                        .resolved
                        .as_ref()
                        .ok_or_else(|| invalid("unresolved inline reference"))?;
                    let cut = resolved
                        .at_cut
                        .as_ref()
                        .ok_or_else(|| invalid("inline reference lacks cut"))?;
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        cited_headers.entry(cut.commit)
                    {
                        let header = Commit::open(&*self.cas, cut.commit)
                            .context("open inline reference cut")?;
                        entry.insert(header.state);
                    }
                    let cited_state = cited_headers[&cut.commit];
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        cited_selectors.entry(cited_state)
                    {
                        let state = ObjectIndex::open(self.cas.clone(), cited_state)
                            .context("open inline reference state")?;
                        let rows = read_rows_with_budget(
                            self.cas.clone(),
                            &state,
                            self.domain(),
                            &mut remaining_cited_rows,
                        )?;
                        entry.insert(ingest::Selectors::new(&rows));
                    }
                    let bound = cited_selectors[&cited_state]
                        .resolve(&reference.token)
                        .is_ok_and(|(object, locator)| {
                            object == resolved.target.object && locator == resolved.locator
                        });
                    if !bound {
                        return Err(invalid("inline reference differs from its cited selector"));
                    }
                }
            }
        }
        self.verify_search(&rows)
    }

    /// Compare a distillation's source bindings with the entity contents at this cut.
    pub fn check_stale(&self, distillation: &Distillation) -> Result<Vec<SourceStaleness>, Error> {
        distillation.to_value()?;
        distillation
            .sources
            .iter()
            .map(|source| {
                let current = self
                    .state
                    .content_cid(source.target.object)
                    .context("read current source")?;
                let status = match current {
                    None => Staleness::MissingSource,
                    Some(cid) if cid == source.at_cut.value => Staleness::Fresh,
                    Some(cid) => {
                        let previous =
                            Entity::from_value(&wire::load(&*self.cas, source.at_cut.value)?)?;
                        let current = Entity::from_value(&wire::load(&*self.cas, cid)?)?;
                        if same_material(&previous, &current) {
                            Staleness::MetadataDrift { current: cid }
                        } else {
                            Staleness::Stale { current: cid }
                        }
                    }
                };
                Ok(SourceStaleness {
                    source: source.at_cut.clone(),
                    status,
                })
            })
            .collect()
    }

    fn write(
        cas: Arc<dyn Cas>,
        domain: DomainId,
        parent: Option<CommitBase<'_>>,
        state: ObjectIndex,
        rows: &Rows,
        relations: &RelationSet,
        message: Option<String>,
    ) -> Result<Self, Error> {
        let relation_cid = wire::store(&*cas, &relations.to_value()?)?;
        let source = state.objects_root();
        let indexes = match &parent {
            Some(base) if !base.cold => indexes::update(
                indexes::IndexSource {
                    cas: cas.clone(),
                    objects: base.arena.state.objects_root(),
                    relations: base.arena.meta.relations,
                    headers: &base.arena.meta.indexes,
                },
                (source, relation_cid),
                (rows, base.old_rows, base.changed),
                (base.relations, relations),
            )?,
            _ => indexes::replay(cas.clone(), source, relation_cid, rows, relations, None)?,
        };
        let search = build_search(cas.clone(), source, rows)?;
        let meta = Metadata {
            domain,
            relations: relation_cid,
            indexes,
            search,
            message,
        };
        let head = Commit {
            state: state.root(),
            parents: parent.into_iter().map(|base| base.arena.head).collect(),
            metadata: meta.to_value(),
        }
        .store(&*cas)
        .context("write arena commit")?;
        Ok(Self {
            cas,
            head,
            state,
            meta,
        })
    }
}

// Compare the fields a reader can use as source material. Discovery,
// provenance and review fields can change independently of the material.
fn same_material(previous: &Entity, current: &Entity) -> bool {
    match (previous, current) {
        (Entity::Work(a), Entity::Work(b)) => {
            let artifacts = |w: &Work| {
                w.artifacts
                    .iter()
                    .map(|a| (a.artifact_id.clone(), a.blake3))
                    .collect::<BTreeMap<_, _>>()
            };
            a.work_kind == b.work_kind
                && a.title == b.title
                && a.abstract_text == b.abstract_text
                && a.toc == b.toc
                && artifacts(a) == artifacts(b)
        }
        (Entity::Note(a), Entity::Note(b)) => {
            a.body_link == b.body_link
                && a.body_format == b.body_format
                && a.note_kind == b.note_kind
                && a.targets == b.targets
                && a.outbound_refs == b.outbound_refs
        }
        (Entity::Distillation(a), Entity::Distillation(b)) => {
            a.body_link == b.body_link
                && a.body_format == b.body_format
                && a.body_encoding == b.body_encoding
                && a.distillation_kind == b.distillation_kind
                && a.sources == b.sources
                && a.outbound_refs == b.outbound_refs
                && a.key_claims == b.key_claims
                && a.summary == b.summary
                && a.assumptions == b.assumptions
                && a.proof_or_method_sketch == b.proof_or_method_sketch
                && a.open_questions == b.open_questions
        }
        (Entity::Collection(a), Entity::Collection(b)) => {
            a.guide_link == b.guide_link && a.items == b.items
        }
        _ => false,
    }
}

/// The current state of a previously pinned source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Staleness {
    /// The current source CID equals the pinned CID.
    Fresh,
    /// The source record changed while its material content stayed the same.
    MetadataDrift {
        /// The source CID at the arena head.
        current: Cid<Bdasl>,
    },
    /// The source material changed.
    Stale {
        /// The source CID at the arena head.
        current: Cid<Bdasl>,
    },
    /// The source identity has no binding at the head.
    MissingSource,
}

/// A source binding and its current state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceStaleness {
    /// The original citation.
    pub source: AtCutCitation,
    /// The outcome of the comparison.
    pub status: Staleness,
}

impl ArenaSession<'_> {
    /// Mutably access the batch before committing it.
    pub fn batch_mut(&mut self) -> &mut BatchManifest {
        &mut self.batch
    }

    /// Validate a batch and return the resulting immutable cut.
    pub fn commit(self) -> Result<Arena, Error> {
        self.arena.commit_batch(self.batch)
    }
}
