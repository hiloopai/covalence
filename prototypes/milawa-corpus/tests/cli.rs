use std::{fs, process::Command};

use covalence_lib_cid::{Bdasl, Cid};

#[test]
fn ingest_verify_and_diff_use_the_same_disk_store() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("input.events");
    let store = directory.path().join("blocks");
    fs::write(&input, include_str!("../fixtures/eleven.events")).unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_milawa-corpus"))
            .args(args)
            .arg("--store")
            .arg(&store)
            .output()
            .unwrap()
    };
    let ingest = run(&["ingest", input.to_str().unwrap()]);
    assert!(
        ingest.status.success(),
        "{}",
        String::from_utf8_lossy(&ingest.stderr)
    );
    let output = String::from_utf8(ingest.stdout).unwrap();
    let root = output.trim();
    let verify = run(&["verify", root]);
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );
    assert!(
        String::from_utf8(verify.stdout)
            .unwrap()
            .contains("11 levels, 66 events")
    );
    let diff = run(&["diff-levels", root, "1", "2"]);
    assert!(
        diff.status.success(),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff = String::from_utf8(diff.stdout).unwrap();
    let names = diff
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "\"LEMMA-2\"",
            "\"STEP-2\"",
            "\"WITNESS-2\"",
            "\"epoch-dependent\""
        ]
    );

    let root_name = root.parse::<Cid<Bdasl>>().unwrap().raw_blake3().unwrap();
    let path = store.join(root_name.to_string());
    fs::write(&path, b"corrupt").unwrap();
    let corrupt = run(&["verify", root]);
    assert!(!corrupt.status.success());
    assert!(String::from_utf8_lossy(&corrupt.stderr).contains("Corrupt"));
    fs::remove_file(&path).unwrap();
    let missing = run(&["verify", root]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Missing"));
}
