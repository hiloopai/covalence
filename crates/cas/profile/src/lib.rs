//! Named stores over the legacy S3 CAS layout, shared by CLI consumers.
//!
//! In `~/.config/cov/config.toml` (resolved with the platform's usual config
//! directory rules), configure one table per store:
//!
//! ```toml
//! [cas.archive]
//! id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
//! location = "s3://bucket/"
//! endpoint = "https://s3.us-east-1.amazonaws.com"
//! aws_profile = "archive"
//! ```
//!
//! Enroll the authority's HTTPS endpoint and bucket/prefix in the trusted
//! local config. Every request authenticates that endpoint with TLS. To
//! enroll a private authority, set `ca_certificate` to a PEM CA certificate
//! file to trust it exclusively. Relative paths refer to the directory
//! containing the configuration. Credentials and region use AWS settings,
//! optionally with an explicit `aws_profile`.
//!
//! The `_cov/store-id` object in that namespace contains the 32 raw bytes of
//! the store ID. Configure the ID returned by [`init`] at the enrolled
//! endpoint and location.
//! Existing `blake3/<digest>/bytes` objects keep their original keys.
#![deny(missing_docs)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use covalence_cas_kv::KvCas;
use covalence_cas_trait::Get;
use covalence_kv_s3::{AwsOptions, S3Kv};
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Blake3, Format, O256};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{ResultExt, Snafu};
use covalence_lib_serde::serde::{self, Deserialize};
use data_encoding::HEXLOWER;

const STORE_ID_KEY: &[u8] = b"_cov/store-id";

/// Failures opening or reading a named store.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The Covalence configuration could not be loaded.
    #[snafu(transparent)]
    Config {
        /// The configuration failure.
        source: covalence_lib_config::Error,
    },
    /// The S3 client could not be configured.
    #[snafu(transparent)]
    S3 {
        /// The S3 configuration failure.
        source: covalence_kv_s3::Error,
    },
    /// A store marker operation failed.
    #[snafu(display("could not access the CAS store ID: {source}"))]
    Marker {
        /// The key-value failure.
        source: covalence_kv_trait::Error,
    },
    /// The configured S3 location has no store ID marker.
    #[snafu(display("CAS location has no store ID; initialize it with cov cas init"))]
    MissingMarker,
    /// The store ID marker did not contain exactly 32 bytes.
    #[snafu(display("invalid CAS store ID marker; expected exactly 32 raw bytes"))]
    InvalidMarker,
    /// A configured store ID did not contain canonical lowercase hex.
    #[snafu(display(
        "invalid CAS store ID for profile {name:?}; expected 64 lowercase hex digits"
    ))]
    InvalidId {
        /// The configured profile name.
        name: String,
    },
    /// No configured store matches the name or ID.
    #[snafu(display("no CAS profile for {selector:?}"))]
    NoProfile {
        /// The requested profile name or store ID.
        selector: String,
    },
    /// Multiple profiles have this ID. Select a name explicitly.
    #[snafu(display("multiple CAS profiles have store ID {id}; select a profile name"))]
    AmbiguousProfile {
        /// The requested store ID.
        id: O256,
    },
    /// The stored marker disagrees with the configured ID.
    #[snafu(display("CAS store ID mismatch: expected {expected}, found {actual}"))]
    Mismatch {
        /// The expected store ID.
        expected: O256,
        /// The ID found in S3.
        actual: O256,
    },
    /// A content read failed, including a digest mismatch.
    #[snafu(transparent)]
    Content {
        /// The content-addressed read failure.
        source: covalence_cas_trait::Error,
    },
}

#[derive(Deserialize)]
#[serde(crate = "serde")]
struct Config {
    #[serde(default)]
    cas: BTreeMap<String, Profile>,
}

#[derive(Deserialize)]
#[serde(crate = "serde", deny_unknown_fields)]
struct Profile {
    id: String,
    location: String,
    endpoint: String,
    ca_certificate: Option<PathBuf>,
    aws_profile: Option<String>,
}

fn parse_id(text: &str) -> Option<O256> {
    if text.len() != 64 {
        return None;
    }
    let mut bytes = [0; 32];
    HEXLOWER.decode_mut(text.as_bytes(), &mut bytes).ok()?;
    Some(O256::from_array(bytes))
}

fn connect(
    location: &str,
    endpoint: &str,
    ca_certificate: Option<&Path>,
    aws_profile: Option<String>,
) -> Result<S3Kv, Error> {
    Ok(S3Kv::from_aws_https(
        location.parse()?,
        &AwsOptions {
            profile: aws_profile,
            ..AwsOptions::default()
        },
        endpoint,
        ca_certificate,
    )?)
}

