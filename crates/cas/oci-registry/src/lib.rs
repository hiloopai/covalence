#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod credentials;
mod layout;
mod policy;
mod reference;
mod transfer;
mod transport;

use std::{io, sync::Arc};

use covalence_cas_oci::ImageError;
use covalence_lib_error::snafu::Snafu;

pub use credentials::{Anonymous, Credential, Credentials, DockerCredentials};
pub use layout::{Layout, PushScope};
pub use policy::RegistryConfig;
pub use reference::RegistryReference;

/// A registry client with a credential provider and verified transfers.
pub struct Registry {
    transport: transport::Transport,
}

impl Registry {
    /// Create a registry client with the supplied transport and login settings.
    pub fn new(config: RegistryConfig, credentials: Arc<dyn Credentials>) -> Self {
        Self {
            transport: transport::Transport::new(config, credentials),
        }
    }
}

/// A registry protocol, transfer or image verification failure.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The registry-qualified reference is invalid.
    #[snafu(display("invalid registry reference"))]
    Reference,
    /// A login or configured credential helper could not be used.
    #[snafu(display("could not read registry credentials"))]
    Credentials,
    /// A redirect, token realm or upload location crossed its trust boundary.
    #[snafu(display("registry location is outside the allowed origin"))]
    UntrustedLocation,
    /// Registry authentication failed or a token expired.
    #[snafu(display("registry authentication failed (HTTP 401)"))]
    Unauthorized,
    /// The registry denied the repository action.
    #[snafu(display("registry action denied (HTTP 403)"))]
    Denied,
    /// The registry rate limit persisted after bounded retries.
    #[snafu(display("registry rate limit (HTTP 429)"))]
    RateLimited,
    /// The registry returned an unexpected status.
    #[snafu(display("registry returned HTTP {status} for {operation}"))]
    Status {
        /// The status code.
        status: u16,
        /// The requested operation.
        operation: &'static str,
    },
    /// The registry response lacked valid protocol metadata.
    #[snafu(display("invalid registry response: {reason}"))]
    Protocol {
        /// The metadata expected.
        reason: &'static str,
    },
    /// The HTTP exchange could not complete.
    #[snafu(display("registry HTTP transport failed"))]
    Transport,
    /// An original blob did not match its descriptor or registry digest.
    #[snafu(display("registry content digest does not match {expected}"))]
    Digest {
        /// The descriptor or response digest.
        expected: covalence_oci_spec::Digest,
    },
    /// A declared or observed length does not match the descriptor.
    #[snafu(display("registry content size: expected {expected}, got {actual}"))]
    Size {
        /// The expected length in bytes.
        expected: u64,
        /// The observed or declared length in bytes.
        actual: u64,
    },
    /// The response body stopped before the expected length.
    #[snafu(display("truncated registry stream: expected {expected}, got {actual}"))]
    Truncated {
        /// The expected length in bytes.
        expected: u64,
        /// Bytes read before truncation.
        actual: u64,
    },
    /// The layout or graph cannot supply the requested content.
    #[snafu(display("invalid or incomplete OCI layout: {reason}"))]
    Layout {
        /// The layout requirement that failed.
        reason: &'static str,
    },
    /// An I/O operation failed.
    #[snafu(context(false), display("OCI I/O: {source}"))]
    Io {
        /// The operating system error.
        source: io::Error,
    },
    /// An OCI descriptor or document was invalid.
    #[snafu(context(false), display("OCI document: {source}"))]
    Spec {
        /// The spec error.
        source: covalence_oci_spec::Error,
    },
    /// Importing or reopening an image failed verification.
    #[snafu(context(false), display("{source}"))]
    Image {
        /// The image error.
        source: ImageError,
    },
}
