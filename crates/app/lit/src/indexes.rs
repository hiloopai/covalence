use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_prolly::{Edit, Map};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;

use crate::{
    Arena, Error, ObjectId, Operation, RelationSet,
    arena::{Entity, Row, Rows, label},
    invalid, wire,
};

const TAG: &str = "vc.cov.lit.index.v1";

/// An exact projection of the arena's primary records.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum IndexKind {
    /// DOI to work numbers.
    Doi,
    /// Base arXiv identifier to work numbers.
    Arxiv,
    /// ISBN to work numbers.
    Isbn,
    /// Lowercase BLAKE3 digest to work numbers.
    ArtifactBlake3,
    /// Lowercase SHA-256 digest to work numbers.
    ArtifactSha256,
    /// BibTeX key to work numbers.
    Bibkey,
    /// Slug to entity numbers.
    Slug,
    /// Normalized contributor key or author identifier to entity numbers.
    Author,
    /// Tag to entity numbers.
    Tag,
    /// Entity family or qualified subtype to entity numbers.
    Kind,
    /// Collection number to member numbers.
    Collection,
    /// Entity number to its inbound and outbound edges.
    Backlinks,
}

impl IndexKind {
    /// Every projection in the replay contract.
    pub const ALL: [Self; 12] = [
        Self::Doi,
        Self::Arxiv,
        Self::Isbn,
        Self::ArtifactBlake3,
        Self::ArtifactSha256,
        Self::Bibkey,
        Self::Slug,
        Self::Author,
        Self::Tag,
        Self::Kind,
        Self::Collection,
        Self::Backlinks,
    ];

    /// The stable name of the projection in commit metadata.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Doi => "by_doi",
            Self::Arxiv => "by_arxiv",
            Self::Isbn => "by_isbn",
            Self::ArtifactBlake3 => "by_artifact_blake3",
            Self::ArtifactSha256 => "by_artifact_sha256",
            Self::Bibkey => "by_bibkey",
            Self::Slug => "by_slug",
            Self::Author => "by_author",
            Self::Tag => "by_tag",
            Self::Kind => "by_kind",
            Self::Collection => "by_collection",
            Self::Backlinks => "backlinks",
        }
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").expect("write to String");
    }
    out
}

pub(crate) fn work_keys(work: &crate::Work) -> Vec<(IndexKind, String)> {
    use IndexKind::*;
    let ids = &work.external_ids;
    let mut keys = Vec::new();
    for (kind, id) in [
        (Doi, &ids.doi),
        (Arxiv, &ids.arxiv_base),
        (Isbn, &ids.isbn_10),
        (Isbn, &ids.isbn_13),
    ] {
        if let Some(id) = id {
            keys.push((kind, id.clone()));
        }
    }
    for artifact in &work.artifacts {
        keys.push((ArtifactBlake3, hex(&artifact.blake3)));
        keys.push((ArtifactSha256, hex(&artifact.sha256)));
    }
    keys
}

type NumberRows = BTreeMap<IndexKind, BTreeMap<String, BTreeSet<i64>>>;
type Projection = BTreeMap<IndexKind, BTreeMap<String, Value>>;
type Neighborhood = (Vec<Value>, Vec<Value>);

fn keys(entity: &Entity) -> Result<BTreeSet<(IndexKind, String)>, Error> {
    use IndexKind::*;
    let family = entity.kind().label();
    let mut keys = BTreeSet::from([(Kind, family.into()), (Slug, entity.slug().into())]);
    keys.extend(entity.tags().iter().map(|tag| (Tag, tag.clone())));
    let subtype = match entity {
        Entity::Work(w) => {
            keys.extend(work_keys(w));
            if let Some(bibtex) = &w.bibtex {
                keys.insert((Bibkey, bibtex.key.clone()));
            }
            keys.extend(
                w.authors
                    .iter()
                    .chain(&w.contributors)
                    .map(|a| (Author, a.name_key.clone())),
            );
            Some(label(w.work_kind)?)
        }
        Entity::Note(note) => {
            keys.insert((Author, note.author.clone()));
            Some(label(note.note_kind)?)
        }
        Entity::Distillation(d) => {
            keys.insert((Author, d.authored_by.clone()));
            Some(label(d.distillation_kind)?)
        }
        Entity::Collection(_) => None,
    };
    if let Some(subtype) = subtype {
        keys.insert((Kind, format!("{family}:{subtype}")));
    }
    Ok(keys)
}

fn number(row: &Row) -> Result<i64, Error> {
    i64::try_from(row.number.get()).context("represent number in DRISL")
}

fn number_for(rows: &Rows, id: ObjectId) -> Result<i64, Error> {
    number(
        rows.get(&id)
            .ok_or_else(|| invalid("index refers to unknown entity"))?,
    )
}

fn members(rows: &Rows, collection: &crate::Collection) -> Result<Value, Error> {
    let members = collection
        .items
        .iter()
        .map(|item| number_for(rows, item.target.object))
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(number_list(members))
}

fn number_list(numbers: BTreeSet<i64>) -> Value {
    Value::List(numbers.into_iter().map(Value::Integer).collect())
}

