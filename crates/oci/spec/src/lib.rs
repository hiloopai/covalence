//! OCI types: digests, descriptors, manifests and repository names. No HTTP.
//!
//! The OCI (Open Container Initiative) specs define container images: the
//! [image spec] says how an image is laid out as JSON documents and blobs,
//! and the [distribution spec] how registries serve them. This crate follows
//! image spec v1.1.1 and distribution spec v1.1.1.
//!
//! A [CID] (content identifier) names bytes by their hash, tagged with how
//! to read the bytes and the hash function's [multihash] code. A raw CID
//! reads them as plain bytes. [`covalence_lib_cid`] implements them.
//!
//! - A [`Digest`] is `<algorithm>:<encoded>` ([image spec, Digests]). Any
//!   digest matching the grammar parses. The registered `sha256` and `sha512`
//!   can be computed, verified and converted to raw CIDs (multihash `0x12`
//!   and `0x13`) and back. Other algorithms parse but cannot be computed or
//!   verified: these include `blake3`, which the image spec registers after
//!   v1.1.1.
//! - [`Manifest`], [`Index`], [`Descriptor`] and [`Platform`] are the JSON
//!   documents, OCI or Docker schema 2, keeping fields they do not name in
//!   `extra`; these include image spec v1.1's `artifactType`, `subject` and
//!   descriptor `data`. A manifest's identity is the exact bytes pushed:
//!   parse them to inspect, but store and serve the bytes.
//! - [`Name`], [`Tag`] and [`Reference`] are validated repository names,
//!   tags, and the tag or digest a manifest is pulled by
//!   ([distribution spec, Pulling manifests]).
//! - [`ImageReference`] is `name[:tag][@digest]`, Docker's [reference] form
//!   without a registry host. [`RegistryReference`] is the same with one, and
//!   [`PinnedImage`] is `registry/name@digest`, which can never change.
//! - [`PlatformSelector`] is `os/architecture[/variant]`, and
//!   [`Index::select`] picks the one image manifest an index or Docker
//!   manifest list has for it, skipping attestation manifests.
//!
//! ```
//! use covalence_oci_spec::{Digest, ImageReference};
//! let digest = Digest::sha256(b"hello");
//! assert_eq!(digest.algorithm(), "sha256");
//! digest.verify(b"hello")?;
//! assert_eq!(Digest::from_cid(&digest.cid()?)?, digest);
//! let image: ImageReference = format!("library/ubuntu:24.04@{digest}").parse()?;
//! assert_eq!(image.name.as_str(), "library/ubuntu");
//! # Ok::<(), covalence_oci_spec::Error>(())
//! ```
//!
//! [image spec]: https://github.com/opencontainers/image-spec/tree/v1.1.1
//! [distribution spec]: https://github.com/opencontainers/distribution-spec/tree/v1.1.1
//! [image spec, Digests]: https://github.com/opencontainers/image-spec/blob/v1.1.1/descriptor.md#digests
//! [distribution spec, Pulling manifests]: https://github.com/opencontainers/distribution-spec/blob/v1.1.1/spec.md#pulling-manifests
//! [reference]: https://github.com/distribution/reference/blob/v0.6.0/reference.go
//! [CID]: https://github.com/multiformats/cid
//! [multihash]: https://github.com/multiformats/multihash

#![deny(missing_docs)]

mod digest;
mod manifest;
mod name;
mod platform;
mod registry;

use covalence_lib_error::snafu::Snafu;

pub use digest::{Algorithm, Digest};
pub use manifest::{Descriptor, Extra, Index, Manifest, Platform};
pub use name::{ImageReference, MAX_NAME_LEN, MAX_TAG_LEN, Name, Reference, Tag};
pub use platform::{ATTESTATION_MANIFEST, PlatformSelector, REFERENCE_TYPE};
pub use registry::{PinnedImage, RegistryReference, Repository};

