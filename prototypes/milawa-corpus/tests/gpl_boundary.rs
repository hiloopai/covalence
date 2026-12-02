//! Keeps upstream ACL2/Milawa sources, exports and derived CAS data out of
//! this permissively licensed crate.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Extensions of upstream sources, proof data and packed CAS output.
const UPSTREAM_EXTENSIONS: &[&str] = &[
    "lisp", "lsp", "events", "proof", "mpcert", "xorb", "car", "acl2", "cert", "pcert0", "pcert1",
    "port", "image", "7z",
];

/// Largest synthetic fixture allowed under `fixtures/`.
const FIXTURE_LIMIT: u64 = 16 * 1024;

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let ty = entry.file_type().unwrap();
        if ty.is_dir() {
            if entry.file_name() != "target" && entry.file_name() != ".git" {
                files(&path, out);
            }
        } else {
            out.push(path);
        }
    }
}

fn crate_files() -> (PathBuf, Vec<PathBuf>) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    files(&root, &mut out);
    out.sort();
    (root, out)
}

#[test]
fn no_upstream_or_packed_files_are_committed() {
    let (root, files) = crate_files();
    assert!(files.len() > 10, "walked too few files under {root:?}");
    for path in &files {
        let relative = path.strip_prefix(&root).unwrap().display().to_string();
        let name = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        let extension = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        assert!(
            !extension.is_some_and(|e| UPSTREAM_EXTENSIONS.contains(&e.as_str())),
            "{relative} has an upstream or packed-data extension"
        );
        // Pack outputs are named by their CIDs.
        assert!(
            !(name.starts_with("bafk") || name.starts_with("bafy")),
            "{relative} looks like a CAS block"
        );
    }
}

#[test]
fn no_upstream_license_headers_or_copyright_lines() {
    // Built from parts so this file does not match itself.
    let needles = [
        ["GNU General", " Public License"].concat(),
        ["Free Software", " Foundation"].concat(),
        ["Kookamara", " LLC"].concat(),
    ];
    let (root, files) = crate_files();
    for path in &files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for needle in &needles {
            assert!(
                !text.contains(needle.as_str()),
                "{} contains {needle:?}",
                path.strip_prefix(&root).unwrap().display()
            );
        }
    }
}

#[test]
fn fixtures_are_small_synthetic_inputs_and_tests_are_rust() {
    let (root, files) = crate_files();
    let mut fixtures = 0;
    for path in &files {
        let relative = path.strip_prefix(&root).unwrap();
        match relative.components().next().unwrap().as_os_str().to_str() {
            Some("fixtures") => {
                fixtures += 1;
                let size = fs::metadata(path).unwrap().len();
                assert!(size <= FIXTURE_LIMIT, "{relative:?} has {size} bytes");
                let text = fs::read_to_string(path).unwrap();
                assert!(
                    text.starts_with("; Synthetic"),
                    "{relative:?} must start with a `; Synthetic` header"
                );
            }
            Some("tests") => assert_eq!(
                path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "{relative:?}: tests author their inputs in Rust"
            ),
            _ => {}
        }
    }
    assert!(fixtures > 0);
}
