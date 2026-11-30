#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod index;
mod reader;
mod transfer;
mod wire;
mod writer;

use std::io;

use covalence_lib_cid::Cid;
use covalence_lib_error::snafu::Snafu;

pub use index::{CarIndex, IndexFormat};
pub use reader::{CarStreamReader, CarV2Reader};
pub use transfer::{
    ImportReport, export_blocks, export_blocks_to, export_closure, export_closure_to, import_car,
};
pub use wire::{CarV2Header, FULLY_INDEXED, PRAGMA};
pub use writer::{CarV2Builder, CarV2WriteOptions, CarV2Writer, write_car_v2_to_vec};

/// Resource limits for archive parsing and writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarLimits {
    /// Maximum length of a block section, including its CID.
    pub max_section_size: u64,
    /// Maximum length of the encoded CARv1 header.
    pub max_header_size: u64,
    /// Maximum number of block sections, including duplicates.
    pub max_blocks: usize,
    /// Maximum bytes before the index, including framing and padding.
    pub max_total_bytes: u64,
    /// Maximum bytes in the encoded index, including its codec.
    pub max_index_size: u64,
}

impl Default for CarLimits {
    fn default() -> Self {
        Self {
            max_section_size: 68 * 1024 * 1024,
            max_header_size: 1024 * 1024,
            max_blocks: 1_000_000,
            max_total_bytes: 64 * 1024 * 1024 * 1024,
            max_index_size: 64 * 1024 * 1024,
        }
    }
}

/// An archive could not be read, verified, or written.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// An underlying input or output operation failed.
    #[snafu(transparent)]
    Io {
        /// The underlying error.
        source: io::Error,
    },
    /// CARv1 header encoding, decoding, or section writing failed.
    #[snafu(transparent)]
    CarV1 {
        /// The underlying error.
        source: iroh_car::Error,
    },
    /// A CID could not be decoded or its block failed verification.
    #[snafu(transparent)]
    Cid {
        /// The underlying error.
        source: covalence_lib_cid::Error,
    },
    /// A DRISL block could not be decoded.
    #[snafu(transparent)]
    Drisl {
        /// The underlying error.
        source: covalence_lib_dasl::Error,
    },
    /// A store operation failed.
    #[snafu(transparent)]
    Store {
        /// The underlying error.
        source: covalence_cas_trait::Error,
    },
    /// The archive has an invalid field or inconsistent framing.
    #[snafu(display("invalid CAR: {reason}"))]
    Invalid {
        /// The field or framing error.
        reason: &'static str,
    },
    /// A configured resource limit was exceeded.
    #[snafu(display("CAR limit exceeded: {resource}"))]
    Limit {
        /// The resource that exceeded its limit.
        resource: &'static str,
    },
    /// A block requested for export was absent from the store.
    #[snafu(display("missing CAR block {cid}"))]
    Missing {
        /// The requested block.
        cid: Cid,
    },
}

fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

fn limit(resource: &'static str) -> Error {
    Error::Limit { resource }
}

/// Convert a Covalence CID to the CID type used by the CARv1 codec.
pub fn to_iroh_cid(cid: &Cid) -> Result<cid::Cid, Error> {
    let bytes = cid.to_bytes();
    let parsed = cid::Cid::try_from(bytes.as_slice()).map_err(iroh_car::Error::from)?;
    if parsed.to_bytes() != bytes {
        return Err(invalid("noncanonical CID"));
    }
    Ok(parsed)
}

/// Convert the CARv1 codec's CID to a Covalence CIDv1.
pub fn from_iroh_cid(cid: &cid::Cid) -> Result<Cid, Error> {
    Ok(Cid::from_bytes(&cid.to_bytes())?)
}
