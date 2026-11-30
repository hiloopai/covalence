//! Exact OCI image storage with a separate, platform-specific filesystem projection.
//!
//! [`import`] accepts a flat [OCI image index] of runnable image manifests. It
//! checks the entire graph, but projects only the requested Linux platform.
//! [`import_platform`] fetches and checks only the selected platform's path,
//! from an OCI index, a Docker manifest list or a single image manifest.
//! Export emits the original blobs, not reserialized JSON or reconstructed layers.
//! Explicit referrers are imported separately.
//!
//! [OCI image index]: https://github.com/opencontainers/image-spec/blob/v1.1.1/image-index.md

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::Read,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Claim, Codec, Fact, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, ResultExt, Snafu, ensure};
use covalence_lib_serde::{Deserialize, Serialize};
use covalence_oci_spec::{
    Descriptor, Digest, Index, Manifest, Platform, PlatformSelector, media_type,
};

use crate::{Projection, Rootfs, layer::decode_layer};

const RECORD_TYPE: &str = "covalence.oci.image.v1";
const GRAPH_RECORD_TYPE: &str = "covalence.oci.image.graph.v1";
const PLATFORM_RECORD_TYPE: &str = "covalence.oci.image.platform.v1";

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

/// An admitted OCI image and the projected root filesystem of one platform.
pub struct Image {
    cas: Arc<dyn Cas>,
    record: Cid<Bdasl>,
    root: Descriptor,
    platform: Platform,
    referrers: Vec<Descriptor>,
    selected: Descriptor,
    rootfs: Rootfs,
    blobs: BTreeMap<Digest, Blob>,
    referenced: Vec<Descriptor>,
    whole: bool,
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
    let admitted = admit(&cas, &inputs, InputSource::Fetch(&mut fetch), limits)?;
    let record = map([
        ("$type", Value::String(RECORD_TYPE.into())),
        ("inputs", Value::Bytes(metadata)),
        ("rootfs", Value::Link(admitted.rootfs.root())),
        ("blobs", Value::Map(admitted.links())),
    ]);
    let bytes: Bytes = record.encode()?.into();
    check_limit(bytes.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let record = write_block(cas.as_ref(), bytes, Codec::Drisl)?;
    Ok(admitted.into_image(cas, record, inputs.index, inputs.referrers))
}

/// Import one platform of an image: fetch and check only the blobs it needs.
///
/// `root` is an OCI image index, a Docker manifest list, or a single OCI or
/// Docker schema 2 image manifest.
///
/// - From an index or list, [`Index::select`] picks the entry: attestation
///   manifests and other platforms' entries, such as Windows entries, are
///   skipped and never fetched. The selected manifest must be within
///   [`Limits::max_blob_bytes`]; [`ImageError::PlatformNotFound`] and
///   [`ImageError::AmbiguousPlatform`] report selection failures.
/// - A single manifest's config must name the platform: its `os`,
///   `architecture` and `variant` must equal the selector's, so a config
///   without a variant matches only a selector without one. From an index,
///   a config may leave out the variant the entry names.
/// - `platform` must be a Linux platform. The config must agree with it and
///   with the index entry's platform.
/// - Configs may be OCI or Docker. Layers may be OCI (plain, gzip or
///   Zstandard) or Docker gzip; Docker foreign layers are refused.
///
/// Each fetched blob is checked against its digest and size, each layer
/// against its DiffID, and [`Limits`] bound only the fetched path. Export
/// emits the root and the selected path. [`Image::open`] rechecks them.
pub fn import_platform(
    cas: Arc<dyn Cas>,
    root: &Descriptor,
    platform: &PlatformSelector,
    mut fetch: impl FnMut(&Descriptor) -> Result<Bytes, ImageError>,
    limits: Limits,
) -> Result<Image, ImageError> {
    let inputs = PlatformInputs {
        root: root.clone(),
        os: platform.os.clone(),
        architecture: platform.architecture.clone(),
        variant: platform.variant.clone(),
    };
    let metadata = encode_inputs(&inputs)?;
    check_limit(metadata.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let admitted = admit_platform(&cas, &inputs, InputSource::Fetch(&mut fetch), limits)?;
    let record = map([
        ("$type", Value::String(PLATFORM_RECORD_TYPE.into())),
        ("inputs", Value::Bytes(metadata)),
        ("rootfs", Value::Link(admitted.rootfs.root())),
        ("blobs", Value::Map(admitted.links())),
    ]);
    let bytes: Bytes = record.encode()?.into();
    check_limit(bytes.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let record = write_block(cas.as_ref(), bytes, Codec::Drisl)?;
    Ok(admitted.into_image(cas, record, inputs.root, Vec::new()))
}

/// Which descriptors to fetch when importing an image graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "snake_case")]
pub enum Closure {
    /// Fetch the path to the selected Linux image, its config and its layers.
    Selected,
    /// Fetch the full graph, including opaque artifacts and other platforms.
    AllPlatforms,
}

/// A source of exact bytes for an OCI descriptor.
pub trait Source {
    /// Open a descriptor's bytes for reading.
    fn open(&mut self, descriptor: &Descriptor) -> Result<Box<dyn Read + '_>, ImageError>;
}

/// Import an image from a stream source and project its selected Linux image.
///
/// Supports Docker schema 2 and OCI roots and up to eight index levels.
/// Only Linux images are checked against their DiffIDs. Artifact and
/// other-platform payloads are kept as opaque bytes. Under a selected
/// import, an unqualified nested index may be inspected to find a match.
/// Every opened descriptor is checked for size and digest before storage.
/// Missing content outside the selected image leaves a referenced descriptor
/// and marks the graph incomplete.
pub fn import_from(
    cas: Arc<dyn Cas>,
    root: &Descriptor,
    platform: &PlatformSelector,
    closure: Closure,
    source: &mut dyn Source,
    limits: Limits,
) -> Result<Image, ImageError> {
    let inputs = GraphInputs {
        root: root.clone(),
        os: platform.os.clone(),
        architecture: platform.architecture.clone(),
        variant: platform.variant.clone(),
        closure,
    };
    let metadata = encode_inputs(&inputs)?;
    check_limit(metadata.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let admitted = admit_graph(&cas, &inputs, InputSource::Stream(source), limits)?;
    let bytes: Bytes = map([
        ("$type", Value::String(GRAPH_RECORD_TYPE.into())),
        ("inputs", Value::Bytes(metadata)),
        ("rootfs", Value::Link(admitted.rootfs.root())),
        ("blobs", Value::Map(admitted.links())),
    ])
    .encode()?
    .into();
    check_limit(bytes.len() as u64, limits.max_blob_bytes, "record bytes")?;
    let record = write_block(cas.as_ref(), bytes, Codec::Drisl)?;
    Ok(admitted.into_image(cas, record, inputs.root, Vec::new()))
}

/// A verified referrer closure keyed by its exact artifact root.
pub struct Artifact {
    cas: Arc<dyn Cas>,
    root: Descriptor,
    blobs: BTreeMap<Digest, Blob>,
    referenced: Vec<Descriptor>,
}

impl Artifact {
    /// The artifact manifest or index.
    pub fn root(&self) -> &Descriptor {
        &self.root
    }

    /// Iterate over verified content, once per digest.
    pub fn verified_descriptors(&self) -> impl Iterator<Item = &Descriptor> {
        self.blobs.values().map(|blob| &blob.descriptor)
    }

    /// Iterate over referenced descriptors whose bytes were unavailable.
    pub fn referenced_descriptors(&self) -> impl Iterator<Item = &Descriptor> {
        self.referenced.iter()
    }

    /// Whether all required artifact descendants were verified.
    pub fn has_complete_closure(&self) -> bool {
        self.referenced.is_empty()
    }

    /// Read and verify an original artifact blob.
    pub fn blob(&self, digest: &Digest) -> Result<Bytes, ImageError> {
        self.blobs
            .get(digest)
            .context(NotFoundSnafu {
                digest: digest.clone(),
            })?
            .read(self.cas.as_ref())
    }

    pub(crate) fn store(&self) -> &Arc<dyn Cas> {
        &self.cas
    }

    pub(crate) fn native_cid(&self, digest: &Digest) -> Option<Cid<Bdasl>> {
        self.blobs.get(digest).map(|blob| blob.cid)
    }
}

/// Verify a standalone referrer and retain its full artifact closure.
///
/// The artifact root must bind the supplied subject digest. The subject's
/// bytes are outside the closure. Missing descendants remain referenced
/// edges. The closure has no platform selection or filesystem projection.
pub fn import_artifact(
    cas: Arc<dyn Cas>,
    root: &Descriptor,
    subject: &Digest,
    source: &mut dyn Source,
    limits: Limits,
) -> Result<Artifact, ImageError> {
    let mut loader = Loader::new(cas.as_ref(), InputSource::Stream(source), limits);
    let bytes = loader.load(root)?;
    let Subject { subject: actual } = serde_json::from_slice(&bytes).context(JsonSnafu {
        what: "referrer subject",
    })?;
    ensure!(
        actual.digest == *subject,
        InvalidSnafu {
            reason: "referrer subject digest differs"
        }
    );
    let mut graph = Graph {
        selector: None,
        closure: Closure::AllPlatforms,
        loader: &mut loader,
        max_layer: limits.max_uncompressed_layer_bytes,
        selected: None,
        checked_layers: BTreeSet::new(),
        projection: Projection::new(cas.clone()),
        referenced: Vec::new(),
    };
    graph.visit_document(root, false, 0, bytes)?;
    let referenced = graph.referenced;
    let blobs = loader.blobs;
    Ok(Artifact {
        cas,
        root: root.clone(),
        blobs,
        referenced,
    })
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
        ensure!(fields.len() == 4, RecordSnafu);
        let root = checked_link(fields.get("rootfs"), Format::DRISL_BLAKE3)?;
        ensure!(
            links.len() <= limits.max_descriptors,
            LimitSnafu {
                what: "descriptor count"
            }
        );
        let json = JsonSnafu {
            what: "record inputs",
        };
        let (admitted, index, referrers) = match kind.as_str() {
            RECORD_TYPE => {
                let inputs: Inputs = serde_json::from_slice(metadata).context(json)?;
                let admitted = admit(&cas, &inputs, InputSource::Record(links), limits)?;
                (admitted, inputs.index, inputs.referrers)
            }
            GRAPH_RECORD_TYPE => {
                let inputs: GraphInputs = serde_json::from_slice(metadata).context(json)?;
                let admitted = admit_graph(&cas, &inputs, InputSource::Record(links), limits)?;
                (admitted, inputs.root, Vec::new())
            }
            PLATFORM_RECORD_TYPE => {
                let inputs: PlatformInputs = serde_json::from_slice(metadata).context(json)?;
                let admitted = admit_platform(&cas, &inputs, InputSource::Record(links), limits)?;
                (admitted, inputs.root, Vec::new())
            }
            _ => return RecordSnafu.fail(),
        };
        ensure!(
            admitted.blobs.len() == links.len() && admitted.rootfs.root() == root,
            RecordSnafu
        );
        Ok(admitted.into_image(cas, record, index, referrers))
    }

    /// The native CID of the versioned image record.
    pub fn record(&self) -> Cid<Bdasl> {
        self.record
    }

    /// The descriptor of the imported root: the full original index, or for
    /// [`import_platform`], the index, manifest list or manifest given.
    pub fn index(&self) -> &Descriptor {
        &self.root
    }

    /// The selected image manifest's descriptor: the index entry, or the root
    /// when it is a manifest.
    pub fn manifest(&self) -> &Descriptor {
        &self.selected
    }

    /// Read and check the selected image's original manifest.
    pub fn selected_manifest(&self) -> Result<Manifest, ImageError> {
        let manifest = &self.blobs[&self.selected.digest];
        Ok(Manifest::from_json(&manifest.read(&*self.cas)?)?)
    }

    /// Read and check the selected image's original config and its descriptor.
    pub fn selected_config(&self) -> Result<(Descriptor, Bytes), ImageError> {
        let descriptor = self.selected_manifest()?.config;
        let bytes = self.blobs[&descriptor.digest].read(&*self.cas)?;
        Ok((descriptor, bytes))
    }

    /// Return the selected image's original DiffIDs, in layer order.
    pub fn diff_ids(&self) -> Result<Vec<Digest>, ImageError> {
        let (_, bytes) = self.selected_config()?;
        let config: Config = serde_json::from_slice(&bytes).context(JsonSnafu {
            what: "image config",
        })?;
        Ok(config.rootfs.diff_ids)
    }

    /// The platform: the one requested for [`import`]; for
    /// [`import_platform`], the selected entry's platform, or the config's
    /// for a single manifest.
    pub fn platform(&self) -> &Platform {
        &self.platform
    }

    /// The supplied referrer descriptors, in input order.
    pub fn referrers(&self) -> &[Descriptor] {
        &self.referrers
    }

    /// The filesystem derived from the selected image's ordered layers.
    pub fn rootfs(&self) -> &Rootfs {
        &self.rootfs
    }

    /// The native raw CID for an admitted OCI digest, if present.
    pub fn native_cid(&self, digest: &Digest) -> Option<Cid<Bdasl>> {
        self.blobs.get(digest).map(|blob| blob.cid)
    }

    pub(crate) fn store(&self) -> &Arc<dyn Cas> {
        &self.cas
    }

    /// Iterate over the verified descriptors, once per OCI digest.
    pub fn verified_descriptors(&self) -> impl Iterator<Item = &Descriptor> {
        self.blobs.values().map(|blob| &blob.descriptor)
    }

    /// Iterate over index entries skipped by selection and unavailable layers.
    pub fn referenced_descriptors(&self) -> impl Iterator<Item = &Descriptor> {
        self.referenced.iter()
    }

    /// Whether the original root and all its required descendants were verified.
    pub fn has_complete_closure(&self) -> bool {
        self.whole
    }

    /// Read and verify one original blob by digest.
    pub fn blob(&self, digest: &Digest) -> Result<Bytes, ImageError> {
        self.blobs
            .get(digest)
            .context(NotFoundSnafu {
                digest: digest.clone(),
            })?
            .read(self.cas.as_ref())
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
        let index = &self.root.digest;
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
            .field("index", &self.root.digest)
            .field("manifest", &self.selected.digest)
            .field("rootfs", &self.rootfs.root())
            .finish_non_exhaustive()
    }
}

/// An error admitting, reopening or exporting an exact OCI image, or reading
/// or writing a [`Rosetta`](crate::Rosetta) store.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu), visibility(pub(crate)))]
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
    /// A digest that must be stored is not.
    #[snafu(display("OCI blob {digest} is not stored"))]
    NotFound {
        /// The digest.
        digest: Digest,
    },
    /// The digest map failed an operation.
    #[snafu(context(false), display("OCI digest map: {source}"))]
    Map {
        /// The map error.
        source: covalence_cas_prolly::Error,
    },
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Inputs {
    index: Descriptor,
    platform: Platform,
    referrers: Vec<Descriptor>,
}

/// What [`import_platform`] was asked for: the root and the selector's
/// fields, kept apart so that no field's `/` can move into another.
#[derive(Deserialize, PartialEq, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct PlatformInputs {
    root: Descriptor,
    os: String,
    architecture: String,
    variant: Option<String>,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct GraphInputs {
    root: Descriptor,
    os: String,
    architecture: String,
    variant: Option<String>,
    closure: Closure,
}

fn encode_inputs<T>(inputs: &T) -> Result<Bytes, ImageError>
where
    T: Serialize + for<'de> Deserialize<'de> + PartialEq,
{
    let bytes = serde_json::to_vec(inputs).context(JsonSnafu {
        what: "record inputs",
    })?;
    let decoded: T = serde_json::from_slice(&bytes).context(JsonSnafu {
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
    platform: Platform,
    rootfs: Rootfs,
    blobs: BTreeMap<Digest, Blob>,
    referenced: Vec<Descriptor>,
    whole: bool,
}

impl Admitted {
    fn links(&self) -> BTreeMap<String, Value> {
        self.blobs
            .iter()
            .map(|(digest, blob)| (digest.to_string(), Value::Link(blob.cid)))
            .collect()
    }

    fn into_image(
        self,
        cas: Arc<dyn Cas>,
        record: Cid<Bdasl>,
        root: Descriptor,
        referrers: Vec<Descriptor>,
    ) -> Image {
        Image {
            cas,
            record,
            root,
            platform: self.platform,
            referrers,
            selected: self.selected,
            rootfs: self.rootfs,
            blobs: self.blobs,
            referenced: self.referenced,
            whole: self.whole,
        }
    }
}

type Fetch<'a> = dyn FnMut(&Descriptor) -> Result<Bytes, ImageError> + 'a;

enum InputSource<'a> {
    Fetch(&'a mut Fetch<'a>),
    Stream(&'a mut dyn Source),
    Record(&'a BTreeMap<String, Value>),
}

struct Loader<'a> {
    cas: &'a dyn Cas,
    source: InputSource<'a>,
    max_blob_bytes: u64,
    remaining_bytes: u64,
    remaining_descriptors: usize,
    blobs: BTreeMap<Digest, Blob>,
}

impl<'a> Loader<'a> {
    fn new(cas: &'a dyn Cas, source: InputSource<'a>, limits: Limits) -> Self {
        Self {
            cas,
            source,
            max_blob_bytes: limits.max_blob_bytes,
            remaining_bytes: limits.max_total_bytes,
            remaining_descriptors: limits.max_descriptors,
            blobs: BTreeMap::new(),
        }
    }

    fn load(&mut self, descriptor: &Descriptor) -> Result<Bytes, ImageError> {
        self.load_optional(descriptor, false)?
            .context(NotFoundSnafu {
                digest: descriptor.digest.clone(),
            })
    }

    fn count_descriptor(&mut self) -> Result<(), ImageError> {
        self.remaining_descriptors =
            self.remaining_descriptors
                .checked_sub(1)
                .context(LimitSnafu {
                    what: "descriptor count",
                })?;
        Ok(())
    }

    fn load_optional(
        &mut self,
        descriptor: &Descriptor,
        may_be_missing: bool,
    ) -> Result<Option<Bytes>, ImageError> {
        self.count_descriptor()?;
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
            return Ok(Some(bytes));
        }
        let remaining = self
            .remaining_bytes
            .checked_sub(descriptor.size)
            .context(LimitSnafu {
                what: "total blob bytes",
            })?;
        let (cid, bytes) = match &mut self.source {
            InputSource::Fetch(fetch) => {
                let bytes = fetch(descriptor)?;
                verify_blob(descriptor, &bytes)?;
                check_inline(descriptor, &bytes)?;
                let cid = write_block(self.cas, bytes.clone(), Codec::Raw)?;
                (cid, bytes)
            }
            InputSource::Stream(source) => {
                let mut bytes = Vec::new();
                let reader = match source.open(descriptor) {
                    Err(ImageError::NotFound { .. }) if may_be_missing => return Ok(None),
                    other => other?,
                };
                reader
                    .take(descriptor.size.saturating_add(1))
                    .read_to_end(&mut bytes)
                    .map_err(|source| ImageError::Transfer {
                        source: Box::new(source),
                    })?;
                let bytes: Bytes = bytes.into();
                verify_blob(descriptor, &bytes)?;
                check_inline(descriptor, &bytes)?;
                let cid = write_block(self.cas, bytes.clone(), Codec::Raw)?;
                (cid, bytes)
            }
            InputSource::Record(links) => {
                let link = links.get(descriptor.digest.as_str());
                if link.is_none() && may_be_missing {
                    return Ok(None);
                }
                let cid = checked_link(link, Format::BLAKE3)?;
                let bytes = read_blob(self.cas, descriptor, cid)?;
                check_inline(descriptor, &bytes)?;
                (cid, bytes)
            }
        };
        self.remaining_bytes = remaining;
        self.blobs.insert(
            descriptor.digest.clone(),
            Blob {
                descriptor: descriptor.clone(),
                cid,
            },
        );
        Ok(Some(bytes))
    }
}

fn admit<'a>(
    cas: &'a Arc<dyn Cas>,
    inputs: &Inputs,
    source: InputSource<'a>,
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
        platform: inputs.platform.clone(),
        rootfs,
        blobs: loader.blobs,
        referenced: Vec::new(),
        whole: true,
    })
}

fn admit_platform<'a>(
    cas: &'a Arc<dyn Cas>,
    inputs: &PlatformInputs,
    source: InputSource<'a>,
    limits: Limits,
) -> Result<Admitted, ImageError> {
    let selector = PlatformSelector {
        os: inputs.os.clone(),
        architecture: inputs.architecture.clone(),
        variant: inputs.variant.clone(),
    };
    ensure!(
        selector.os == "linux",
        UnsupportedSnafu {
            reason: "rootfs projection requires a Linux platform"
        }
    );
    let mut loader = Loader {
        cas: cas.as_ref(),
        source,
        max_blob_bytes: limits.max_blob_bytes,
        remaining_bytes: limits.max_total_bytes,
        remaining_descriptors: limits.max_descriptors,
        blobs: BTreeMap::new(),
    };
    let root = &inputs.root;
    let from_index = media_type::is_index(&root.media_type);
    let selected = if from_index {
        let index = Index::from_json(&loader.load(root)?)?;
        check_document_media(root, index.media_type.as_deref())?;
        let (_, entry) =
            index
                .select(&selector, limits.max_blob_bytes)
                .map_err(|error| match error {
                    covalence_oci_spec::Error::PlatformNotFound { .. } => {
                        ImageError::PlatformNotFound
                    }
                    covalence_oci_spec::Error::AmbiguousPlatform { .. } => {
                        ImageError::AmbiguousPlatform
                    }
                    covalence_oci_spec::Error::MediaType { .. } => ImageError::Unsupported {
                        reason: "selected entry must be an image manifest",
                    },
                    covalence_oci_spec::Error::TooLarge { .. } => {
                        ImageError::Limit { what: "blob bytes" }
                    }
                    other => other.into(),
                })?;
        entry.clone()
    } else {
        ensure!(
            media_type::is_image_manifest(&root.media_type),
            UnsupportedSnafu {
                reason: "root must be an image index, manifest list or image manifest"
            }
        );
        root.clone()
    };
    let manifest = load_manifest(&mut loader, &selected)?;
    ensure!(
        !manifest.extra.contains_key("subject") && !manifest.extra.contains_key("artifactType"),
        UnsupportedSnafu {
            reason: "artifact manifests have no root filesystem"
        }
    );
    ensure!(
        media_type::is_image_config(&manifest.config.media_type),
        UnsupportedSnafu {
            reason: "image config media type"
        }
    );
    let config: Config =
        serde_json::from_slice(&loader.load(&manifest.config)?).context(JsonSnafu {
            what: "image config",
        })?;
    // An index entry names the platform, and a config may leave out what
    // the entry says. A single manifest's config is all that names it, so
    // its variant must be the requested one, absent included.
    let entry_platform = if from_index {
        selected.platform.as_ref()
    } else {
        None
    };
    config.check(entry_platform, manifest.layers.len())?;
    ensure!(
        config.os == selector.os
            && config.architecture == selector.architecture
            && (config.variant == selector.variant || from_index && config.variant.is_none()),
        InvalidSnafu {
            reason: "config platform disagrees with the requested platform"
        }
    );
    let mut projection = Projection::new(cas.clone());
    for (layer, diff_id) in manifest.layers.iter().zip(&config.rootfs.diff_ids) {
        ensure!(
            media_type::is_layer(&layer.media_type),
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
        projection.apply(&layer.media_type, &bytes, diff_id, max)?;
    }
    let rootfs = projection.finish()?;
    let platform = match entry_platform {
        Some(platform) => platform.clone(),
        None => Platform {
            architecture: config.architecture.clone(),
            os: config.os.clone(),
            os_version: config.os_version.clone(),
            os_features: config.os_features.clone().unwrap_or_default(),
            variant: config.variant.clone(),
            extra: BTreeMap::new(),
        },
    };
    Ok(Admitted {
        selected,
        platform,
        rootfs,
        blobs: loader.blobs,
        referenced: Vec::new(),
        whole: !from_index,
    })
}

const MAX_INDEX_LEVELS: usize = 8;

fn admit_graph<'a>(
    cas: &'a Arc<dyn Cas>,
    inputs: &GraphInputs,
    source: InputSource<'a>,
    limits: Limits,
) -> Result<Admitted, ImageError> {
    ensure!(
        inputs.os == "linux",
        UnsupportedSnafu {
            reason: "rootfs projection requires a Linux platform",
        }
    );
    let mut loader = Loader::new(cas.as_ref(), source, limits);
    let root = &inputs.root;
    let mut graph = Graph {
        selector: Some(PlatformSelector {
            os: inputs.os.clone(),
            architecture: inputs.architecture.clone(),
            variant: inputs.variant.clone(),
        }),
        closure: inputs.closure,
        loader: &mut loader,
        max_layer: limits.max_uncompressed_layer_bytes,
        selected: None,
        checked_layers: BTreeSet::new(),
        projection: Projection::new(cas.clone()),
        referenced: Vec::new(),
    };
    graph.visit(root, true, 0)?;
    let (selected, platform) = graph.selected.context(PlatformNotFoundSnafu)?;
    let rootfs = graph.projection.finish()?;
    let referenced = graph.referenced;
    let whole = referenced.is_empty()
        && (inputs.closure == Closure::AllPlatforms
            || !media_type::is_index(base_media(&root.media_type)));
    Ok(Admitted {
        selected,
        platform,
        rootfs,
        blobs: loader.blobs,
        referenced,
        whole,
    })
}

