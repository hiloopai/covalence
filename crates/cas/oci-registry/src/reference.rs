use std::{fmt, str::FromStr};

use covalence_oci_spec::{ImageReference, Name, Reference};
use url::Url;

use crate::Error;

/// A Docker-normalized reference to a repository tag or digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryReference {
    host: String,
    name: Name,
    reference: Reference,
}

impl RegistryReference {
    /// The normalized registry host and optional port.
    pub fn registry(&self) -> &str {
        &self.host
    }

    /// The host that provides the Distribution API, with its port if specified.
    pub fn api_host(&self) -> &str {
        if self.host == "docker.io" {
            "registry-1.docker.io"
        } else {
            &self.host
        }
    }

    /// The normalized repository path.
    pub fn repository(&self) -> &Name {
        &self.name
    }

    /// The tag or pinned digest, with `latest` as the default tag.
    pub fn reference(&self) -> &Reference {
        &self.reference
    }
}

impl FromStr for RegistryReference {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let (host, repository) = match text.split_once('/') {
            Some((first, rest))
                if first.eq_ignore_ascii_case("localhost")
                    || first.contains(['.', ':'])
                    || first.bytes().any(|b| b.is_ascii_uppercase()) =>
            {
                (first, rest)
            }
            _ => ("docker.io", text),
        };
        let valid_host = |byte: u8| {
            byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'.' | b'-' | b'[' | b']')
        };
        if !host.bytes().all(valid_host) || Url::parse(&format!("https://{host}/")).is_err() {
            return Err(Error::Reference);
        }
        let host = host.to_ascii_lowercase();
        let host = if host == "index.docker.io" || host == "registry-1.docker.io" {
            "docker.io".into()
        } else {
            host
        };
        let image: ImageReference = if host == "docker.io" && !repository.contains('/') {
            format!("library/{repository}").parse()?
        } else {
            repository.parse()?
        };
        let reference = image
            .reference()
            .unwrap_or_else(|| Reference::Tag("latest".parse().expect("valid tag")));
        Ok(Self {
            host,
            name: image.name,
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
        write!(
            f,
            "{}/{}{separator}{}",
            self.host, self.name, self.reference
        )
    }
}
