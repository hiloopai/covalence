#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use covalence_cas_prolly::{Edit, Map};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Blake3, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use sha1::{Digest, Sha1};

/// A stored map could not be read or written as a raw SHA-1 alias map.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// Reading or writing the underlying map failed.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The underlying map error.
        source: covalence_cas_prolly::Error,
    },
    /// An entry has a key of the wrong length or a noncanonical target value.
    #[snafu(display("invalid raw SHA-1 alias entry at {key:?}"))]
    InvalidEntry {
        /// The offending key.
        key: Bytes,
    },
}

/// Different target sets found under the same key during a merge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Conflict {
    /// SHA-1 digest of the unframed bytes.
    pub sha1: [u8; 20],
    /// All distinct raw BLAKE3 targets from both sides, in CID order.
    pub targets: BTreeSet<Blake3>,
}

/// An immutable raw SHA-1 alias map backed by a content-addressed store.
#[derive(Clone, Debug)]
pub struct RawSha1Map(Map);

impl RawSha1Map {
    /// Hash each input's unframed bytes with both algorithms and store the mappings.
    pub fn build(
        cas: Arc<dyn Cas>,
        inputs: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> Result<Self, Error> {
        let mut entries = BTreeMap::<[u8; 20], BTreeSet<Blake3>>::new();
        for input in inputs {
            let bytes = input.as_ref();
            entries
                .entry(Sha1::digest(bytes).into())
                .or_default()
                .insert(Blake3::of(bytes));
        }
        let entries = entries
            .into_iter()
            .map(|(key, targets)| (Bytes::copy_from_slice(&key), encode(targets)));
        Ok(Self(Map::build(cas, entries)?))
    }

    /// Name the stored map, including every target of every conflict.
    pub fn root(&self) -> Cid<Bdasl> {
        self.0.root()
    }

    /// Reopen a stored map without reading or authenticating its claims.
    pub fn open(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Self {
        Self(Map::open(cas, root))
    }

    /// Return all candidates for a key, or an empty set if it is absent.
    pub fn targets(&self, key: &[u8; 20]) -> Result<BTreeSet<Blake3>, Error> {
        self.0
            .get(key)?
            .map_or_else(|| Ok(BTreeSet::new()), |value| decode(key, value))
    }

    /// Store the union on the left store and report differing claims for shared keys.
    ///
    /// Reports are in key order. Identical target sets need no report, even
    /// when they already contain a collision. Neither input is modified.
    pub fn merge(&self, other: &Self) -> Result<(Self, Vec<Conflict>), Error> {
        let mut edits = Vec::new();
        let mut conflicts = Vec::new();
        for change in self.0.diff(&other.0)? {
            let Some(value) = change.new else { continue };
            let sha1 = change.key[..].try_into().map_err(|_| Error::InvalidEntry {
                key: change.key.clone(),
            })?;
            let mut targets = decode(&sha1, value)?;
            if let Some(old) = change.old {
                targets.extend(decode(&sha1, old)?);
                conflicts.push(Conflict {
                    sha1,
                    targets: targets.clone(),
                });
            }
            edits.push(Edit::Insert(change.key, encode(targets)));
        }
        Ok((Self(self.0.apply(edits)?), conflicts))
    }
}

fn encode(targets: BTreeSet<Blake3>) -> Value {
    let mut links = targets.into_iter().map(|cid| Value::Link(cid.into()));
    if links.len() == 1 {
        links.next().expect("one target")
    } else {
        Value::List(links.collect())
    }
}

fn decode(key: &[u8; 20], value: Value) -> Result<BTreeSet<Blake3>, Error> {
    let invalid = || Error::InvalidEntry {
        key: Bytes::copy_from_slice(key),
    };
    let links = match value {
        Value::Link(_) => vec![value],
        Value::List(links) if links.len() >= 2 => links,
        _ => return Err(invalid()),
    };
    let mut targets = BTreeSet::new();
    for link in links {
        let Value::Link(cid) = link else {
            return Err(invalid());
        };
        let target = Blake3::try_from(cid).map_err(|_| invalid())?;
        if targets.last().is_some_and(|last| *last >= target) {
            return Err(invalid());
        }
        targets.insert(target);
    }
    Ok(targets)
}
