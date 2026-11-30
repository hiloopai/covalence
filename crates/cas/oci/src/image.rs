//! Exact OCI image storage with a separate, platform-specific filesystem projection.
//!
//! Import accepts a flat [OCI image index] of runnable image manifests. It
//! checks the entire graph, but projects only the requested Linux platform.
//! Export emits the original blobs, not reserialized JSON or reconstructed layers.
//! Nested indexes, Docker media types, and artifacts inside the index are not
//! supported. Explicit referrers are imported separately.
//!
//! [OCI image index]: https://github.com/opencontainers/image-spec/blob/v1.1.1/image-index.md

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Claim, Codec, Fact, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, ResultExt, Snafu, ensure};
use covalence_lib_serde::{Deserialize, Serialize};
use covalence_oci_spec::{Descriptor, Digest, Index, Manifest, Platform, media_type};

use crate::{Projection, Rootfs, layer::decode_layer};

const RECORD_TYPE: &str = "covalence.oci.image.v1";

/// Admission limits for importing or reopening an exact image.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum size of one original blob or the local image record.
    pub max_blob_bytes: u64,
    /// Maximum sum of original blob sizes, counting each OCI digest once.
    pub max_total_bytes: u64,
    /// Maximum descriptor visits, including repeated references and subjects.
    pub max_descriptors: usize,
    /// Maximum uncompressed bytes for each image layer, on any platform.
    pub max_uncompressed_layer_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_blob_bytes: 512 * 1024 * 1024,
            max_total_bytes: 4 * 1024 * 1024 * 1024,
            max_descriptors: 16_384,
            max_uncompressed_layer_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// An admitted OCI image index and the projected root filesystem of one entry.
pub struct Image {
    cas: Arc<dyn Cas>,
    record: Cid<Bdasl>,
    inputs: Inputs,
    selected: Descriptor,
    rootfs: Rootfs,
    blobs: BTreeMap<Digest, Blob>,
}

/// Import every image in a flat OCI index and project one explicit platform.
///
/// The requested platform must use `linux` and equal exactly one index
/// entry's `platform`, including optional fields and features. The image
/// config must agree with that descriptor. Other platforms' layers are
/// decoded and checked against their DiffIDs, but their tar contents are
/// not projected or checked.
///
/// `fetch` supplies original bytes, including for descriptors with URLs or
/// inline data. The importer performs no network I/O itself and reads one
/// whole blob at a time. An error may leave unreferenced blocks, but does not
/// publish an image record.
pub fn import(
    cas: Arc<dyn Cas>,
    index: &Descriptor,
    platform: &Platform,
    fetch: impl FnMut(&Descriptor) -> Result<Bytes, ImageError>,
    limits: Limits,
) -> Result<Image, ImageError> {
    import_with_referrers(cas, index, platform, &[], fetch, limits)
}