/// Media types of OCI and Docker schema 2 content, from the image spec's
/// [Media Types](https://github.com/opencontainers/image-spec/blob/v1.1.1/media-types.md)
/// and Docker's
/// [Image Manifest V 2, Schema 2](https://distribution.github.io/distribution/spec/manifest-v2-2/).
pub mod media_type {
    /// An OCI image manifest.
    pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
    /// An OCI image index.
    pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
    /// An OCI image configuration.
    pub const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
    /// An OCI descriptor.
    pub const OCI_DESCRIPTOR: &str = "application/vnd.oci.descriptor.v1+json";
    /// An OCI layout's `oci-layout` file.
    pub const OCI_LAYOUT: &str = "application/vnd.oci.layout.header.v1+json";
    /// An uncompressed OCI layer tar.
    pub const OCI_LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
    /// A gzipped OCI layer tar.
    pub const OCI_LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
    /// A zstd-compressed OCI layer tar.
    pub const OCI_LAYER_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
    /// A Docker schema 2 image manifest.
    pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
    /// A Docker schema 2 manifest list.
    pub const DOCKER_MANIFEST_LIST: &str =
        "application/vnd.docker.distribution.manifest.list.v2+json";
    /// A Docker image configuration.
    pub const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
    /// A gzipped Docker layer tar.
    pub const DOCKER_LAYER: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
    /// A Docker layer to fetch from its descriptor's URLs.
    pub const DOCKER_FOREIGN_LAYER: &str =
        "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip";

    /// The manifest media types: image manifests and indexes, OCI and Docker.
    pub const MANIFESTS: [&str; 4] = [
        OCI_MANIFEST,
        OCI_INDEX,
        DOCKER_MANIFEST,
        DOCKER_MANIFEST_LIST,
    ];

    /// Whether `media_type` is an index or manifest list.
    pub fn is_index(media_type: &str) -> bool {
        media_type == OCI_INDEX || media_type == DOCKER_MANIFEST_LIST
    }

    /// Whether `media_type` is an image manifest, OCI or Docker schema 2.
    pub fn is_image_manifest(media_type: &str) -> bool {
        media_type == OCI_MANIFEST || media_type == DOCKER_MANIFEST
    }

    /// Whether `media_type` is an image configuration, OCI or Docker.
    pub fn is_image_config(media_type: &str) -> bool {
        media_type == OCI_CONFIG || media_type == DOCKER_CONFIG
    }

    /// Whether `media_type` is a layer tar the importer can read: an OCI
    /// layer, plain, gzip or Zstandard, or a gzipped Docker layer. Docker
    /// foreign layers are not.
    pub fn is_layer(media_type: &str) -> bool {
        matches!(
            media_type,
            OCI_LAYER | OCI_LAYER_GZIP | OCI_LAYER_ZSTD | DOCKER_LAYER
        )
    }
}

/// Errors from parsing and checking OCI types.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu), visibility(pub(crate)))]
#[non_exhaustive]
pub enum Error {
    /// Not a digest, or a registered algorithm's digest of the wrong form.
    #[snafu(display("invalid digest {digest:?}"))]
    Digest {
        /// The text.
        digest: String,
    },
    /// The digest's algorithm is not registered.
    #[snafu(display("unsupported digest algorithm {algorithm:?}"))]
    Unsupported {
        /// The algorithm.
        algorithm: String,
    },
    /// The bytes do not have the digest.
    #[snafu(display("the bytes do not match the digest"))]
    Mismatch,
    /// Not a repository name.
    #[snafu(display("invalid repository name {name:?}"))]
    Name {
        /// The text.
        name: String,
    },
    /// Not a tag.
    #[snafu(display("invalid tag {tag:?}"))]
    Tag {
        /// The text.
        tag: String,
    },
    /// Not an image reference of the expected form.
    #[snafu(display("invalid image reference {reference:?}"))]
    Reference {
        /// The text.
        reference: String,
    },
    /// Malformed JSON, or JSON of the wrong shape.
    #[snafu(display("json: {source}"))]
    Json {
        /// The parser's error.
        source: serde_json::Error,
    },
    /// A schema version other than 2.
    #[snafu(display("unsupported schema version {version}"))]
    SchemaVersion {
        /// The version.
        version: u32,
    },
    /// Not `os/architecture[/variant]`.
    #[snafu(display("invalid platform {platform:?}"))]
    Platform {
        /// The text.
        platform: String,
    },
    /// No index entry is for the platform.
    #[snafu(display("no image manifest for {platform}"))]
    PlatformNotFound {
        /// The platform asked for.
        platform: String,
    },
    /// Index entries for the platform name different manifests.
    #[snafu(display("more than one image manifest for {platform}"))]
    AmbiguousPlatform {
        /// The platform asked for.
        platform: String,
    },
    /// A descriptor has a media type where another is required.
    #[snafu(display("unexpected media type {media_type:?}"))]
    MediaType {
        /// The media type.
        media_type: String,
    },
    /// A descriptor's size is over a limit.
    #[snafu(display("{size} bytes is over the limit of {limit}"))]
    TooLarge {
        /// The descriptor's size.
        size: u64,
        /// The limit.
        limit: u64,
    },
}