struct Graph<'a, 'source> {
    selector: Option<PlatformSelector>,
    closure: Closure,
    loader: &'a mut Loader<'source>,
    max_layer: u64,
    selected: Option<(Descriptor, Platform)>,
    checked_layers: BTreeSet<(Digest, String, Digest)>,
    projection: Projection,
    referenced: Vec<Descriptor>,
}

impl Graph<'_, '_> {
    fn matches(&self, os: &str, arch: &str, variant: Option<&str>) -> bool {
        self.selector.as_ref().is_some_and(|selector| {
            selector.os == os
                && selector.architecture == arch
                && normal_variant(arch, selector.variant.as_deref())
                    == normal_variant(arch, variant)
        })
    }

    fn visit(
        &mut self,
        descriptor: &Descriptor,
        candidate: bool,
        depth: usize,
    ) -> Result<(), ImageError> {
        ensure!(
            depth < MAX_INDEX_LEVELS || !media_type::is_index(base_media(&descriptor.media_type)),
            LimitSnafu {
                what: "index depth"
            }
        );
        let unqualified_index = media_type::is_index(base_media(&descriptor.media_type))
            && descriptor.platform.is_none();
        let required =
            depth == 0 || candidate && (self.closure == Closure::Selected || !unqualified_index);
        let Some(bytes) = self.available(descriptor, required)? else {
            return Ok(());
        };
        self.visit_document(descriptor, candidate, depth, bytes)
    }

