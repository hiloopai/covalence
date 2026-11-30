//! Import exact Git objects into a content-addressed store (CAS).
//!
//! [`Importer`] checks the Git hash over `kind SP length NUL content`, then
//! stores the unframed content. The persistent index is a Prolly map keyed by
//! the binary Git [content identifier (CID)](https://github.com/multiformats/cid),
//! including its hash format. Each value is `[kind, length, native CID]`.
//! Signing headers, tag messages and binary tree entries are opaque bytes:
//! import neither normalizes them nor attests to signatures or reachability.
//! A Git LFS pointer remains a blob; its payload may be checked separately.
#![deny(missing_docs)]

mod lfs;
pub use lfs::LfsPointer;

use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, GetExt};
use covalence_git_object::{
    Absence, Error as ObjectError, Kind, Lookup, Native, Object, ObjectFormat, Objects, Oid,
};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

/// Errors checking an object, storing its bytes or reading its index.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The object's format or framed hash is wrong.
    #[snafu(context(false), display("{source}"))]
    Object {
        /// The failed Git check.
        source: ObjectError,
    },
    /// Reading or writing a block failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store error.
        source: covalence_cas_trait::Error,
    },
    /// Building or reading the index failed.
    #[snafu(context(false), display("{source}"))]
    Index {
        /// The map error.
        source: covalence_cas_prolly::Error,
    },
    /// The store did not return the expected native key.
    #[snafu(display("content stored under another key"))]
    Rekeyed,
    /// One Git ID would name two different native records.
    #[snafu(display("conflicting objects for {id}"))]
    Conflict {
        /// The ambiguous Git ID.
        id: Oid,
    },
    /// An index value has the wrong shape or length.
    #[snafu(display("invalid Git index record"))]
    Record,
    /// The index names a content block the store cannot supply.
    #[snafu(display("missing indexed content {cid}"))]
    MissingContent {
        /// The missing native CID.
        cid: Blake3,
    },
    /// A Git LFS payload does not match the pointer's size or raw SHA-256.
    #[snafu(display("payload does not match LFS pointer"))]
    Payload,
}

fn check(format: ObjectFormat, id: Oid, object: &Object) -> Result<(), ObjectError> {
    format.expect(&id)?;
    if format.hash_object_checked(object.kind, &object.content)? != id {
        return Err(ObjectError::Corrupt { id });
    }
    Ok(())
}

fn store_content(cas: &dyn Cas, bytes: Bytes) -> Result<Blake3, Error> {
    let fact = Fact::<Blake3>::of(bytes);
    let cid = *fact.claim();
    if cas.put_fact(fact.widen())? != Cid::from(cid) {
        return Err(Error::Rekeyed);
    }
    Ok(cid)
}

/// Builds an index for one repository format without retaining object bodies.
pub struct Importer {
    cas: Arc<dyn Cas>,
    format: ObjectFormat,
    records: BTreeMap<Bytes, Native>,
}

impl Importer {
    /// Start an empty import; objects may arrive in any order.
    pub fn new(cas: Arc<dyn Cas>, format: ObjectFormat) -> Self {
        Self {
            cas,
            format,
            records: BTreeMap::new(),
        }
    }

    /// Check the claimed ID before storing the body and indexing its native CID.
    ///
    /// Repeating the same record is harmless. An error does not add a row.
    pub fn insert(&mut self, id: Oid, object: Object) -> Result<(), Error> {
        check(self.format, id, &object)?;
        let native = Native {
            kind: object.kind,
            len: object.content.len() as u64,
            cid: store_content(&*self.cas, object.content)?,
        };
        let key: Bytes = id.to_bytes().into();
        if self.records.get(&key).is_some_and(|old| *old != native) {
            return Err(Error::Conflict { id });
        }
        self.records.insert(key, native);
        Ok(())
    }

    /// Write the canonical index and return a checked object view.
    pub fn finish(self) -> Result<Index, Error> {
        let map = Map::build(
            self.cas.clone(),
            self.records.into_iter().map(|(key, record)| {
                (
                    key,
                    Value::List(vec![
                        Value::String(record.kind.as_str().into()),
                        Value::Integer(record.len as i64),
                        Value::Link(record.cid.into()),
                    ]),
                )
            }),
        )?;
        Ok(Index {
            cas: self.cas,
            format: self.format,
            map,
            imported: true,
        })
    }
}

/// A persistent index of Git IDs to exact, unframed content.
pub struct Index {
    cas: Arc<dyn Cas>,
    format: ObjectFormat,
    map: Map,
    imported: bool,
}

impl Index {
    /// Reopen an index without trusting its author's Git-to-native mappings.
    ///
    /// Reads check both hashes and the length. Only a locally built index
    /// supplies [`Objects::native`] hints without reading the content.
    pub fn open(cas: Arc<dyn Cas>, format: ObjectFormat, root: Cid<Bdasl>) -> Self {
        Self {
            map: Map::open(cas.clone(), root),
            cas,
            format,
            imported: false,
        }
    }

    /// The root CID of the Prolly map.
    pub fn root(&self) -> Cid<Bdasl> {
        self.map.root()
    }

    fn record(&self, id: &Oid) -> Result<Option<Native>, Error> {
        self.format.expect(id)?;
        let Some(value) = self.map.get(&id.to_bytes())? else {
            return Ok(None);
        };
        if let Value::List(fields) = value
            && let [Value::String(kind), Value::Integer(len), Value::Link(cid)] = fields.as_slice()
        {
            return Ok(Some(Native {
                kind: Kind::from_name(kind.as_bytes()).map_err(|_| Error::Record)?,
                len: (*len).try_into().map_err(|_| Error::Record)?,
                cid: cid.cast().map_err(|_| Error::Record)?,
            }));
        }
        Err(Error::Record)
    }
}

fn object_error(error: Error) -> ObjectError {
    match error {
        Error::Object { source } => source,
        other => ObjectError::Backend {
            source: Box::new(other),
        },
    }
}

impl Objects for Index {
    fn format(&self) -> ObjectFormat {
        self.format
    }

    fn get(&self, id: &Oid) -> Result<Lookup, ObjectError> {
        let Some(record) = self.record(id).map_err(object_error)? else {
            return Ok(Lookup::Absent(Absence::Missing));
        };
        let fact = self
            .cas
            .get_fact(&record.cid.into())
            .map_err(|error| object_error(error.into()))?
            .ok_or_else(|| object_error(Error::MissingContent { cid: record.cid }))?;
        let object = Object::new(record.kind, fact.bytes().clone());
        if object.content.len() as u64 != record.len {
            return Err(ObjectError::Corrupt { id: *id });
        }
        check(self.format, *id, &object)?;
        Ok(Lookup::Found(object))
    }

    fn native(&self, id: &Oid) -> Result<Option<Native>, ObjectError> {
        self.format.expect(id)?;
        if self.imported {
            self.record(id).map_err(object_error)
        } else {
            Ok(None)
        }
    }
}
