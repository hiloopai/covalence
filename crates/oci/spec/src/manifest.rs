use std::collections::BTreeMap;

use covalence_lib_error::snafu::{ResultExt, ensure};
use covalence_lib_serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Digest, Error, JsonSnafu, SchemaVersionSnafu};

/// Fields a type does not name, kept so it serializes them back.
pub type Extra = BTreeMap<String, Value>;

/// A descriptor: the media type, digest and size of content it points to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "camelCase")]
pub struct Descriptor {
    /// The content's media type.
    pub media_type: String,
    /// The content's digest.
    pub digest: Digest,
    /// The content's size in bytes.
    pub size: u64,
    /// Where else the content may be downloaded from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<String>,
    /// Arbitrary metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    /// The platform a manifest is for, in an index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    /// Other fields, including v1.1's `data` and `artifactType`.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The platform an image runs on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub struct Platform {
    /// The CPU architecture, as Go's `GOARCH`, such as `amd64`.
    pub architecture: String,
    /// The operating system, as Go's `GOOS`, such as `linux`.
    pub os: String,
    /// The operating system's version.
    #[serde(
        rename = "os.version",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub os_version: Option<String>,
    /// Operating system features required.
    #[serde(rename = "os.features", default, skip_serializing_if = "Vec::is_empty")]
    pub os_features: Vec<String>,
    /// The CPU variant, such as `v8`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Other fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// An image manifest, OCI or Docker schema 2: a config and layers.
///
/// Image spec v1.1's `artifactType` and `subject` are not typed here; like
/// any other field this type does not name, they are kept in `extra`.
///
/// ```
/// use covalence_oci_spec::{Digest, Manifest};
///
/// let json = br#"{
///   "schemaVersion": 2,
///   "mediaType": "application/vnd.oci.image.manifest.v1+json",
///   "artifactType": "application/example",
///   "config": {
///     "mediaType": "application/vnd.oci.empty.v1+json",
///     "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
///     "size": 2
///   },
///   "layers": []
/// }"#;
/// let manifest = Manifest::from_json(json)?;
/// assert_eq!(manifest.config.digest, Digest::sha256(b"{}"));
/// assert_eq!(manifest.extra["artifactType"], "application/example");
/// // Its identity is the pushed bytes: serializing it back changes them.
/// assert_ne!(Digest::sha256(&manifest.to_json()), Digest::sha256(json));
/// # Ok::<(), covalence_oci_spec::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "camelCase")]
pub struct Manifest {
    /// 2; [`Manifest::from_json`] rejects others.
    pub schema_version: u32,
    /// The manifest's media type, if it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// The image's configuration.
    pub config: Descriptor,
    /// The image's layers, base first.
    pub layers: Vec<Descriptor>,
    /// Arbitrary metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    /// Other fields, including v1.1's `artifactType` and `subject`.
    #[serde(flatten)]
    pub extra: Extra,
}

/// An image index, OCI or a Docker manifest list: manifests, usually one per
/// platform.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "camelCase")]
pub struct Index {
    /// 2; [`Index::from_json`] rejects others.
    pub schema_version: u32,
    /// The index's media type, if it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// The manifests.
    pub manifests: Vec<Descriptor>,
    /// Arbitrary metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    /// Other fields, including v1.1's `artifactType` and `subject`.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Manifest {
    /// Parse a manifest from JSON, checking its schema version. The pushed
    /// bytes are the manifest; serializing this does not reproduce them.
    pub fn from_json(json: &[u8]) -> Result<Self, Error> {
        let manifest: Self = serde_json::from_slice(json).context(JsonSnafu)?;
        check_version(manifest.schema_version)?;
        Ok(manifest)
    }

    /// The manifest as JSON.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("serializable")
    }
}

impl Index {
    /// Parse an index from JSON, checking its schema version. As with
    /// [`Manifest::from_json`], the pushed bytes are the index.
    pub fn from_json(json: &[u8]) -> Result<Self, Error> {
        let index: Self = serde_json::from_slice(json).context(JsonSnafu)?;
        check_version(index.schema_version)?;
        Ok(index)
    }

    /// The index as JSON.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("serializable")
    }
}

fn check_version(version: u32) -> Result<(), Error> {
    ensure!(version == 2, SchemaVersionSnafu { version });
    Ok(())
}
