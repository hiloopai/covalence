//! Vendoring COLORE (lane d): classify every `.clif` file of a checkout at the pinned commit,
//! copy the CC BY-SA 4.0 ones to `vendor/colore/` (keeping paths), and write
//! `vendor/colore/manifest.json`. Files without a licence header are recorded in the manifest as
//! not vendored and are never copied. Format: `vendor/colore/README.md`.

use covalence_lib_error::miette;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use miette::{IntoDiagnostic, Result, WrapErr, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::licence::{self, Attribution, CC_BY_SA_4_0, Licence};

/// The pinned COLORE commit.
pub const COLORE_COMMIT: &str = "28912a28876182e6d6d172b9f703a03376f84611";

/// The COLORE repository.
pub const COLORE_REPOSITORY: &str = "https://github.com/gruninger/colore";

/// The legal code of the licence of the vendored files.
pub const LICENCE_URL: &str = "https://creativecommons.org/licenses/by-sa/4.0/legalcode";

/// Reason recorded for files that are not vendored.
pub const NO_LICENCE_HEADER: &str = "not vendored: no licence header";

/// The manifest's schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// `vendor/colore/manifest.json`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub upstream_repository: String,
    pub upstream_revision: String,
    pub retrieved_utc: String,
    pub licence: String,
    pub licence_url: String,
    /// Every `.clif` file under `ontologies/`, keyed by path.
    pub files: BTreeMap<String, FileEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileEntry {
    pub size: u64,
    pub sha256: String,
    /// `"CC-BY-SA-4.0"`, or `null` when the file has no licence header.
    pub licence: Option<String>,
    pub vendored: bool,
    /// `"not vendored: no licence header"` for files that are not vendored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
}

impl Manifest {
    /// Paths of the vendored files, sorted.
    pub fn vendored(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .filter(|(_, e)| e.vendored)
            .map(|(p, _)| p.as_str())
    }
}

/// Lower-case hexadecimal SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Every regular file under `root/rel` (recursively), as `/`-separated paths relative to `root`,
/// sorted. Symbolic links are rejected so that nothing outside the tree is read.
fn walk(root: &Path, rel: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![rel.to_owned()];
    while let Some(dir) = stack.pop() {
        let abs = root.join(&dir);
        let entries = fs::read_dir(&abs)
            .into_diagnostic()
            .wrap_err_with(|| format!("reading {}", abs.display()))?;
        for entry in entries {
            let entry = entry.into_diagnostic()?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                bail!("non-UTF-8 file name under {}", abs.display());
            };
            let path = format!("{dir}/{name}");
            let ty = entry.file_type().into_diagnostic()?;
            if ty.is_symlink() {
                bail!("symbolic link {path}: refusing to follow");
            } else if ty.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Check that `checkout` is a detached checkout of [`COLORE_COMMIT`] when it is a git checkout.
fn check_revision(checkout: &Path) -> Result<()> {
    let head = checkout.join(".git/HEAD");
    if let Ok(head) = fs::read_to_string(&head) {
        ensure!(
            head.trim() == COLORE_COMMIT,
            "{} is at {:?}, not the pinned commit {COLORE_COMMIT}; run `git checkout {COLORE_COMMIT}`",
            checkout.display(),
            head.trim()
        );
    }
    Ok(())
}

/// Classify every `.clif` file of a COLORE checkout.
pub fn build_manifest(checkout: &Path, retrieved_utc: &str) -> Result<Manifest> {
    check_revision(checkout)?;
    let mut files = BTreeMap::new();
    for path in walk(checkout, "ontologies")? {
        if !path.ends_with(".clif") {
            continue;
        }
        let bytes = fs::read(checkout.join(&path))
            .into_diagnostic()
            .wrap_err_with(|| format!("reading {path}"))?;
        let src = String::from_utf8_lossy(&bytes);
        let lic = licence::detect(&src);
        let vendored = lic == Licence::CcBySa40;
        let entry = FileEntry {
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            licence: lic.spdx().map(str::to_owned),
            vendored,
            reason: (!vendored).then(|| NO_LICENCE_HEADER.to_owned()),
            attribution: vendored.then(|| licence::attribution(&src)),
        };
        files.insert(path, entry);
    }
    ensure!(
        !files.is_empty(),
        "no .clif files under {}/ontologies",
        checkout.display()
    );
    Ok(Manifest {
        schema_version: SCHEMA_VERSION,
        upstream_repository: COLORE_REPOSITORY.to_owned(),
        upstream_revision: COLORE_COMMIT.to_owned(),
        retrieved_utc: retrieved_utc.to_owned(),
        licence: CC_BY_SA_4_0.to_owned(),
        licence_url: LICENCE_URL.to_owned(),
        files,
    })
}

/// Copy the vendorable files into `dest` (keeping paths) and write `dest/manifest.json`.
///
/// `dest/ontologies/` is rebuilt from scratch, so files dropped from the manifest disappear.
/// Each copied file is re-hashed against the manifest, and the result is checked with
/// [`check`].
pub fn vendor(checkout: &Path, dest: &Path, manifest: &Manifest) -> Result<()> {
    let tree = dest.join("ontologies");
    if tree.exists() {
        fs::remove_dir_all(&tree)
            .into_diagnostic()
            .wrap_err_with(|| format!("clearing {}", tree.display()))?;
    }
    for path in manifest.vendored() {
        let entry = &manifest.files[path];
        let bytes = fs::read(checkout.join(path))
            .into_diagnostic()
            .wrap_err_with(|| format!("reading {path}"))?;
        ensure!(
            sha256_hex(&bytes) == entry.sha256,
            "{path} changed since it was classified"
        );
        let target = dest.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).into_diagnostic()?;
        }
        fs::write(&target, &bytes)
            .into_diagnostic()
            .wrap_err_with(|| format!("writing {}", target.display()))?;
    }
    let mut json = serde_json::to_string_pretty(manifest).into_diagnostic()?;
    json.push('\n');
    fs::write(dest.join("manifest.json"), json).into_diagnostic()?;
    check(dest)
}

/// Read `dest/manifest.json`.
pub fn read_manifest(dest: &Path) -> Result<Manifest> {
    let path = dest.join("manifest.json");
    let text = fs::read_to_string(&path)
        .into_diagnostic()
        .wrap_err_with(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text)
        .into_diagnostic()
        .wrap_err_with(|| format!("parsing {}", path.display()))
}

/// Check that `dest` matches its manifest: every vendored file present with its hash, no
/// unlisted files, no file without a licence header.
pub fn check(dest: &Path) -> Result<()> {
    let manifest = read_manifest(dest)?;
    let mut problems = Vec::new();
    ensure!(
        manifest.schema_version == SCHEMA_VERSION,
        "unknown manifest schema_version"
    );
    ensure!(
        manifest.upstream_repository == COLORE_REPOSITORY,
        "unexpected upstream_repository"
    );
    ensure!(
        manifest.upstream_revision == COLORE_COMMIT,
        "manifest is for {}, not the pinned commit {COLORE_COMMIT}",
        manifest.upstream_revision
    );
    ensure!(
        manifest.licence == CC_BY_SA_4_0,
        "manifest licence is not {CC_BY_SA_4_0}"
    );
    for (path, e) in &manifest.files {
        let ok_path = path.starts_with("ontologies/")
            && path.ends_with(".clif")
            && !path
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == "..");
        if !ok_path {
            problems.push(format!("{path}: not a path under ontologies/"));
            continue;
        }
        if e.vendored {
            if e.licence.as_deref() != Some(CC_BY_SA_4_0) || e.reason.is_some() {
                problems.push(format!("{path}: vendored but licence is {:?}", e.licence));
            }
        } else if e.licence.is_some() || e.reason.as_deref() != Some(NO_LICENCE_HEADER) {
            problems.push(format!(
                "{path}: not vendored without the no-licence reason"
            ));
        }
    }
    let on_disk: Vec<String> = if dest.join("ontologies").is_dir() {
        walk(dest, "ontologies")?
    } else {
        Vec::new()
    };
    for path in &on_disk {
        match manifest.files.get(path) {
            None => problems.push(format!("{path}: present but not in the manifest")),
            Some(e) if !e.vendored => {
                problems.push(format!("{path}: present but marked not vendored"));
            }
            Some(e) => {
                let bytes = fs::read(dest.join(path)).into_diagnostic()?;
                if bytes.len() as u64 != e.size || sha256_hex(&bytes) != e.sha256 {
                    problems.push(format!("{path}: size or sha256 differs from the manifest"));
                } else if licence::detect(&String::from_utf8_lossy(&bytes)) != Licence::CcBySa40 {
                    problems.push(format!("{path}: header does not state CC BY-SA 4.0"));
                }
            }
        }
    }
    let present: std::collections::BTreeSet<&str> = on_disk.iter().map(String::as_str).collect();
    for path in manifest.vendored() {
        if !present.contains(path) {
            problems.push(format!("{path}: listed as vendored but missing"));
        }
    }
    if !problems.is_empty() {
        let n = problems.len();
        problems.truncate(50);
        bail!(
            "vendor/colore does not match its manifest ({n} problems):\n{}",
            problems.join("\n")
        );
    }
    let vendored = manifest.vendored().count();
    println!(
        "vendor/colore: {vendored} vendored, {} not vendored, all hashes match",
        manifest.files.len() - vendored
    );
    Ok(())
}