/// Import an image index and explicitly supplied OCI artifact manifests.
///
/// Each artifact must name this index or one of its image manifests as its
/// subject, and have a non-image config. Artifact configs and layers are
/// opaque blobs, not projected layers or nested manifests. No discovery,
/// signature verification, or recursive referrer traversal is performed.
pub fn import_with_referrers(
    cas: Arc<dyn Cas>,
    index: &Descriptor,
    platform: &Platform,
    referrers: &[Descriptor],
    mut fetch: impl FnMut(&Descriptor) -> Result<Bytes, ImageError>,
    limits: Limits,
) -> Result<Image, ImageError> {
    ensure!(
        referrers.len() < limits.max_descriptors,
        LimitSnafu {
            what: "descriptor count"
        }
    );
    let inputs = Inputs {
        index: index.clone(),
        platform: platform.clone(),
        referrers: referrers.to_vec(),
    };
    let metadata = encode_inputs(&inputs)?;
    check_limit(metadata.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let admitted = admit(&cas, &inputs, Source::Fetch(&mut fetch), limits)?;
    let record = map([
        ("$type", Value::String(RECORD_TYPE.into())),
        ("inputs", Value::Bytes(metadata)),
        ("rootfs", Value::Link(admitted.rootfs.root())),
        ("blobs", Value::Map(admitted.links())),
    ]);
    let bytes: Bytes = record.encode()?.into();
    check_limit(bytes.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let record = write_block(cas.as_ref(), bytes, Codec::Drisl)?;
    Ok(admitted.into_image(cas, record, inputs))
}

impl Image {
    /// Reopen and revalidate an image record, without fetching from outside the store.
    ///
    /// This checks both identities of each blob and replays the selected
    /// layers to check the rootfs link. Replay writes projection blocks, so
    /// the store must support writes even when reopening an existing image.
    pub fn open(cas: Arc<dyn Cas>, record: Cid<Bdasl>, limits: Limits) -> Result<Self, ImageError> {
        ensure!(record.format() == Format::DRISL_BLAKE3, RecordSnafu);
        let bytes = cas
            .get(&record.into())?
            .context(MissingBlockSnafu { cid: record })?;
        check_limit(bytes.len() as u64, limits.max_blob_bytes, "record bytes")?;
        record.check(&bytes)?;
        let Value::Map(fields) = Value::decode(&bytes)? else {
            return RecordSnafu.fail();
        };
        let (Some(Value::String(kind)), Some(Value::Bytes(metadata)), Some(Value::Map(links))) = (
            fields.get("$type"),
            fields.get("inputs"),
            fields.get("blobs"),
        ) else {
            return RecordSnafu.fail();
        };
        ensure!(fields.len() == 4 && kind == RECORD_TYPE, RecordSnafu);
        let root = checked_link(fields.get("rootfs"), Format::DRISL_BLAKE3)?;
        ensure!(
            links.len() <= limits.max_descriptors,
            LimitSnafu {
                what: "descriptor count"
            }
        );
        let inputs: Inputs = serde_json::from_slice(metadata).context(JsonSnafu {
            what: "record inputs",
        })?;
        let admitted = admit(&cas, &inputs, Source::Record(links), limits)?;
        ensure!(
            admitted.blobs.len() == links.len() && admitted.rootfs.root() == root,
            RecordSnafu
        );
        Ok(admitted.into_image(cas, record, inputs))
    }

    /// The native CID of the versioned image record.
    pub fn record(&self) -> Cid<Bdasl> {
        self.record
    }

    /// The descriptor of the full original index.
    pub fn index(&self) -> &Descriptor {
        &self.inputs.index
    }

    /// The selected image manifest's descriptor from the index.
    pub fn manifest(&self) -> &Descriptor {
        &self.selected
    }

    /// The explicitly requested platform.
    pub fn platform(&self) -> &Platform {
        &self.inputs.platform
    }

    /// The supplied referrer descriptors, in input order.
    pub fn referrers(&self) -> &[Descriptor] {
        &self.inputs.referrers
    }

    /// The filesystem derived from the selected image's ordered layers.
    pub fn rootfs(&self) -> &Rootfs {
        &self.rootfs
    }

    /// The native raw CID for an admitted OCI digest, if present.
    pub fn native_cid(&self, digest: &Digest) -> Option<Cid<Bdasl>> {
        self.blobs.get(digest).map(|blob| blob.cid)
    }

    /// Emit exact original blobs, starting with the index and then by digest.
    ///
    /// Each digest is emitted once, even when descriptors share it. The
    /// original JSON retains every descriptor, including each alias. Each
    /// blob is checked again before emission. On error, earlier callbacks
    /// may already have received verified blobs.
    pub fn export(
        &self,
        mut emit: impl FnMut(&Descriptor, Bytes) -> Result<(), ImageError>,
    ) -> Result<(), ImageError> {
        let index = &self.inputs.index.digest;
        let first = &self.blobs[index];
        emit(&first.descriptor, first.read(self.cas.as_ref())?)?;
        for (digest, blob) in &self.blobs {
            if digest != index {
                emit(&blob.descriptor, blob.read(self.cas.as_ref())?)?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for Image {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Image")
            .field("record", &self.record)
            .field("index", &self.inputs.index.digest)
            .field("manifest", &self.selected.digest)
            .field("rootfs", &self.rootfs.root())
            .finish_non_exhaustive()
    }
}

/// An error admitting, reopening or exporting an exact OCI image.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum ImageError {
    /// The declared media type or graph shape is outside the supported layout.
    #[snafu(display("unsupported OCI layout: {reason}"))]
    Unsupported {
        /// The unsupported role or shape.
        reason: &'static str,
    },
    /// A bound on input size or graph work was exceeded.
    #[snafu(display("OCI admission limit exceeded: {what}"))]
    Limit {
        /// The quantity over its limit.
        what: &'static str,
    },
    /// The index does not name the requested platform.
    #[snafu(display("no image manifest matches the requested platform"))]
    PlatformNotFound,
    /// More than one index entry names the requested platform.
    #[snafu(display("more than one image manifest matches the requested platform"))]
    AmbiguousPlatform,
    /// A supported document has inconsistent content or metadata.
    #[snafu(display("invalid OCI image: {reason}"))]
    Invalid {
        /// The consistency check that failed.
        reason: &'static str,
    },
    /// An OCI blob has the wrong length.
    #[snafu(display("OCI blob {digest}: expected {expected} bytes, got {actual}"))]
    Size {
        /// The blob's declared digest.
        digest: Digest,
        /// The descriptor's size.
        expected: u64,
        /// The actual size.
        actual: u64,
    },
    /// A required native CAS block was missing.
    #[snafu(display("missing OCI CAS block {cid}"))]
    MissingBlock {
        /// The missing native block's CID.
        cid: Cid<Bdasl>,
    },
    /// The local record or one of its bindings is invalid or unsupported.
    #[snafu(display("invalid or unsupported OCI image record"))]
    Record,
    /// The store returned a different key from the one computed locally.
    #[snafu(display("CAS returned the wrong key for an OCI write"))]
    StoreKey,
    /// An OCI digest or document could not be verified.
    #[snafu(context(false), display("OCI verification: {source}"))]
    Spec {
        /// The OCI error.
        source: covalence_oci_spec::Error,
    },
    /// JSON metadata could not be read or written.
    #[snafu(display("invalid JSON for OCI {what}: {source}"))]
    Json {
        /// The role of the JSON document.
        what: &'static str,
        /// The JSON error.
        source: serde_json::Error,
    },
    /// An operation on the content-addressed store failed.
    #[snafu(context(false), display("OCI CAS operation: {source}"))]
    Store {
        /// The CAS error.
        source: covalence_cas_trait::Error,
    },
    /// A native block did not match its CID.
    #[snafu(context(false), display("OCI native block: {source}"))]
    Cid {
        /// The CID error.
        source: covalence_lib_cid::Error,
    },
    /// The native record could not be read or written as DRISL.
    #[snafu(context(false), display("OCI record encoding: {source}"))]
    Encoding {
        /// The record codec error.
        source: covalence_lib_dasl::Error,
    },
    /// Layer decoding, DiffID checking or filesystem projection failed.
    #[snafu(context(false), display("OCI layer: {source}"))]
    Projection {
        /// The layer or projection error.
        source: crate::Error,
    },
    /// A caller's fetch or export callback failed.
    #[snafu(display("OCI transfer: {source}"))]
    Transfer {
        /// The caller's error.
        source: covalence_lib_error::BoxError,
    },
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Inputs {
    index: Descriptor,
    platform: Platform,
    referrers: Vec<Descriptor>,
}

fn encode_inputs(inputs: &Inputs) -> Result<Bytes, ImageError> {
    let bytes = serde_json::to_vec(inputs).context(JsonSnafu {
        what: "record inputs",
    })?;
    let decoded: Inputs = serde_json::from_slice(&bytes).context(JsonSnafu {
        what: "record inputs",
    })?;
    ensure!(
        &decoded == inputs,
        InvalidSnafu {
            reason: "input fields shadow OCI metadata"
        }
    );
    Ok(bytes.into())
}

struct Blob {
    descriptor: Descriptor,
    cid: Cid<Bdasl>,
}

impl Blob {
    fn read(&self, cas: &dyn Cas) -> Result<Bytes, ImageError> {
        read_blob(cas, &self.descriptor, self.cid)
    }
}

struct Admitted {
    selected: Descriptor,
    rootfs: Rootfs,
    blobs: BTreeMap<Digest, Blob>,
}

impl Admitted {
    fn links(&self) -> BTreeMap<String, Value> {
        self.blobs
            .iter()
            .map(|(digest, blob)| (digest.to_string(), Value::Link(blob.cid)))
            .collect()
    }

    fn into_image(self, cas: Arc<dyn Cas>, record: Cid<Bdasl>, inputs: Inputs) -> Image {
        Image {
            cas,
            record,
            inputs,
            selected: self.selected,
            rootfs: self.rootfs,
            blobs: self.blobs,
        }
    }
}

type Fetch<'a> = dyn FnMut(&Descriptor) -> Result<Bytes, ImageError> + 'a;

enum Source<'a> {
    Fetch(&'a mut Fetch<'a>),
    Record(&'a BTreeMap<String, Value>),
}

struct Loader<'a> {
    cas: &'a dyn Cas,
    source: Source<'a>,
    max_blob_bytes: u64,
    remaining_bytes: u64,
    remaining_descriptors: usize,
    blobs: BTreeMap<Digest, Blob>,
}

impl Loader<'_> {
    fn load(&mut self, descriptor: &Descriptor) -> Result<Bytes, ImageError> {
        self.remaining_descriptors =
            self.remaining_descriptors
                .checked_sub(1)
                .context(LimitSnafu {
                    what: "descriptor count",
                })?;
        check_limit(descriptor.size, self.max_blob_bytes, "blob bytes")?;
        ensure!(
            descriptor.digest.registered().is_some(),
            UnsupportedSnafu {
                reason: "descriptor digest algorithm"
            }
        );
        if let Some(blob) = self.blobs.get(&descriptor.digest) {
            check_size(descriptor, blob.descriptor.size)?;
            let bytes = read_blob(self.cas, descriptor, blob.cid)?;
            check_inline(descriptor, &bytes)?;
            return Ok(bytes);
        }
        self.remaining_bytes =
            self.remaining_bytes
                .checked_sub(descriptor.size)
                .context(LimitSnafu {
                    what: "total blob bytes",
                })?;
        let (cid, bytes) = match &mut self.source {
            Source::Fetch(fetch) => {
                let bytes = fetch(descriptor)?;
                verify_blob(descriptor, &bytes)?;
                check_inline(descriptor, &bytes)?;
                let cid = write_block(self.cas, bytes.clone(), Codec::Raw)?;
                (cid, bytes)
            }
            Source::Record(links) => {
                let cid = checked_link(links.get(descriptor.digest.as_str()), Format::BLAKE3)?;
                let bytes = read_blob(self.cas, descriptor, cid)?;
                check_inline(descriptor, &bytes)?;
                (cid, bytes)
            }
        };
        self.blobs.insert(
            descriptor.digest.clone(),
            Blob {
                descriptor: descriptor.clone(),
                cid,
            },
        );
        Ok(bytes)
    }
}

fn admit<'a>(
    cas: &'a Arc<dyn Cas>,
    inputs: &Inputs,
    source: Source<'a>,
    limits: Limits,
) -> Result<Admitted, ImageError> {
    ensure!(
        inputs.platform.os == "linux",
        UnsupportedSnafu {
            reason: "rootfs projection requires a Linux platform"
        }
    );
    require_media(
        inputs.index.media_type.as_str(),
        media_type::OCI_INDEX,
        "root must be an OCI image index",
    )?;
    let mut loader = Loader {
        cas: cas.as_ref(),
        source,
        max_blob_bytes: limits.max_blob_bytes,
        remaining_bytes: limits.max_total_bytes,
        remaining_descriptors: limits.max_descriptors,
        blobs: BTreeMap::new(),
    };
    let index = Index::from_json(&loader.load(&inputs.index)?)?;
    check_document_media(&inputs.index, index.media_type.as_deref())?;
    ensure!(
        !index.extra.contains_key("subject") && !index.extra.contains_key("artifactType"),
        UnsupportedSnafu {
            reason: "artifact index"
        }
    );
    let mut selected = None;
    for (position, entry) in index.manifests.iter().enumerate() {
        require_media(
            entry.media_type.as_str(),
            media_type::OCI_MANIFEST,
            "index entries must be OCI image manifests",
        )?;
        if entry.platform.as_ref() == Some(&inputs.platform) {
            ensure!(selected.replace(position).is_none(), AmbiguousPlatformSnafu);
        }
    }
    let selected = selected.context(PlatformNotFoundSnafu)?;
    let mut projection = Projection::new(cas.clone());
    let mut verified_layers = BTreeSet::new();
    for (position, entry) in index.manifests.iter().enumerate() {
        let manifest = load_manifest(&mut loader, entry)?;
        ensure!(
            !manifest.extra.contains_key("subject") && !manifest.extra.contains_key("artifactType"),
            UnsupportedSnafu {
                reason: "artifacts inside the image index"
            }
        );
        require_media(
            manifest.config.media_type.as_str(),
            media_type::OCI_CONFIG,
            "image config media type",
        )?;
        let config: Config =
            serde_json::from_slice(&loader.load(&manifest.config)?).context(JsonSnafu {
                what: "image config",
            })?;
        config.check(entry.platform.as_ref(), manifest.layers.len())?;
        for (layer, diff_id) in manifest.layers.iter().zip(&config.rootfs.diff_ids) {
            ensure!(
                matches!(
                    layer.media_type.as_str(),
                    media_type::OCI_LAYER | media_type::OCI_LAYER_GZIP | media_type::OCI_LAYER_ZSTD
                ),
                UnsupportedSnafu {
                    reason: "image layer media type"
                }
            );
            ensure!(
                diff_id.registered().is_some(),
                UnsupportedSnafu {
                    reason: "DiffID algorithm"
                }
            );
            let bytes = loader.load(layer)?;
            let max = limits.max_uncompressed_layer_bytes;
            let layer_key = (
                layer.digest.clone(),
                layer.media_type.clone(),
                diff_id.clone(),
            );
            if position == selected {
                projection.apply(&layer.media_type, &bytes, diff_id, max)?;
                verified_layers.insert(layer_key);
            } else if verified_layers.insert(layer_key) {
                decode_layer(&layer.media_type, &bytes, diff_id, max)?;
            }
        }
    }
    load_referrers(&mut loader, inputs, &index)?;
    let rootfs = projection.finish()?;
    Ok(Admitted {
        selected: index
            .manifests
            .into_iter()
            .nth(selected)
            .expect("selected index entry"),
        rootfs,
        blobs: loader.blobs,
    })
}

fn load_manifest(loader: &mut Loader<'_>, descriptor: &Descriptor) -> Result<Manifest, ImageError> {
    let manifest = Manifest::from_json(&loader.load(descriptor)?)?;
    check_document_media(descriptor, manifest.media_type.as_deref())?;
    Ok(manifest)
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Config {
    architecture: String,
    os: String,
    variant: Option<String>,
    #[serde(rename = "os.version")]
    os_version: Option<String>,
    #[serde(rename = "os.features")]
    os_features: Option<Vec<String>>,
    rootfs: ConfigRootfs,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct ConfigRootfs {
    #[serde(rename = "type")]
    kind: String,
    diff_ids: Vec<Digest>,
}

impl Config {
    fn check(&self, platform: Option<&Platform>, layers: usize) -> Result<(), ImageError> {
        ensure!(
            !self.os.is_empty() && !self.architecture.is_empty(),
            InvalidSnafu {
                reason: "empty config platform"
            }
        );
        if let Some(platform) = platform {
            ensure!(
                self.os == platform.os
                    && self.architecture == platform.architecture
                    && (self.variant.is_none() || self.variant == platform.variant)
                    && (self.os_version.is_none() || self.os_version == platform.os_version)
                    && self
                        .os_features
                        .as_ref()
                        .is_none_or(|features| features == &platform.os_features),
                InvalidSnafu {
                    reason: "config platform disagrees with index descriptor"
                }
            );
        }
        ensure!(
            self.rootfs.kind == "layers",
            InvalidSnafu {
                reason: "config rootfs type must be layers"
            }
        );
        ensure!(
            self.rootfs.diff_ids.len() == layers,
            InvalidSnafu {
                reason: "layer and DiffID counts differ"
            }
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Subject {
    subject: Descriptor,
}

fn load_referrers(
    loader: &mut Loader<'_>,
    inputs: &Inputs,
    index: &Index,
) -> Result<(), ImageError> {
    fn subject_key(descriptor: &Descriptor) -> (&Digest, &str, u64) {
        (&descriptor.digest, &descriptor.media_type, descriptor.size)
    }

    let subjects: BTreeSet<_> = std::iter::once(&inputs.index)
        .chain(&index.manifests)
        .map(subject_key)
        .collect();
    for descriptor in &inputs.referrers {
        require_media(
            descriptor.media_type.as_str(),
            media_type::OCI_MANIFEST,
            "referrers must be OCI artifact manifests",
        )?;
        let bytes = loader.load(descriptor)?;
        let manifest = Manifest::from_json(&bytes)?;
        check_document_media(descriptor, manifest.media_type.as_deref())?;
        let Subject { subject } = serde_json::from_slice(&bytes).context(JsonSnafu {
            what: "referrer subject",
        })?;
        ensure!(
            subjects.contains(&subject_key(&subject)),
            InvalidSnafu {
                reason: "referrer subject does not name an imported index or image manifest"
            }
        );
        loader.load(&subject)?;
        ensure!(
            !matches!(
                manifest.config.media_type.as_str(),
                media_type::OCI_CONFIG | media_type::DOCKER_CONFIG
            ),
            UnsupportedSnafu {
                reason: "referrer config must not be an image config"
            }
        );
        for blob in std::iter::once(&manifest.config).chain(&manifest.layers) {
            ensure!(
                !blob.media_type.is_empty()
                    && !media_type::MANIFESTS.contains(&blob.media_type.as_str()),
                UnsupportedSnafu {
                    reason: "referrer payloads must be opaque blobs"
                }
            );
            loader.load(blob)?;
        }
    }
    Ok(())
}

fn require_media(actual: &str, expected: &str, reason: &'static str) -> Result<(), ImageError> {
    ensure!(actual == expected, UnsupportedSnafu { reason });
    Ok(())
}

fn check_document_media(descriptor: &Descriptor, declared: Option<&str>) -> Result<(), ImageError> {
    ensure!(
        declared.is_none_or(|media| media == descriptor.media_type),
        InvalidSnafu {
            reason: "document and descriptor media types differ"
        }
    );
    Ok(())
}

fn check_limit(value: u64, max: u64, what: &'static str) -> Result<(), ImageError> {
    ensure!(value <= max, LimitSnafu { what });
    Ok(())
}

fn check_size(descriptor: &Descriptor, actual: u64) -> Result<(), ImageError> {
    ensure!(
        actual == descriptor.size,
        SizeSnafu {
            digest: descriptor.digest.clone(),
            expected: descriptor.size,
            actual
        }
    );
    Ok(())
}

fn verify_blob(descriptor: &Descriptor, bytes: &[u8]) -> Result<(), ImageError> {
    check_size(descriptor, bytes.len() as u64)?;
    descriptor.digest.verify(bytes)?;
    Ok(())
}

fn check_inline(descriptor: &Descriptor, bytes: &[u8]) -> Result<(), ImageError> {
    if let Some(data) = descriptor.extra.get("data") {
        let agrees = data.as_str().is_some_and(|encoded| {
            encoded.len() == bytes.len().div_ceil(3).saturating_mul(4)
                && STANDARD
                    .decode(encoded.as_bytes())
                    .is_ok_and(|inline| inline == bytes)
        });
        ensure!(
            agrees,
            InvalidSnafu {
                reason: "embedded descriptor data disagrees with verified blob"
            }
        );
    }
    Ok(())
}

fn checked_link(value: Option<&Value>, format: Format) -> Result<Cid<Bdasl>, ImageError> {
    match value {
        Some(Value::Link(cid)) if cid.format() == format => Ok(*cid),
        _ => RecordSnafu.fail(),
    }
}

fn read_blob(cas: &dyn Cas, descriptor: &Descriptor, cid: Cid<Bdasl>) -> Result<Bytes, ImageError> {
    let bytes = cas.get(&cid.into())?.context(MissingBlockSnafu { cid })?;
    check_size(descriptor, bytes.len() as u64)?;
    cid.check(&bytes)?;
    descriptor.digest.verify(&bytes)?;
    Ok(bytes)
}

fn write_block(cas: &dyn Cas, bytes: Bytes, codec: Codec) -> Result<Cid<Bdasl>, ImageError> {
    let fact = Fact::<Blake3>::of(bytes).widen();
    let expected = *fact.claim();
    let actual = cas.put_fact(fact)?;
    ensure!(actual == expected, StoreKeySnafu);
    Ok(expected.cast::<Bdasl>()?.with_codec(codec))
}
