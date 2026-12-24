//! Member crates take each other by path alone, or through the workspace
//! table. An exact version on a member's own path dependency stops resolving
//! when the workspace version moves, as the port to a newer release does.
//!
//! Benchmarks set `test = true`, so that `cargo test` and `glu bench` run them.

use std::{fs, path::Path};

fn manifests(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            let name = path.file_name().unwrap();
            if name != "target" && name != "node_modules" {
                manifests(&path, found);
            }
        } else if path.file_name().unwrap() == "Cargo.toml" {
            found.push(path);
        }
    }
}

#[test]
fn members_do_not_pin_exact_versions_of_covalence_paths() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = Vec::new();
    for dir in ["crates", "tools"] {
        manifests(&root.join(dir), &mut found);
    }
    assert!(
        found.len() > 10,
        "found only {} member manifests",
        found.len()
    );
    let pinned: Vec<String> = found
        .iter()
        .flat_map(|manifest| {
            let text = fs::read_to_string(manifest).unwrap();
            let lines: Vec<String> = text
                .lines()
                .filter(|line| {
                    line.trim_start().starts_with("covalence-")
                        && line.contains("path =")
                        && line.contains("version = \"=")
                })
                .map(|line| format!("{}: {}", manifest.display(), line.trim()))
                .collect();
            lines
        })
        .collect();
    assert!(
        pinned.is_empty(),
        "exact versions on path dependencies:\n{}",
        pinned.join("\n")
    );
}

/// Parameter studies with their own command line and output, which
/// `glu bench` leaves out.
const STUDIES: [&str; 1] = ["crates/sqlite/cas/benches/policies.rs"];

#[test]
fn benchmarks_are_standard() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = Vec::new();
    manifests(&root.join("crates"), &mut found);
    let (mut standard, mut others) = (0, Vec::new());
    for manifest in found {
        let Ok(benches) = fs::read_dir(manifest.with_file_name("benches")) else {
            continue;
        };
        let text = fs::read_to_string(&manifest).unwrap();
        for bench in benches {
            let bench = bench.unwrap().path();
            let name = bench.file_stem().unwrap().to_str().unwrap();
            let target = format!("[[bench]]\nname = \"{name}\"\nharness = false\ntest = true\n");
            if text.contains(&target) {
                standard += 1;
            } else {
                others.push(bench.strip_prefix(&root).unwrap().display().to_string());
            }
        }
    }
    assert!(standard > 1, "found only {standard} standard benchmarks");
    assert_eq!(
        others, STUDIES,
        "a benchmark needs `harness = false` and `test = true`: see docs/benchmarking.md"
    );
}
