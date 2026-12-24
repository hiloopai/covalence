use std::{fmt, str::FromStr};

use covalence_lib_error::snafu::ensure;
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Deserializer, Serializer, de},
};
use url::Url;

use crate::{Digest, Error, ImageReference, Name, Reference, ReferenceSnafu, Tag};

const DOCKER_HUB: &str = "docker.io";

/// A repository in a registry, such as `ghcr.io/acme/app`.
///
/// Parsing follows Docker: a first component without a `.` or `:` that is not
/// `localhost` belongs to a path on Docker Hub, and a Docker Hub path with one
/// component is under `library`.
///
/// ```
/// use covalence_oci_spec::Repository;
///
/// let ubuntu: Repository = "ubuntu".parse()?;
/// assert_eq!(ubuntu.to_string(), "docker.io/library/ubuntu");
/// let app: Repository = "localhost:5000/app".parse()?;
/// assert_eq!((app.registry(), app.name().as_str()), ("localhost:5000", "app"));
/// assert!("ghcr.io/acme/app:v1".parse::<Repository>().is_err());
/// # Ok::<(), covalence_oci_spec::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Repository {
    registry: String,
    name: Name,
}

impl Repository {
    /// The normalized registry host and optional port.
    pub fn registry(&self) -> &str {
        &self.registry
    }

    /// The host that provides the Distribution API, with its port if specified.
    pub fn api_host(&self) -> &str {
        if self.registry == DOCKER_HUB {
            "registry-1.docker.io"
        } else {
            &self.registry
        }
    }

    /// The normalized path in the registry.
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// Name the image in this repository that has a manifest digest.
    pub fn pin(&self, digest: Digest) -> PinnedImage {
        PinnedImage {
            repository: self.clone(),
            digest,
        }
    }
}

/// Split Docker's `[registry/]name[:tag][@digest]` and fill in its defaults.
fn parse(text: &str) -> Result<(Repository, Option<Tag>, Option<Digest>), Error> {
    let (host, path) = match text.split_once('/') {
        Some((first, rest))
            if first.eq_ignore_ascii_case("localhost")
                || first.contains(['.', ':'])
                || first.bytes().any(|b| b.is_ascii_uppercase()) =>
        {
            (first, rest)
        }
        _ => (DOCKER_HUB, text),
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'-' | b'[' | b']');
    ensure!(
        host.bytes().all(plain) && Url::parse(&format!("https://{host}/")).is_ok(),
        ReferenceSnafu { reference: text }
    );
    let mut registry = host.to_ascii_lowercase();
    if registry == "index.docker.io" || registry == "registry-1.docker.io" {
        registry = DOCKER_HUB.into();
    }
    let image: ImageReference = if registry == DOCKER_HUB && !path.contains('/') {
        format!("library/{path}").parse()?
    } else {
        path.parse()?
    };
    let repository = Repository {
        registry,
        name: image.name,
    };
    Ok((repository, image.tag, image.digest))
}

impl FromStr for Repository {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let (repository, tag, digest) = parse(text)?;
        ensure!(
            tag.is_none() && digest.is_none(),
            ReferenceSnafu { reference: text }
        );
        Ok(repository)
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.name)
    }
}

/// A Docker-normalized reference to a repository tag or digest.
///
/// A digest decides over a tag, and `latest` is the default tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryReference {
    repository: Repository,
    reference: Reference,
}

impl RegistryReference {
    /// The normalized registry host and optional port.
    pub fn registry(&self) -> &str {
        self.repository.registry()
    }

    /// The host that provides the Distribution API, with its port if specified.
    pub fn api_host(&self) -> &str {
        self.repository.api_host()
    }

    /// The normalized repository path.
    pub fn repository(&self) -> &Name {
        self.repository.name()
    }

    /// The tag or pinned digest, with `latest` as the default tag.
    pub fn reference(&self) -> &Reference {
        &self.reference
    }

    /// Name the image in the same repository that has a manifest digest, such
    /// as the digest that a tag resolved to.
    pub fn pin(&self, digest: Digest) -> PinnedImage {
        self.repository.pin(digest)
    }
}

impl FromStr for RegistryReference {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let (repository, tag, digest) = parse(text)?;
        let reference = match (digest, tag) {
            (Some(digest), _) => Reference::Digest(digest),
            (None, Some(tag)) => Reference::Tag(tag),
            (None, None) => Reference::Tag("latest".parse().expect("valid tag")),
        };
        Ok(Self {
            repository,
            reference,
        })
    }
}

impl fmt::Display for RegistryReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let separator = match self.reference {
            Reference::Tag(_) => ':',
            Reference::Digest(_) => '@',
        };
        write!(f, "{}{separator}{}", self.repository, self.reference)
    }
}

impl From<PinnedImage> for RegistryReference {
    fn from(image: PinnedImage) -> Self {
        Self {
            repository: image.repository,
            reference: Reference::Digest(image.digest),
        }
    }
}

/// An image that can never change: a repository and a manifest digest, written
/// `registry/name@digest`.
///
/// It has one spelling, so a tag beside the digest is an error. Use it wherever
/// a program expects an image reference.
///
/// ```
/// use covalence_oci_spec::{Digest, PinnedImage};
///
/// let digest = Digest::sha256(b"a manifest");
/// let image: PinnedImage = format!("ghcr.io/acme/app@{digest}").parse()?;
/// assert_eq!(image.digest(), &digest);
/// assert_eq!(String::from(image), format!("ghcr.io/acme/app@{digest}"));
/// assert!("ghcr.io/acme/app:v1".parse::<PinnedImage>().is_err());
/// # Ok::<(), covalence_oci_spec::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PinnedImage {
    repository: Repository,
    digest: Digest,
}

impl PinnedImage {
    /// The repository that holds the image.
    pub fn repository(&self) -> &Repository {
        &self.repository
    }

    /// The digest of the image's manifest or index.
    pub fn digest(&self) -> &Digest {
        &self.digest
    }
}

impl FromStr for PinnedImage {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        match parse(text)? {
            (repository, None, Some(digest)) => Ok(repository.pin(digest)),
            _ => ReferenceSnafu { reference: text }.fail(),
        }
    }
}

impl fmt::Display for PinnedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.repository, self.digest)
    }
}

impl From<PinnedImage> for String {
    fn from(image: PinnedImage) -> Self {
        image.to_string()
    }
}

impl Serialize for PinnedImage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PinnedImage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}
