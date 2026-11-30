#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod image;
mod layer;
mod rootfs;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_error::snafu::Snafu;

pub use image::{Image, ImageError, Limits, import, import_with_referrers};
pub use layer::Projection;
pub use rootfs::{Metadata, Rootfs};

/// A failure to verify a layer, project its entries or read a projection.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The block store failed an operation.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store error.
        source: covalence_cas_trait::Error,
    },
    /// The portable filesystem failed an operation.
    #[snafu(context(false), display("{source}"))]
    Filesystem {
        /// The filesystem error.
        source: covalence_cas_vfs::Error,
    },
    /// A metadata map failed an operation.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The map error.
        source: covalence_cas_prolly::Error,
    },
    /// A stored record failed to encode or decode.
    #[snafu(context(false), display("{source}"))]
    Encoding {
        /// The encoding error.
        source: covalence_lib_dasl::Error,
    },
    /// An OCI digest was invalid or unsupported.
    #[snafu(context(false), display("{source}"))]
    Digest {
        /// The digest error.
        source: covalence_oci_spec::Error,
    },
    /// Reading the layer or writing its verified spool failed.
    #[snafu(context(false), display("layer I/O: {source}"))]
    Io {
        /// The I/O error.
        source: std::io::Error,
    },
    /// The layer's compression or entry semantics are not supported.
    #[snafu(display("unsupported layer feature: {feature}"))]
    Unsupported {
        /// The rejected feature.
        feature: String,
    },
    /// The decoded layer was larger than the caller allowed.
    #[snafu(display("uncompressed layer exceeds {limit} bytes"))]
    LayerSize {
        /// The caller's decoded-byte ceiling.
        limit: u64,
    },
    /// The entire uncompressed layer did not match its DiffID.
    #[snafu(display("uncompressed layer digest mismatch"))]
    DiffId,
    /// The archive member cannot be represented as a safe filesystem change.
    #[snafu(display("invalid layer: {reason}"))]
    Archive {
        /// What was invalid about the member.
        reason: &'static str,
    },
    /// A failed layer application prevents using the incomplete projection.
    #[snafu(display("layer application failed; discard this projection"))]
    Incomplete,
    /// A projection or overlay record does not have the expected shape.
    #[snafu(display("invalid rootfs record"))]
    Record,
    /// A checked projection or overlay record is absent.
    #[snafu(display("missing rootfs record {cid}"))]
    Missing {
        /// The requested record name.
        cid: Cid<Bdasl>,
    },
    /// The store reported a key other than the content's computed name.
    #[snafu(display("rootfs record stored under another key"))]
    Rekeyed,
    /// An overlay does not bind the supplied basis or the replayed result.
    #[snafu(display("overlay basis or result mismatch"))]
    Overlay,
}
