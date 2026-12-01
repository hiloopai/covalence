use std::{fs, path::Path, process::Command};

use covalence_cas_car::PRAGMA;
use covalence_lib_cid::Blake3;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn run(
    command: &str,
    source: &Path,
    output: &Path,
    sha: &str,
    bundle: bool,
) -> std::process::Output {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_milawa-corpus"));
    cli.arg(command)
        .arg(source)
        .arg(output)
        .args(["--upstream-sha", sha]);
    if bundle {
        cli.arg("--bundle");
    }
    cli.output().unwrap()
}

fn success(result: std::process::Output) -> String {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn verifies_external_packs_and_standalone_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let fixture = include_bytes!("../fixtures/eleven.events");
    for level in (1..=11).rev() {
        let level = source.join(format!("level{level}"));
        fs::create_dir_all(&level).unwrap();
        fs::write(level.join("events"), fixture).unwrap();
    }
    let empty = source.join("bootstrap/logic/empty");
    fs::create_dir_all(empty.parent().unwrap()).unwrap();
    fs::write(&empty, []).unwrap();
    let large = source.join("bootstrap/level11/proof");
    fs::create_dir_all(large.parent().unwrap()).unwrap();
    fs::write(&large, fixture.repeat(200)).unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");

    let first = success(run("pack", &source, &a, SHA, true));
    assert_eq!(first, success(run("pack", &source, &b, SHA, true)));
    assert_eq!(first.lines().count(), 12);
    assert!(!run("pack", &source, &a, SHA, true).status.success());
    for archive in ["manifest.car", "bundle.car"] {
        let bytes = fs::read(a.join(archive)).unwrap();
        assert_eq!(bytes[PRAGMA.len()], 0x80);
        assert_eq!(bytes, fs::read(b.join(archive)).unwrap());
    }
    let packs = fs::read_dir(a.join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(packs.len(), 2);
    for name in &packs {
        let bytes = fs::read(a.join("packs").join(name)).unwrap();
        assert_eq!(bytes, fs::read(b.join("packs").join(name)).unwrap());
        assert_eq!(name.to_str().unwrap(), Blake3::of(&bytes).to_string());
    }
    let external = success(run("verify-pack", &source, &a, SHA, false));
    assert!(external.contains("files 13\n"));
    fs::remove_dir_all(b.join("packs")).unwrap();
    assert_eq!(
        external,
        success(run("verify-pack", &source, &b, SHA, true))
    );
    assert!(
        !run("verify-pack", &source, &a, &"0".repeat(40), false)
            .status
            .success()
    );

    let tsv = success(run("publish-dry-run", &source, &a, SHA, false));
    assert_eq!(tsv.lines().count(), 4);
    for row in tsv.lines().skip(1) {
        let fields = row.split('\t').collect::<Vec<_>>();
        let bytes = fs::read(fields[0]).unwrap();
        let cid = Blake3::of(&bytes);
        let encoded = data_encoding::BASE32_NOPAD
            .encode(cid.digest())
            .to_ascii_lowercase();
        assert_eq!(fields[1], format!("blake3/{encoded}/bytes"));
        assert_eq!(
            fields[2],
            format!("https://cas.autoresearch.inc/{}", fields[1])
        );
        assert_eq!(fields[3], bytes.len().to_string());
        assert_eq!(fields[4], cid.to_string());
    }

    fs::write(&empty, b"changed").unwrap();
    assert!(!run("verify-pack", &source, &a, SHA, false).status.success());
    fs::write(&empty, []).unwrap();

    let pack = a.join("packs").join(&packs[0]);
    let mut bytes = fs::read(&pack).unwrap();
    bytes[0] ^= 1;
    fs::write(&pack, bytes).unwrap();
    assert!(!run("verify-pack", &source, &a, SHA, false).status.success());
    assert!(
        !run("publish-dry-run", &source, &a, SHA, false)
            .status
            .success()
    );
    fs::remove_file(pack).unwrap();
    assert!(!run("verify-pack", &source, &a, SHA, false).status.success());

    let car = b.join("bundle.car");
    let mut bytes = fs::read(&car).unwrap();
    bytes[PRAGMA.len()] = 0x01;
    fs::write(car, bytes).unwrap();
    assert!(!run("verify-pack", &source, &b, SHA, true).status.success());
}
