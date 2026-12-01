//! Round-trip tests over the vendored COLORE files (lane b): for every `.clif` file listed as
//! vendored in `vendor/colore/manifest.json`, `parse(print(parse(src)))` equals `parse(src)`
//! up to spans. Runs `clif-lean roundtrip vendor/colore`.
//!
//! The number of files round-tripped must equal the number the manifest lists as vendored
//! (2651 at the pinned commit). Without a manifest the test only checks that the directory has
//! no `.clif` file either.

use std::path::PathBuf;
use std::process::Command;

#[test]
#[ignore = "requires COLORE_CHECKOUT with its pinned provenance manifest"]
fn roundtrip_vendored() {
    let vendor = PathBuf::from(std::env::var_os("COLORE_CHECKOUT").expect("set COLORE_CHECKOUT"));
    let out = Command::new(env!("CARGO_BIN_EXE_clif-lean"))
        .arg("roundtrip")
        .arg(&vendor)
        .output()
        .expect("run clif-lean roundtrip");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    let summary = stdout.lines().last().expect("summary line");
    let files: usize = summary
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .expect("file count");
    let vendored = match std::fs::read(vendor.join("manifest.json")) {
        Ok(bytes) => {
            let m: serde_json::Value = serde_json::from_slice(&bytes).expect("manifest JSON");
            m["files"]
                .as_object()
                .expect("files map")
                .values()
                .filter(|e| e["vendored"].as_bool() == Some(true))
                .count()
        }
        Err(_) => 0,
    };
    assert_eq!(files, vendored, "{summary}");
}