pub(crate) fn numbers(value: Value) -> Result<BTreeSet<i64>, Error> {
    let Value::List(items) = value else {
        return Err(invalid("derived index number list"));
    };
    items
        .into_iter()
        .map(|item| match item {
            Value::Integer(n) if n > 0 => Ok(n),
            _ => Err(invalid("derived index number")),
        })
        .collect()
}

fn neighborhood((inbound, outbound): Neighborhood) -> Value {
    wire::tagged(
        "vc.cov.lit.neighborhood.v1",
        BTreeMap::from([
            ("inbound".into(), Value::List(inbound)),
            ("outbound".into(), Value::List(outbound)),
        ]),
    )
}

fn neighborhoods(
    rows: &Rows,
    relations: &RelationSet,
    mut result: BTreeMap<ObjectId, Neighborhood>,
) -> Result<BTreeMap<String, Value>, Error> {
    for edge in &relations.edges {
        let neighbor = |id| {
            Ok(Value::List(vec![
                Value::Integer(number_for(rows, id)?),
                Value::String(label(edge.kind)?),
            ]))
        };
        if let Some(from) = result.get_mut(&edge.from) {
            from.1.push(neighbor(edge.to)?);
        }
        if let Some(to) = result.get_mut(&edge.to) {
            to.0.push(neighbor(edge.from)?);
        }
    }
    result
        .into_iter()
        .map(|(id, edges)| Ok((number_for(rows, id)?.to_string(), neighborhood(edges))))
        .collect()
}

fn project(rows: &Rows, relations: &RelationSet) -> Result<Projection, Error> {
    let mut indexes = NumberRows::new();
    let mut collections = BTreeMap::new();
    for row in rows.values() {
        let n = number(row)?;
        for (kind, key) in keys(&row.entity)? {
            indexes
                .entry(kind)
                .or_default()
                .entry(key)
                .or_default()
                .insert(n);
        }
        if let Entity::Collection(collection) = &row.entity {
            collections.insert(n.to_string(), members(rows, collection)?);
        }
    }
    let mut projected: Projection = indexes
        .into_iter()
        .map(|(kind, entries)| {
            (
                kind,
                entries
                    .into_iter()
                    .map(|(key, nums)| (key, number_list(nums)))
                    .collect(),
            )
        })
        .collect();
    projected.insert(IndexKind::Collection, collections);
    projected.insert(
        IndexKind::Backlinks,
        neighborhoods(
            rows,
            relations,
            rows.keys()
                .map(|&id| (id, Neighborhood::default()))
                .collect(),
        )?,
    );
    Ok(projected)
}

pub(crate) struct IndexSource<'a> {
    pub(crate) cas: Arc<dyn Cas>,
    pub(crate) objects: Cid<Bdasl>,
    pub(crate) relations: Cid<Bdasl>,
    pub(crate) headers: &'a BTreeMap<String, Cid<Bdasl>>,
}

pub(crate) fn update(
    base: IndexSource<'_>,
    (objects, relation_cid): (Cid<Bdasl>, Cid<Bdasl>),
    (rows, old_rows, changed): (&Rows, &Rows, &BTreeSet<ObjectId>),
    (old_relations, relations): (&RelationSet, &RelationSet),
) -> Result<BTreeMap<String, Cid<Bdasl>>, Error> {
    use IndexKind::*;
    let mut removals = NumberRows::new();
    let mut additions = NumberRows::new();
    let mut replacements = Projection::new();
    let mut affected = BTreeSet::new();
    for id in changed {
        let row = &rows[id];
        let n = number(row)?;
        let old = old_rows.get(id);
        let before = old
            .map(|row| keys(&row.entity))
            .transpose()?
            .unwrap_or_default();
        let after = keys(&row.entity)?;
        for (delta, entries) in [
            (&mut removals, before.difference(&after)),
            (&mut additions, after.difference(&before)),
        ] {
            for (kind, key) in entries {
                delta
                    .entry(*kind)
                    .or_default()
                    .entry(key.clone())
                    .or_default()
                    .insert(n);
            }
        }
        if let Entity::Collection(collection) = &row.entity {
            replacements
                .entry(Collection)
                .or_default()
                .insert(n.to_string(), members(rows, collection)?);
        }
        if old.is_none() {
            affected.insert(*id);
        }
    }
    if base.relations != relation_cid {
        // Edges are in canonical order. Only endpoints of changed edges
        // need new neighborhood rows, even when edges come from other entities.
        let old = old_relations
            .edges
            .iter()
            .map(crate::validation::edge_key)
            .collect::<BTreeSet<_>>();
        let new = relations
            .edges
            .iter()
            .map(crate::validation::edge_key)
            .collect::<BTreeSet<_>>();
        for (from, to, _) in old.symmetric_difference(&new) {
            affected.extend([*from, *to]);
        }
    }
    replacements.insert(
        Backlinks,
        neighborhoods(
            rows,
            relations,
            affected
                .into_iter()
                .map(|id| (id, Neighborhood::default()))
                .collect(),
        )?,
    );

    let mut result = BTreeMap::new();
    for kind in IndexKind::ALL {
        let map = open_map(
            base.cas.clone(),
            base.headers[kind.name()],
            kind,
            base.objects,
            base.relations,
        )?;
        let removed = removals.remove(&kind).unwrap_or_default();
        let added = additions.remove(&kind).unwrap_or_default();
        let keys = removed.keys().chain(added.keys()).collect::<BTreeSet<_>>();
        let mut edits = BTreeMap::new();
        for key in keys {
            let mut nums = map
                .get(key.as_bytes())
                .context("read previous index row")?
                .map(numbers)
                .transpose()?
                .unwrap_or_default();
            if let Some(removed) = removed.get(key) {
                nums.retain(|n| !removed.contains(n));
            }
            if let Some(added) = added.get(key) {
                nums.extend(added);
            }
            let value = (!nums.is_empty()).then(|| number_list(nums));
            edits.insert(key.as_bytes().to_vec(), value);
        }
        for (key, value) in replacements.remove(&kind).unwrap_or_default() {
            if map
                .get(key.as_bytes())
                .context("read previous index row")?
                .as_ref()
                != Some(&value)
            {
                edits.insert(key.into_bytes(), Some(value));
            }
        }
        let map = map
            .apply(edits.into_iter().map(|(key, value)| match value {
                Some(value) => Edit::Insert(key.into(), value),
                None => Edit::Remove(key.into()),
            }))
            .context("apply derived index edits")?;
        let cid = wire::store(&*base.cas, &header(kind, objects, relation_cid, map.root()))?;
        result.insert(kind.name().into(), cid);
    }
    Ok(result)
}