/// Today's date (UTC) as `YYYY-MM-DD`, for `retrieved_utc`.
pub fn today_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Proleptic Gregorian date of a day count since 1970-01-01 (H. Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// A scratch directory for tests.
#[cfg(test)]
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("clif-lean-vendor-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "/*
 * Copyright (c) University of Toronto and others. All rights reserved.
 * The content of this file is licensed under the Creative Commons Attribution-
 * ShareAlike 4.0 Unported license. The legal text of this license can be
 * found at http://creativecommons.org/licenses/by-sa/4.0/legalcode.
 *
 * Contributors:
 *    Michael Gruninger - initial implementation
 */
";

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_376), (2025, 10, 15));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn vendor_round_trip() {
        let checkout = scratch("checkout");
        let dest = scratch("dest");
        fs::create_dir_all(checkout.join("ontologies/fam/sub dir")).unwrap();
        fs::write(
            checkout.join("ontologies/fam/a.clif"),
            format!("{HEADER}(cl-text a)"),
        )
        .unwrap();
        fs::write(
            checkout.join("ontologies/fam/sub dir/b c.clif"),
            format!("{HEADER}(cl-text b)"),
        )
        .unwrap();
        fs::write(
            checkout.join("ontologies/fam/nolicence.clif"),
            "(cl-text n)",
        )
        .unwrap();
        fs::write(checkout.join("ontologies/fam/notes.txt"), "not clif").unwrap();
        let m = build_manifest(&checkout, "2026-10-15").unwrap();
        assert_eq!(m.files.len(), 3);
        assert_eq!(
            m.vendored().collect::<Vec<_>>(),
            ["ontologies/fam/a.clif", "ontologies/fam/sub dir/b c.clif"]
        );
        let n = &m.files["ontologies/fam/nolicence.clif"];
        assert!(!n.vendored && n.licence.is_none() && n.attribution.is_none());
        assert_eq!(n.reason.as_deref(), Some(NO_LICENCE_HEADER));
        vendor(&checkout, &dest, &m).unwrap();
        assert!(!dest.join("ontologies/fam/nolicence.clif").exists());
        assert!(dest.join("ontologies/fam/sub dir/b c.clif").exists());
        check(&dest).unwrap();
        let back = read_manifest(&dest).unwrap();
        assert_eq!(
            back.files["ontologies/fam/a.clif"]
                .attribution
                .as_ref()
                .unwrap()
                .contributors,
            ["Michael Gruninger - initial implementation"]
        );

        // Tampering, extra files and unlicensed files are all caught.
        fs::write(
            dest.join("ontologies/fam/a.clif"),
            format!("{HEADER}(cl-text tampered)"),
        )
        .unwrap();
        assert!(check(&dest).is_err());
        fs::write(
            dest.join("ontologies/fam/a.clif"),
            format!("{HEADER}(cl-text a)"),
        )
        .unwrap();
        check(&dest).unwrap();
        fs::write(dest.join("ontologies/fam/nolicence.clif"), "(cl-text n)").unwrap();
        assert!(check(&dest).is_err());
        fs::remove_file(dest.join("ontologies/fam/nolicence.clif")).unwrap();
        fs::remove_file(dest.join("ontologies/fam/a.clif")).unwrap();
        assert!(check(&dest).is_err());

        let _ = fs::remove_dir_all(&checkout);
        let _ = fs::remove_dir_all(&dest);
    }
}
