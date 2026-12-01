//! `vendor/hets-lib/manifest.json`: the pinned Hets-lib commit and the SHA-256 of each
//! vendored file.

use covalence_lib_error::miette;
use std::path::Path;

use miette::{IntoDiagnostic, Result, miette};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Deserialize)]
#[doc = "The manifest representation."]
pub struct Manifest {
    #[doc = "The underlying error."]
    pub source: String,
    #[doc = "The commit recorded for this value."]
    pub commit: String,
    #[doc = "The files recorded for this value."]
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Deserialize)]
#[doc = "The file entry representation."]
pub struct FileEntry {
    #[doc = "The path of the input or output file."]
    pub path: String,
    #[doc = "The sha256 recorded for this value."]
    pub sha256: String,
    #[doc = "The size recorded for this value."]
    pub size: u64,
}

/// Read the manifest of a vendor directory.
pub fn read_manifest(vendor: &Path) -> Result<Manifest> {
    let text = std::fs::read_to_string(vendor.join("manifest.json")).into_diagnostic()?;
    serde_json::from_str(&text).into_diagnostic()
}

/// Lowercase hexadecimal SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Check every vendored file against the manifest.
pub fn check(vendor: &Path) -> Result<Manifest> {
    let manifest = read_manifest(vendor)?;
    for f in &manifest.files {
        let bytes = std::fs::read(vendor.join(&f.path)).into_diagnostic()?;
        if bytes.len() as u64 != f.size || sha256_hex(&bytes) != f.sha256 {
            return Err(miette!(
                "{} does not match vendor/hets-lib/manifest.json",
                f.path
            ));
        }
    }
    Ok(manifest)
}
