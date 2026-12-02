use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_prolly::Map;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;

use crate::{
    Arena, Error, ObjectId, Operation, RelationSet,
    arena::{Entity, Rows, label},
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

fn project(rows: &Rows, relations: &RelationSet) -> Result<Projection, Error> {
    use IndexKind::*;
    let mut indexes = NumberRows::new();
    let number = |id: &ObjectId| -> Result<i64, Error> {
        let n = rows
            .get(id)
            .ok_or_else(|| invalid("index refers to unknown entity"))?
            .number
            .get();
        i64::try_from(n).context("represent number in DRISL")
    };
    let mut backlinks = BTreeMap::<String, (Vec<Value>, Vec<Value>)>::new();
    for (id, row) in rows {
        let n = number(id)?;
        backlinks.insert(n.to_string(), (vec![], vec![]));
        let mut insert = |kind, key: String, number| {
            indexes
                .entry(kind)
                .or_default()
                .entry(key)
                .or_default()
                .insert(number);
        };
        let family = row.entity.kind().label();
        insert(Kind, family.into(), n);
        insert(Slug, row.entity.slug().into(), n);
        for tag in row.entity.tags() {
            insert(Tag, tag.clone(), n);
        }
        match &row.entity {
            Entity::Work(w) => {
                insert(Kind, format!("{family}:{}", label(w.work_kind)?), n);
                for (kind, key) in work_keys(w) {
                    insert(kind, key, n);
                }
                if let Some(bibtex) = &w.bibtex {
                    insert(Bibkey, bibtex.key.clone(), n);
                }
                for author in w.authors.iter().chain(&w.contributors) {
                    insert(Author, author.name_key.clone(), n);
                }
            }
            Entity::Note(note) => {
                insert(Kind, format!("{family}:{}", label(note.note_kind)?), n);
                insert(Author, note.author.clone(), n);
            }
            Entity::Distillation(d) => {
                insert(Kind, format!("{family}:{}", label(d.distillation_kind)?), n);
                insert(Author, d.authored_by.clone(), n);
            }
            Entity::Collection(c) => {
                let members = indexes
                    .entry(Collection)
                    .or_default()
                    .entry(n.to_string())
                    .or_default();
                for item in &c.items {
                    members.insert(number(&item.target.object)?);
                }
            }
        }
    }
    for edge in &relations.edges {
        let from = number(&edge.from)?;
        let to = number(&edge.to)?;
        let kind = Value::String(label(edge.kind)?);
        let neighbor = |n| Value::List(vec![Value::Integer(n), kind.clone()]);
        backlinks
            .get_mut(&from.to_string())
            .expect("known origin")
            .1
            .push(neighbor(to));
        backlinks
            .get_mut(&to.to_string())
            .expect("known destination")
            .0
            .push(neighbor(from));
    }
    let mut projected = Projection::new();
    for (kind, index) in indexes {
        projected.insert(
            kind,
            index
                .into_iter()
                .map(|(key, nums)| {
                    (
                        key,
                        Value::List(nums.into_iter().map(Value::Integer).collect()),
                    )
                })
                .collect(),
        );
    }
    projected.insert(
        Backlinks,
        backlinks
            .into_iter()
            .map(|(key, (inbound, outbound))| {
                (
                    key,
                    crate::wire::tagged(
                        "vc.cov.lit.neighborhood.v1",
                        BTreeMap::from([
                            ("inbound".into(), Value::List(inbound)),
                            ("outbound".into(), Value::List(outbound)),
                        ]),
                    ),
                )
            })
            .collect(),
    );
    Ok(projected)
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
        let header = wire::tagged(
            TAG,
            BTreeMap::from([
                ("kind".into(), Value::String(kind.name().into())),
                ("objects".into(), Value::Link(source)),
                ("relations".into(), Value::Link(relation_cid)),
                ("rows".into(), Value::Link(map.root())),
            ]),
        );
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
    let header = wire::untag(&wire::load(&*cas, cid)?, TAG)?;
    if header.len() != 4
        || header.get("objects") != Some(&Value::Link(objects))
        || header.get("relations") != Some(&Value::Link(relations))
    {
        return Err(invalid("derived index source"));
    }
    match (header.get("kind"), header.get("rows")) {
        (Some(Value::String(name)), Some(Value::Link(root))) if name == kind.name() => {
            Map::open_read_through(cas, *root)
                .get(key.as_bytes())
                .context("read derived index")
        }
        _ => Err(invalid("derived index header")),
    }
}
