use std::{fmt, str::FromStr};

use covalence_lib_error::snafu::{OptionExt, ensure};

use crate::{
    AmbiguousPlatformSnafu, Descriptor, Error, Index, MediaTypeSnafu, Platform,
    PlatformNotFoundSnafu, PlatformSnafu, TooLargeSnafu, UnsupportedSnafu, media_type,
};

/// The annotation BuildKit sets on an attestation manifest in an index.
pub const REFERENCE_TYPE: &str = "vnd.docker.reference.type";

/// The [`REFERENCE_TYPE`] value of an attestation manifest.
pub const ATTESTATION_MANIFEST: &str = "attestation-manifest";

/// An `os/architecture[/variant]` platform to select from an index, such as
/// `linux/amd64` or `linux/arm64/v8`.
///
/// It matches a [`Platform`] whose `os`, `architecture` and `variant` are
/// equal to it. A missing variant matches only a missing variant, so
/// `linux/arm64` does not match `linux/arm64/v8`. `os.version` and
/// `os.features` are not compared.
///
/// ```
/// use covalence_oci_spec::PlatformSelector;
///
/// let selector: PlatformSelector = "linux/arm64/v8".parse()?;
/// assert_eq!(selector.variant.as_deref(), Some("v8"));
/// assert_eq!(selector.to_string(), "linux/arm64/v8");
/// assert!("linux".parse::<PlatformSelector>().is_err());
/// # Ok::<(), covalence_oci_spec::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PlatformSelector {
    /// The operating system, as Go's `GOOS`, such as `linux`.
    pub os: String,
    /// The CPU architecture, as Go's `GOARCH`, such as `amd64`.
    pub architecture: String,
    /// The CPU variant, such as `v8`, if any.
    pub variant: Option<String>,
}

impl PlatformSelector {
    /// Whether `platform` has this operating system, architecture and variant.
    pub fn matches(&self, platform: &Platform) -> bool {
        platform.os == self.os
            && platform.architecture == self.architecture
            && platform.variant == self.variant
    }

    /// Whether this is `unknown/unknown`, the platform BuildKit gives
    /// attestation manifests.
    pub fn is_unknown(&self) -> bool {
        self.os == "unknown" && self.architecture == "unknown"
    }
}

/// Parse `os/architecture` or `os/architecture/variant`. Each part is
/// non-empty and has no `/`.
impl FromStr for PlatformSelector {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let parts: Vec<_> = text.split('/').collect();
        ensure!(
            matches!(parts.len(), 2 | 3) && parts.iter().all(|part| !part.is_empty()),
            PlatformSnafu { platform: text }
        );
        Ok(Self {
            os: parts[0].into(),
            architecture: parts[1].into(),
            variant: parts.get(2).map(|variant| (*variant).into()),
        })
    }
}

impl fmt::Display for PlatformSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        if let Some(variant) = &self.variant {
            write!(f, "/{variant}")?;
        }
        Ok(())
    }
}

impl From<&Platform> for PlatformSelector {
    fn from(platform: &Platform) -> Self {
        Self {
            os: platform.os.clone(),
            architecture: platform.architecture.clone(),
            variant: platform.variant.clone(),
        }
    }
}

impl Descriptor {
    /// Whether this index entry is an attestation manifest: its
    /// [`REFERENCE_TYPE`] annotation is [`ATTESTATION_MANIFEST`], or its
    /// platform is `unknown/unknown`.
    pub fn is_attestation(&self) -> bool {
        self.annotations.get(REFERENCE_TYPE).map(String::as_str) == Some(ATTESTATION_MANIFEST)
            || self.platform.as_ref().is_some_and(|platform| {
                platform.os == "unknown" && platform.architecture == "unknown"
            })
    }
}

impl Index {
    /// The entry to pull for `selector`, and its position.
    ///
    /// - Attestation manifests ([`Descriptor::is_attestation`]) and entries
    ///   without a platform are skipped.
    /// - The first entry whose platform `selector` matches is selected.
    ///   Other matching entries must have the same digest, size and media
    ///   type; they are aliases.
    /// - Only the selected entry is checked, so entries for other platforms,
    ///   such as Windows entries of a Docker manifest list, never cause an
    ///   error.
    ///
    /// Errors:
    ///
    /// - [`Error::PlatformNotFound`] if no entry matches.
    /// - [`Error::AmbiguousPlatform`] if matching entries differ.
    /// - [`Error::MediaType`] if the selected entry is not an image manifest,
    ///   OCI or Docker schema 2: nested indexes are not followed.
    /// - [`Error::Unsupported`] if its digest algorithm is not registered.
    /// - [`Error::TooLarge`] if its size is over `max_bytes`.
    ///
    /// ```
    /// use covalence_oci_spec::{Index, PlatformSelector};
    ///
    /// let index = Index::from_json(br#"{"schemaVersion": 2, "manifests": [
    ///   {"mediaType": "application/vnd.oci.image.manifest.v1+json",
    ///    "digest": "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    ///    "size": 5, "platform": {"os": "linux", "architecture": "amd64"}},
    ///   {"mediaType": "application/vnd.oci.image.manifest.v1+json",
    ///    "digest": "sha256:486ea46224d1bb4fb680f34f7c9ad96a8f24ec88be73ea8e5a6c65260e9cb8a7",
    ///    "size": 5, "platform": {"os": "unknown", "architecture": "unknown"},
    ///    "annotations": {"vnd.docker.reference.type": "attestation-manifest"}}
    /// ]}"#)?;
    /// let (position, entry) = index.select(&"linux/amd64".parse()?, 4096)?;
    /// assert_eq!((position, entry.size), (0, 5));
    /// assert!(index.select(&"linux/arm64".parse()?, 4096).is_err());
    /// # Ok::<(), covalence_oci_spec::Error>(())
    /// ```
    pub fn select(
        &self,
        selector: &PlatformSelector,
        max_bytes: u64,
    ) -> Result<(usize, &Descriptor), Error> {
        let mut candidates = self.manifests.iter().enumerate().filter(|(_, entry)| {
            !entry.is_attestation()
                && entry
                    .platform
                    .as_ref()
                    .is_some_and(|platform| selector.matches(platform))
        });
        let (position, selected) = candidates.next().context(PlatformNotFoundSnafu {
            platform: selector.to_string(),
        })?;
        ensure!(
            candidates.all(|(_, other)| other.digest == selected.digest
                && other.size == selected.size
                && other.media_type == selected.media_type),
            AmbiguousPlatformSnafu {
                platform: selector.to_string(),
            }
        );
        ensure!(
            media_type::is_image_manifest(&selected.media_type),
            MediaTypeSnafu {
                media_type: selected.media_type.as_str(),
            }
        );
        ensure!(
            selected.digest.registered().is_some(),
            UnsupportedSnafu {
                algorithm: selected.digest.algorithm(),
            }
        );
        ensure!(
            selected.size <= max_bytes,
            TooLargeSnafu {
                size: selected.size,
                limit: max_bytes,
            }
        );
        Ok((position, selected))
    }
}
