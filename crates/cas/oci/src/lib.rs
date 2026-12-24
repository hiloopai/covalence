#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

#[cfg(unix)]
mod build_context;
mod canary;
mod canonical_tar;
mod convergence;
mod image;
mod layer;
mod recipe;
mod recipe_record;
mod rootfs;
mod rosetta;
mod runnable;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_error::snafu::Snafu;

#[cfg(unix)]
pub use build_context::{
    hash_build_context, hash_build_context_with_ignore, hash_reproducible_build_context,
};
pub use canary::{CanaryScanner, scan_secret_canary};
pub use canonical_tar::{encode_canonical_tar, parse_canonical_tar, write_canonical_tar};
pub use convergence::{Convergence, TreeVerification, converge, verify_convergence_independently};
pub use image::{
    Artifact, Closure, Image, ImageError, Limits, Source, import, import_artifact, import_from,
    import_platform, import_with_referrers,
};
pub use layer::Projection;
pub use recipe::Change;
pub use recipe_record::{
    Builder, PinnedSerialization, Recipe, RecipeError, ingest_recipe, ingest_recipe_with,
    load_recipe,
};
pub use rootfs::{Metadata, Rootfs};
pub use rosetta::{BlobInfo, Document, Evidence, Rosetta};
pub use runnable::{RunnableDescriptor, descriptor, runnable_identity, to_oci_config};

/// A failure to verify a layer, project its entries or read a projection.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A checked OCI document could not be obtained.
    #[snafu(context(false), display("{source}"))]
    Image {
        /// The original image error.
        source: Box<ImageError>,
    },
    /// OCI configuration could not be translated to or from JSON.
    #[snafu(context(false), display("OCI config: {source}"))]
    Json {
        /// The JSON error.
        source: serde_json::Error,
    },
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
    /// A [`Change::Metadata`] names a path with no entry.
    #[snafu(display("no entry at {path}"))]
    Absent {
        /// The path.
        path: covalence_cas_vfs::Path,
    },
}

impl From<ImageError> for Error {
    fn from(source: ImageError) -> Self {
        Self::Image {
            source: Box::new(source),
        }
    }
}