fn store_id(kv: &dyn Kv) -> Result<O256, Error> {
    // Read one extra byte to reject overlong markers without buffering a remote object.
    let bytes = kv
        .get_range(STORE_ID_KEY, 0, 33)
        .context(MarkerSnafu)?
        .ok_or(Error::MissingMarker)?;
    let bytes = <[u8; 32]>::try_from(bytes.as_ref()).map_err(|_| Error::InvalidMarker)?;
    Ok(O256::from_array(bytes))
}

fn initialize(kv: &dyn Kv) -> Result<O256, Error> {
    let id = O256::random(&mut covalence_lib_rand::rng());
    if kv
        .put_new(STORE_ID_KEY, id.into_bytes().to_vec().into())
        .context(MarkerSnafu)?
    {
        return Ok(id);
    }
    store_id(kv)
}

/// Create an ID at an enrolled S3 location or return its existing ID.
///
/// Uses a conditional write so two initializers agree on the same ID. Existing
/// content objects are untouched. Returns an error if a present marker is malformed.
pub fn init(
    location: &str,
    endpoint: &str,
    ca_certificate: Option<&Path>,
    aws_profile: Option<String>,
) -> Result<O256, Error> {
    initialize(&connect(location, endpoint, ca_certificate, aws_profile)?)
}

/// A store opened at its enrolled HTTPS authority and checked against its ID.
pub struct Store {
    id: O256,
    cas: KvCas,
}

impl Store {
    /// Open a store selected by profile name or canonical hexadecimal store ID.
    pub fn open(selector: &str) -> Result<Self, Error> {
        let dir = covalence_lib_config::config_dir("cov", None)?;
        let config: Config = covalence_lib_config::read_required(&dir.join("config.toml"))?;
        let (name, profile) = if let Some(id) = parse_id(selector) {
            let mut matches = config
                .cas
                .iter()
                .filter(|(_, profile)| profile.id == selector);
            let profile = matches.next();
            if matches.next().is_some() {
                return Err(Error::AmbiguousProfile { id });
            }
            profile
        } else {
            config.cas.get_key_value(selector)
        }
        .ok_or_else(|| Error::NoProfile {
            selector: selector.to_owned(),
        })?;
        let expected = parse_id(&profile.id).ok_or_else(|| Error::InvalidId {
            name: name.to_owned(),
        })?;
        let ca_certificate = profile.ca_certificate.as_ref().map(|path| dir.join(path));
        let kv = connect(
            &profile.location,
            &profile.endpoint,
            ca_certificate.as_deref(),
            profile.aws_profile.clone(),
        )?;
        let actual = store_id(&kv)?;
        if actual != expected {
            return Err(Error::Mismatch { expected, actual });
        }
        Ok(Self {
            id: actual,
            cas: KvCas::new(kv.into_dyn()),
        })
    }

    /// The ID stored in the marker and pinned by the local profile.
    pub fn id(&self) -> O256 {
        self.id
    }

    /// Read and verify a legacy object by its BLAKE3 digest.
    pub fn get(&self, digest: &[u8; 32]) -> Result<Option<Bytes>, Error> {
        let cid = Blake3::new(Format::BLAKE3, digest).expect("32-byte BLAKE3 digest");
        Ok(self.cas.get(&cid)?)
    }
}

#[cfg(test)]
mod tests {
    use covalence_kv_memory::MemoryKv;

    use super::*;

    #[test]
    fn marker_is_create_only_and_raw_256_bits() {
        let kv = MemoryKv::default();
        assert!(matches!(store_id(&kv), Err(Error::MissingMarker)));
        let id = initialize(&kv).unwrap();
        assert_eq!(id, initialize(&kv).unwrap());
        assert_eq!(id, store_id(&kv).unwrap());
        assert_eq!(
            kv.get(STORE_ID_KEY).unwrap().unwrap().as_ref(),
            id.as_bytes()
        );
        assert_eq!(parse_id(&id.to_string()), Some(id));
        assert_eq!(parse_id(""), None);
    }

    #[test]
    fn malformed_marker_is_not_replaced() {
        for len in [0, 31, 33, 1024] {
            let kv = MemoryKv::default();
            kv.put(STORE_ID_KEY, vec![42; len].into()).unwrap();
            assert!(matches!(initialize(&kv), Err(Error::InvalidMarker)));
            assert_eq!(kv.size(STORE_ID_KEY).unwrap(), Some(len as u64));
        }
    }
}