    fn visit_document(
        &mut self,
        descriptor: &Descriptor,
        candidate: bool,
        depth: usize,
        bytes: Bytes,
    ) -> Result<(), ImageError> {
        if media_type::is_index(base_media(&descriptor.media_type)) {
            let index = Index::from_json(&bytes)?;
            check_document_media(descriptor, index.media_type.as_deref())?;
            let runnable = candidate && !is_artifact(&index.extra);
            for child in &index.manifests {
                let index = media_type::is_index(base_media(&child.media_type));
                let selected = runnable
                    && !child.is_attestation()
                    && match child.platform.as_ref() {
                        Some(platform) => self.matches(
                            &platform.os,
                            &platform.architecture,
                            platform.variant.as_deref(),
                        ),
                        None => index,
                    };
                if selected || self.closure == Closure::AllPlatforms {
                    self.visit(child, selected, depth + 1)?;
                } else {
                    self.loader.count_descriptor()?;
                    self.referenced.push(child.clone());
                }
            }
        } else if media_type::is_image_manifest(base_media(&descriptor.media_type)) {
            self.manifest(descriptor, candidate, depth == 0, bytes)?;
        } else if self.closure != Closure::AllPlatforms || depth == 0 {
            return UnsupportedSnafu {
                reason: "root must be an image manifest or index",
            }
            .fail();
        }
        Ok(())
    }

