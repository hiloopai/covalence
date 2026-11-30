//! Canonical typed membership indexes on a content-addressed store (CAS).
//!
//! Rows are keys in a sorted Prolly map with null values. A versioned
//! descriptor binds the map root to its row schema, even for the empty set.
//! Row bytes are opaque: the adapter defines one encoding per row and must
//! include all type discriminators (such as the hash format of a Git ID).
//! Membership does not pin the objects that the keys identify.
//!
//! A [CID](https://dasl.ing/cid.html) is a content identifier. Descriptors
//! and query names use [DRISL](https://dasl.ing/drisl.html), the deterministic
//! encoding of [DASL](https://dasl.ing/) (Data-Addressed Structures & Links).
#![deny(missing_docs)]

use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, GetExt, map};
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

const PROFILE: &str = "vc.cov.set.v1";

/// A storage or format failure while naming or reading a set.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The store could not read or write checked bytes.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The underlying failure.
        source: covalence_cas_trait::Error,
    },
    /// A membership map could not be built or verified.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The underlying failure.
        source: covalence_cas_prolly::Error,
    },
    /// A descriptor or query parameter could not be encoded or decoded.
    #[snafu(context(false), display("{source}"))]
    Codec {
        /// The underlying failure.
        source: covalence_lib_dasl::Error,
    },
    /// The requested descriptor is unavailable.
    #[snafu(display("missing typed set descriptor {cid}"))]
    Missing {
        /// The missing descriptor.
        cid: Cid<Bdasl>,
    },
    /// The set name, descriptor, or membership marker violates the profile.
    #[snafu(display("invalid typed set"))]
    InvalidSet,
    /// The store returned a different digest for the descriptor.
    #[snafu(display("store did not retain the typed set's digest"))]
    Rekeyed,
}

/// A stored set of canonical row bytes of one named kind.
#[derive(Debug, Clone)]
pub struct TypedSet {
    kind: String,
    rows: BTreeSet<Bytes>,
    cid: Cid<Bdasl>,
}

impl TypedSet {
    /// Sort and deduplicate the rows and store their typed membership index.
    pub fn build(
        cas: Arc<dyn Cas>,
        kind: &str,
        rows: impl IntoIterator<Item = Bytes>,
    ) -> Result<Self, Error> {
        if kind.is_empty() {
            return Err(Error::InvalidSet);
        }
        let rows: BTreeSet<_> = rows.into_iter().collect();
        let entries = rows.iter().cloned().map(|key| (key, Value::Null));
        let root = Map::build(cas.clone(), entries)?.root();
        let bytes = map([
            ("$type", Value::String(PROFILE.into())),
            ("kind", Value::String(kind.into())),
            ("members", Value::Link(root)),
        ])
        .encode()?;
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
        if !cas.put(bytes.into())?.same_multihash(&cid.into()) {
            return Err(Error::Rekeyed);
        }
        Ok(Self {
            kind: kind.into(),
            rows,
            cid,
        })
    }

    /// Load and verify the descriptor, every map node, and every membership marker.
    pub fn open(cas: Arc<dyn Cas>, cid: Cid<Bdasl>) -> Result<Self, Error> {
        if cid.format() != Format::DRISL_BLAKE3 {
            return Err(Error::InvalidSet);
        }
        let fact = cas.get_fact(&cid.into())?.ok_or(Error::Missing { cid })?;
        let Value::Map(mut record) = Value::from_fact(&fact)? else {
            return Err(Error::InvalidSet);
        };
        let (Some(Value::String(profile)), Some(Value::String(kind)), Some(Value::Link(root))) = (
            record.remove("$type"),
            record.remove("kind"),
            record.remove("members"),
        ) else {
            return Err(Error::InvalidSet);
        };
        if profile != PROFILE || kind.is_empty() || !record.is_empty() {
            return Err(Error::InvalidSet);
        }
        let members = Map::open(cas, root);
        members.verify()?;
        let mut rows = BTreeSet::new();
        for entry in members.range(..)? {
            let (row, marker) = entry?;
            if marker != Value::Null {
                return Err(Error::InvalidSet);
            }
            rows.insert(row);
        }
        Ok(Self { kind, rows, cid })
    }

    /// The descriptor name, independent of construction order or producing query.
    pub fn cid(&self) -> Cid<Bdasl> {
        self.cid
    }

    /// The row schema named by the descriptor.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The distinct row keys in byte order.
    pub fn rows(&self) -> &BTreeSet<Bytes> {
        &self.rows
    }
}

/// Name a request by its versioned operation, ordered immutable inputs and parameters.
///
/// Include semantic traversal and permission boundaries in `parameters`.
/// This name neither identifies a result set nor attests to coverage.
pub fn query_id(
    operation: &str,
    inputs: &[Cid<Bdasl>],
    parameters: Value,
) -> Result<Cid<Bdasl>, Error> {
    Ok(map([
        ("$type", Value::String("vc.cov.query.v1".into())),
        ("operation", Value::String(operation.into())),
        (
            "inputs",
            Value::List(inputs.iter().copied().map(Value::Link).collect()),
        ),
        ("parameters", parameters),
    ])
    .cid()?)
}
