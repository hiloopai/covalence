//! Native WebTransport clients and servers, through [`wtransport`].
//!
//! An internal facade (a crate that re-exports other crates) for Covalence's
//! own crates. Its API may change without notice.
//!
//! [WebTransport] carries independent reliable streams and unreliable datagrams
//! over HTTP/3. Endpoints run on a Tokio runtime. Browser clients use the
//! browser's WebTransport API; this crate provides the native implementation.
//!
//! The upstream configuration builders and certificate verification defaults
//! are unchanged. Use [`wtransport`] for the full API.
//!
//! [`Identity::self_signed`] creates an ECDSA P-256 key and a self-signed certificate
//! valid for 14 days from generation. Nothing is written to disk or renewed
//! automatically. Calling again generates a different key and certificate hash.
//!
//! The certificate meets the [WebTransport certificate pinning] requirements.
//! Give browser clients its SHA-256 hash bytes as `serverCertificateHashes`
//! with `algorithm: "sha-256"`, through a trusted channel. Native clients can
//! use [`wtransport::config::ClientConfigBuilder::with_server_certificate_hashes`].
//!
//! For HTTPS, reuse the certificate and key with the HTTP stack's TLS
//! configuration, setting its own application protocols as below. It remains
//! self-signed: ordinary HTTPS clients need explicit trust, and verify the
//! hostname against the certificate's names.
//!
//! ```
//! use covalence_lib_webtransport::{
//!     ClientConfig, Identity, ServerConfig, wtransport,
//! };
//!
//! let identity = Identity::self_signed(["localhost", "127.0.0.1", "::1"])?;
//! let hash = identity.certificate_chain().as_slice()[0].hash();
//! let hash_bytes: [u8; 32] = *hash.as_ref(); // For browser certificate pinning.
//! let client = ClientConfig::builder()
//!     .with_bind_default()
//!     .with_server_certificate_hashes([hash])
//!     .build();
//!
//! // HTTPS over TCP uses its own protocol list, rather than WebTransport's h3.
//! let mut https = wtransport::tls::server::build_default_tls_config(
//!     identity.clone_identity(),
//! );
//! https.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
//!
//! let server = ServerConfig::builder()
//!     .with_bind_default(4433)
//!     .with_identity(identity)
//!     .build();
//! # let _ = (hash_bytes, client, https, server);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [WebTransport certificate pinning]: https://www.w3.org/TR/webtransport/#dom-webtransportoptions-servercertificatehashes
//!
//! [WebTransport]: https://www.w3.org/TR/webtransport/

pub use wtransport;
pub use wtransport::{
    ClientConfig, Connection, Endpoint, Identity, RecvStream, SendStream, ServerConfig,
};