fn header(kind: IndexKind, objects: Cid<Bdasl>, relations: Cid<Bdasl>, rows: Cid<Bdasl>) -> Value {
    wire::tagged(
        TAG,
        BTreeMap::from([
            ("kind".into(), Value::String(kind.name().into())),
            ("objects".into(), Value::Link(objects)),
            ("relations".into(), Value::Link(relations)),
            ("rows".into(), Value::Link(rows)),
        ]),
    )
}

pub(crate) fn replay(
    cas: Arc<dyn Cas>,
    source: Cid<Bdasl>,
    relation_cid: Cid<Bdasl>,
    rows: &Rows,
    relations: &RelationSet,
    expected: Option<&BTreeMap<String, Cid<Bdasl>>>,
) -> Result<BTreeMap<String, Cid<Bdasl>>, Error> {
    let mut projections = project(rows, relations)?;
    let mut result = BTreeMap::new();
    for kind in IndexKind::ALL {
        // Verification rebuilds into an isolated store so the supplied map
        // cannot influence construction or get repaired during verification.
        let output = if expected.is_some() {
            memory()
        } else {
            cas.clone()
        };
        let entries = projections
            .remove(&kind)
            .unwrap_or_default()
            .into_iter()
            .map(|(key, value)| (key.into_bytes().into(), value));
        let map = Map::build(output, entries).context("build derived Prolly map")?;
        let header = header(kind, source, relation_cid, map.root());
        let cid = match expected {
            Some(expected) => {
                let cid = header.cid().context("compute derived index CID")?;
                if expected.get(kind.name()) != Some(&cid) || wire::load(&*cas, cid)? != header {
                    return Err(invalid("derived index differs from replay"));
                }
                Map::open_read_through(cas.clone(), map.root())
                    .verify()
                    .context("verify stored derived map")?;
                cid
            }
            None => wire::store(&*cas, &header)?,
        };
        result.insert(kind.name().into(), cid);
    }
    Ok(result)
}

fn memory() -> Arc<dyn Cas> {
    Arc::new(covalence_cas_memory::MemoryCas::default())
}

/// Rebuild all twelve indexes and check their exact CIDs against the commit.
pub fn verify_indexes(cas: Arc<dyn Cas>, commit: Cid<Bdasl>) -> Result<(), Error> {
    Arena::open(cas, commit)?.verify_indexes()
}

pub(crate) fn lookup(
    cas: Arc<dyn Cas>,
    cid: Cid<Bdasl>,
    kind: IndexKind,
    key: &str,
    objects: Cid<Bdasl>,
    relations: Cid<Bdasl>,
) -> Result<Option<Value>, Error> {
    open_map(cas, cid, kind, objects, relations)?
        .get(key.as_bytes())
        .context("read derived index")
}

fn open_map(
    cas: Arc<dyn Cas>,
    cid: Cid<Bdasl>,
    kind: IndexKind,
    objects: Cid<Bdasl>,
    relations: Cid<Bdasl>,
) -> Result<Map, Error> {
    let header = wire::untag(&wire::load(&*cas, cid)?, TAG)?;
    if header.len() != 4
        || header.get("objects") != Some(&Value::Link(objects))
        || header.get("relations") != Some(&Value::Link(relations))
    {
        return Err(invalid("derived index source"));
    }
    match (header.get("kind"), header.get("rows")) {
        (Some(Value::String(name)), Some(Value::Link(root))) if name == kind.name() => {
            Ok(Map::open_read_through(cas, *root))
        }
        _ => Err(invalid("derived index header")),
    }
}
