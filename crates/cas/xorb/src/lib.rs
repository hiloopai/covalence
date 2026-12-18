#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod blob;
mod chunk;
mod wire;

pub use blob::{
    BlobManifest, XorbPackOptions, XorbSlice, XorbStore, XorbWindow, get_large_blob,
    get_large_blob_bytes, put_large_blob, put_large_blob_bytes, read_large_blob_range,
};
pub use chunk::{ChunkerConfig, chunk_bytes, chunk_reader};
pub use wire::{
    CompressionScheme, MAX_CHUNK_SIZE, MAX_XORB_BYTES, MAX_XORB_CHUNKS, XorbBuilder,
    XorbChunkHeader, XorbObject, XorbReader, bg4_regroup, bg4_split,
};

use covalence_lib_error::snafu::Snafu;

/// Errors from packing, reading or verifying blobs and xorbs.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A header, footer, manifest or range has an invalid field.
    #[snafu(display("invalid {field}"))]
    Invalid {
        /// The field or structure that failed validation.
        field: &'static str,
    },
    /// The chunk, pack or output exceeds its size or count limit.
    #[snafu(display("{what} exceeds its limit"))]
    Limit {
        /// The item that exceeded its limit.
        what: &'static str,
    },
    /// A digest or decoded length disagrees with the expected value.
    #[snafu(display("{what} failed integrity verification"))]
    Integrity {
        /// The item that failed verification.
        what: &'static str,
    },
    /// A referenced CAS block is absent.
    #[snafu(display("missing block {cid}"))]
    Missing {
        /// The requested block.
        cid: covalence_lib_cid::Cid,
    },
    /// A reader, writer or LZ4 frame failed.
    #[snafu(context(false), display("I/O: {source}"))]
    Io {
        /// The underlying error.
        source: std::io::Error,
    },
    /// A CAS operation failed.
    #[snafu(context(false), display("CAS: {source}"))]
    Cas {
        /// The underlying error.
        source: covalence_cas_trait::Error,
    },
    /// A manifest failed DRISL encoding or decoding.
    #[snafu(context(false), display("DRISL: {source}"))]
    Drisl {
        /// The underlying error.
        source: covalence_lib_dasl::Error,
    },
}