    fn available(
        &mut self,
        descriptor: &Descriptor,
        required: bool,
    ) -> Result<Option<Bytes>, ImageError> {
        let bytes = self.loader.load_optional(descriptor, !required)?;
        if bytes.is_none() {
            self.referenced.push(descriptor.clone());
        }
        Ok(bytes)
    }

    fn manifest(
        &mut self,
        descriptor: &Descriptor,
        candidate: bool,
        root: bool,
        bytes: Bytes,
    ) -> Result<(), ImageError> {
        let manifest = Manifest::from_json(&bytes)?;
        check_document_media(descriptor, manifest.media_type.as_deref())?;
        let descriptor_platform = descriptor.platform.as_ref();
        let opaque = self.selector.is_none()
            || !media_type::is_image_config(&manifest.config.media_type)
            || is_artifact(&manifest.extra)
            || descriptor.is_attestation()
            || descriptor_platform.is_some_and(|platform| platform.os != "linux");
        if opaque {
            if self.closure == Closure::AllPlatforms {
                self.available(&manifest.config, false)?;
                for layer in &manifest.layers {
                    self.available(layer, false)?;
                }
            }
            return Ok(());
        }
        if candidate
            && let Some((first, _)) = &self.selected
            && first.digest == descriptor.digest
            && first.size == descriptor.size
            && first.media_type == descriptor.media_type
        {
            return Ok(());
        }
        let Some(config_bytes) =
            self.available(&manifest.config, candidate && self.selector.is_some())?
        else {
            for layer in &manifest.layers {
                self.available(layer, false)?;
            }
            return Ok(());
        };
        let config: Config = serde_json::from_slice(&config_bytes).context(JsonSnafu {
            what: "image config",
        })?;
        if config.os != "linux" {
            for layer in &manifest.layers {
                self.available(layer, false)?;
            }
            return Ok(());
        }
        let normalized = descriptor_platform.cloned().map(|mut platform| {
            if normal_variant(&platform.architecture, platform.variant.as_deref())
                == normal_variant(&config.architecture, config.variant.as_deref())
            {
                platform.variant.clone_from(&config.variant);
            }
            platform
        });
        config.check(normalized.as_ref(), manifest.layers.len())?;
        let selected = candidate
            && (!root || self.matches(&config.os, &config.architecture, config.variant.as_deref()));
        if selected {
            ensure!(self.selected.is_none(), AmbiguousPlatformSnafu);
            let platform = descriptor_platform.cloned().unwrap_or_else(|| Platform {
                architecture: config.architecture.clone(),
                os: config.os.clone(),
                os_version: config.os_version.clone(),
                os_features: config.os_features.clone().unwrap_or_default(),
                variant: config.variant.clone(),
                extra: BTreeMap::new(),
            });
            self.selected = Some((descriptor.clone(), platform));
        }
        for (layer, diff_id) in manifest.layers.iter().zip(&config.rootfs.diff_ids) {
            let Some(bytes) = self.available(layer, selected)? else {
                continue;
            };
            if selected {
                self.projection
                    .apply(&layer.media_type, &bytes, diff_id, self.max_layer)?;
            } else if self.checked_layers.insert((
                layer.digest.clone(),
                layer.media_type.clone(),
                diff_id.clone(),
            )) {
                decode_layer(&layer.media_type, &bytes, diff_id, self.max_layer)?;
            }
        }
        Ok(())
    }
}

