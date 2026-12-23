//! Project typed records onto DRISL maps.

use std::{fmt, marker::PhantomData, str::FromStr};

use crate::{decode_drisl, get_drisl};
use covalence_cas_trait::Get;
use covalence_lib_cid::Codec;
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;

use covalence_lib_cid::{Bdasl, Cid, HashFn};
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Deserializer, Serializer, de::DeserializeOwned},
};
use derive_where::derive_where;
use ipld_core::{cid, ipld::Ipld};

/// A native link that can occur inside a DRISL record.
pub type Link = Cid<Bdasl>;
use covalence_lib_error::snafu::Snafu;

/// A record that breaks its schema, or that could not be read.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The serialized data did not match its schema.
    #[snafu(display("invalid record: {message}"))]
    Schema {
        /// Explanation from the codec.
        message: String,
    },
    /// A field does not match the schema.
    #[snafu(display("invalid {field}: {reason}"))]
    Invalid {
        /// The field or record.
        field: &'static str,
        /// The rule it breaks.
        reason: &'static str,
    },
    /// The store returned no block for a link.
    #[snafu(display("missing {field} block {link}"))]
    Missing {
        /// The kind of record.
        field: &'static str,
        /// The absent target.
        link: Link,
    },
    /// The record could not be encoded or decoded as DRISL.
    #[snafu(context(false), display("{source}"))]
    Encoding {
        /// The codec failure.
        source: covalence_lib_dasl::Error,
    },
    /// The store failed, or returned bytes that do not match the link.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The storage or digest failure.
        source: covalence_cas_trait::Error,
    },
}

pub(crate) fn invalid(field: &'static str, reason: &'static str) -> Error {
    Error::Invalid { field, reason }
}

/// A record stored as one DRISL block and named by its content.
///
/// Equal records have equal bytes, so they have equal links. An optional
/// field that is absent has no key. Decoding rejects unknown fields.
pub trait Record: Serialize + DeserializeOwned + Sized {
    /// The link type that names this record.
    type Ref: Copy + Into<Link> + TryFrom<Link, Error = Error>;

    /// The record's name in errors.
    const NAME: &'static str;

    /// Check domain rules that cannot be expressed by Serde field types.
    fn validate(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Project Serde fields, native links and bytes into checked DASL values.
    fn to_value(&self) -> Result<Value, Error> {
        self.validate()?;
        let bytes = serde_ipld_dagcbor::to_vec(self).map_err(schema)?;
        Ok(Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)?)
    }

    /// Read a complete map.
    fn from_value(value: Value) -> Result<Self, Error> {
        let bytes = value.encode_with_profile(DecodeProfile::Bdasl)?;
        let record: Self = serde_ipld_dagcbor::from_slice(&bytes).map_err(schema)?;
        // Serde can normalize sets, omitted fields, tags and timestamps.
        // Never accept a second representation under a different address.
        if record.to_value()? != value {
            return Err(invalid(Self::NAME, "noncanonical fields"));
        }
        Ok(record)
    }

    /// The canonical block bytes.
    fn encode(&self) -> Result<Vec<u8>, Error> {
        Ok(self.to_value()?.encode_with_profile(DecodeProfile::Bdasl)?)
    }

    /// The link to the canonical block.
    fn link(&self) -> Result<Self::Ref, Error> {
        self.to_value()?.cid()?.try_into()
    }

    /// Check bytes against a link and decode them.
    fn decode(link: Self::Ref, bytes: Bytes) -> Result<Self, Error> {
        let link: Link = link.into();
        Self::from_value(decode_drisl(link.into(), bytes, DecodeProfile::Bdasl)?)
    }

    /// Read a record, checking its bytes against the link.
    fn load(store: &(impl Get + ?Sized), link: Self::Ref) -> Result<Self, Error> {
        let link: Link = link.into();
        let value = get_drisl(store, link.into(), DecodeProfile::Bdasl)?.ok_or(Error::Missing {
            field: Self::NAME,
            link,
        })?;
        Self::from_value(value)
    }
}

/// Require a target to be stored, without reading it.
pub fn require(
    store: &(impl Get + ?Sized),
    field: &'static str,
    target: impl Into<Link>,
) -> Result<(), Error> {
    let link = target.into();
    match store.size(&link.with_codec(Codec::Raw).into())? {
        Some(_) => Ok(()),
        None => Err(Error::Missing { field, link }),
    }
}

fn schema(error: impl fmt::Display) -> Error {
    Error::Schema {
        message: error.to_string(),
    }
}

/// A typed BLAKE3 record link. Set `RAW` to allow raw content too.
///
/// Construction checks the codec and hash. Loading the target checks its
/// schema. Human-readable encodings use CID text.
#[derive_where(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference<T, const RAW: bool = false>(Link, PhantomData<fn() -> T>);

impl<T, const RAW: bool> Reference<T, RAW> {
    /// Check a link without reading its target.
    pub fn new(link: Link) -> Result<Self, Error> {
        if link.hash() != HashFn::Blake3.code() || (!RAW && link.codec() != Codec::Drisl.code()) {
            return Err(invalid("link", "unexpected hash or codec"));
        }
        Ok(Self(link, PhantomData))
    }

    /// Return the native link.
    pub fn link(self) -> Link {
        self.0
    }
}

impl<T, const R: bool> From<Reference<T, R>> for Link {
    fn from(value: Reference<T, R>) -> Self {
        value.0
    }
}

impl<T, const R: bool> TryFrom<Link> for Reference<T, R> {
    type Error = Error;
    fn try_from(link: Link) -> Result<Self, Error> {
        Self::new(link)
    }
}

impl<T, const R: bool> FromStr for Reference<T, R> {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        Self::new(s.parse().map_err(schema)?)
    }
}

impl<T, const R: bool> fmt::Display for Reference<T, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T, const R: bool> Serialize for Reference<T, R> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            return s.collect_str(self);
        }
        cid::Cid::try_from(self.0.to_bytes())
            .map_err(covalence_lib_serde::serde::ser::Error::custom)?
            .serialize(s)
    }
}

impl<'de, T, const R: bool> Deserialize<'de> for Reference<T, R> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use covalence_lib_serde::serde::de::Error as _;
        // Internally tagged Serde enums buffer fields, which erases
        // is_human_readable but preserves the IPLD newtype for native links.
        let link = match Ipld::deserialize(d)? {
            Ipld::String(text) => return text.parse().map_err(D::Error::custom),
            Ipld::Link(link) => link,
            _ => return Err(D::Error::custom("expected a link")),
        };
        Self::new(Link::from_bytes(&link.to_bytes()).map_err(D::Error::custom)?)
            .map_err(D::Error::custom)
    }
}
