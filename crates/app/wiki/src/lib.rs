#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use covalence_cas_object_index::{Commit, Limits, ObjectIndex};
use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, GetExt, map};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use covalence_lib_error::snafu::Snafu;

/// The reproducible extraction rules specified in this crate's profile.
pub const EXTRACTOR: &str = "vc.cov.wiki.catalogue.v1";

/// Failures that prevent an exact catalogue result.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The source commit or its reachable history failed admission.
    #[snafu(context(false), display("{source}"))]
    History {
        /// The commit or object-index error.
        source: covalence_cas_object_index::Error,
    },
    /// A source map could not be scanned.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The Prolly map error.
        source: covalence_cas_prolly::Error,
    },
    /// A checked read or write failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store error.
        source: covalence_cas_trait::Error,
    },
    /// An entry could not be encoded or decoded.
    #[snafu(context(false), display("{source}"))]
    Codec {
        /// The DASL error.
        source: covalence_lib_dasl::Error,
    },
    /// The source does not meet the extractor's input rules.
    #[snafu(display("invalid catalogue source: {reason}"))]
    Invalid {
        /// The failed input rule.
        reason: &'static str,
    },
    /// The index is absent, or its kind, source, extractor or rows do not match replay.
    #[snafu(display("index does not match checked replay"))]
    Mismatch,
}

/// The three projections supported by the v1 extractor.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// Exact DOI string to paper ID.
    Doi,
    /// Exact title string to the ordered set of matching IDs.
    Name,
    /// Ordered pairs of paper and editable note IDs.
    Relation,
}

impl Kind {
    /// The stable spelling used in an index block.
    pub fn label(self) -> &'static str {
        match self {
            Self::Doi => "doi",
            Self::Name => "name",
            Self::Relation => "relation",
        }
    }
}

fn text<'a>(fields: &'a BTreeMap<String, Value>, key: &'static str) -> Result<&'a str, Error> {
    match fields.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s),
        _ => Err(Error::Invalid { reason: key }),
    }
}

/// An exact, in-memory replay of one admitted source's three indexes.
pub struct Catalogue {
    source: Cid<Bdasl>,
    doi: Value,
    name: Value,
    relation: Value,
}

impl Catalogue {
    /// Read the selected commit on authorized, stable storage and scan its primary object map.
    pub fn scan(cas: Arc<dyn Cas>, commit: Cid<Bdasl>, limits: Limits) -> Result<Self, Error> {
        ObjectIndex::admit_history(cas.clone(), commit, limits)?;
        let header = Commit::open(&*cas, commit)?;
        let source = ObjectIndex::open(cas.clone(), header.state)?.objects_root();
        let objects = Map::open_read_through(cas.clone(), source);
        let mut doi = BTreeMap::new();
        let mut names: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut relations = Vec::new();
        let mut notes = BTreeSet::new();
        for row in objects.range(..)? {
            let (id, content) = row?;
            let Value::Link(cid) = content else {
                return Err(Error::Invalid {
                    reason: "object link",
                });
            };
            let fact = cas.get_fact(&cid.into())?.ok_or(Error::Invalid {
                reason: "object unavailable",
            })?;
            let Value::Map(fields) = Value::from_fact(&fact)? else {
                return Err(Error::Invalid {
                    reason: "object record",
                });
            };
            match text(&fields, "kind")? {
                "note" => {
                    notes.insert(id);
                    continue;
                }
                "paper" => {
                    let Some(Value::Bytes(note)) = fields.get("note") else {
                        return Err(Error::Invalid { reason: "note ID" });
                    };
                    if !matches!(fields.get("pdf"), Some(Value::Link(c)) if c.format() == Format::BLAKE3)
                    {
                        return Err(Error::Invalid {
                            reason: "raw PDF link",
                        });
                    }
                    if doi
                        .insert(text(&fields, "doi")?.into(), Value::Bytes(id.clone()))
                        .is_some()
                    {
                        return Err(Error::Invalid {
                            reason: "duplicate DOI",
                        });
                    }
                    relations.push((id.clone(), note.clone()));
                }
                "article" => (),
                _ => {
                    return Err(Error::Invalid {
                        reason: "unknown kind",
                    });
                }
            }
            names
                .entry(text(&fields, "title")?.into())
                .or_default()
                .push(Value::Bytes(id));
        }
        if relations.iter().any(|(_, note)| !notes.contains(note)) {
            return Err(Error::Invalid {
                reason: "paper refers to a non-note",
            });
        }
        Ok(Self {
            source,
            doi: Value::Map(doi),
            name: Value::Map(
                names
                    .into_iter()
                    .map(|(key, ids)| (key, Value::List(ids)))
                    .collect(),
            ),
            relation: Value::List(
                relations
                    .into_iter()
                    .map(|(a, b)| Value::List(vec![Value::Bytes(a), Value::Bytes(b)]))
                    .collect(),
            ),
        })
    }

    fn block(&self, kind: Kind) -> Value {
        let rows = match kind {
            Kind::Doi => &self.doi,
            Kind::Name => &self.name,
            Kind::Relation => &self.relation,
        };
        map([
            ("source", Value::Link(self.source)),
            ("extractor", Value::String(EXTRACTOR.into())),
            ("kind", Value::String(kind.label().into())),
            ("rows", rows.clone()),
        ])
    }

    /// Write a self-describing canonical index block and return its typed CID.
    pub fn store(&self, cas: &dyn Cas, kind: Kind) -> Result<Cid<Bdasl>, Error> {
        let block = self.block(kind);
        let cid = block.cid()?;
        if !cas.put(block.encode()?.into())?.same_multihash(&cid.into()) {
            return Err(Error::Mismatch);
        }
        Ok(cid)
    }

    /// Admit an external index only if its typed CID and checked bytes match this replay exactly.
    pub fn verify(&self, cas: &dyn Cas, kind: Kind, supplied: Cid<Bdasl>) -> Result<(), Error> {
        let expected = self.block(kind);
        if expected.cid()? != supplied {
            return Err(Error::Mismatch);
        }
        let fact = cas.get_fact(&supplied.into())?.ok_or(Error::Mismatch)?;
        if fact.bytes().as_ref() != expected.encode()? {
            return Err(Error::Mismatch);
        }
        Ok(())
    }
}