fn base_media(media: &str) -> &str {
    media.split(';').next().unwrap_or_default().trim()
}

fn is_artifact(extra: &covalence_oci_spec::Extra) -> bool {
    extra.contains_key("subject") || extra.contains_key("artifactType")
}

fn normal_variant<'a>(arch: &str, variant: Option<&'a str>) -> Option<&'a str> {
    match (arch, variant) {
        ("arm64", Some("v8")) | ("amd64", Some("v1")) => None,
        _ => variant,
    }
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

pub(crate) fn check_document_media(
    descriptor: &Descriptor,
    declared: Option<&str>,
) -> Result<(), ImageError> {
    ensure!(
        declared.is_none_or(|media| media == base_media(&descriptor.media_type)),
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

pub(crate) fn verify_blob(descriptor: &Descriptor, bytes: &[u8]) -> Result<(), ImageError> {
    check_size(descriptor, bytes.len() as u64)?;
    descriptor.digest.verify(bytes)?;
    Ok(())
}

pub(crate) fn check_inline(descriptor: &Descriptor, bytes: &[u8]) -> Result<(), ImageError> {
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

pub(crate) fn write_block(
    cas: &dyn Cas,
    bytes: Bytes,
    codec: Codec,
) -> Result<Cid<Bdasl>, ImageError> {
    let fact = Fact::<Blake3>::of(bytes).widen();
    let expected = *fact.claim();
    let actual = cas.put_fact(fact)?;
    ensure!(actual == expected, StoreKeySnafu);
    Ok(expected.cast::<Bdasl>()?.with_codec(codec))
}
