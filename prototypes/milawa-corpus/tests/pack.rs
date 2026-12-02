use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    thread,
};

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
    let fixture = include_bytes!("../fixtures/eleven.sexp");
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
            format!("https://public-cas.autoresearch.inc/{}", fields[1])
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

fn source_tree(root: &Path) {
    let fixture = include_bytes!("../fixtures/eleven.sexp");
    for stage in [
        "utilities",
        "logic",
        "level2",
        "level3",
        "level4",
        "level5",
        "level6",
        "level7",
        "level8",
        "level9",
        "level10",
        "user",
    ] {
        let dir = root.join("ACL2/bootstrap").join(stage);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("book"), format!("{stage}\n")).unwrap();
    }
    fs::create_dir_all(root.join("Proofs")).unwrap();
    fs::write(root.join("Proofs/zip-proofs.sh"), fixture).unwrap();
    fs::write(root.join("README"), b"synthetic\n").unwrap();
}

#[test]
fn user_stage_fills_level_eleven_from_the_milawa_root() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("milawa");
    source_tree(&source);
    let out = success(run("pack", &source, &temp.path().join("a"), SHA, false));
    assert_eq!(out.lines().count(), 12);
    let report = success(run(
        "verify-pack",
        &source,
        &temp.path().join("a"),
        SHA,
        false,
    ));
    assert!(report.contains("files 14\n"), "{report}");

    // Without the user stage, nothing is left for Level 11.
    fs::remove_dir_all(source.join("ACL2/bootstrap/user")).unwrap();
    let failed = run("pack", &source, &temp.path().join("b"), SHA, false);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("level 11 has no source files"));
}

fn publish_verify(output: &Path, tsv: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_milawa-corpus"))
        .arg("publish-verify")
        .arg(output)
        .arg(tsv)
        .args(args)
        .output()
        .unwrap()
}

/// Serve `objects` by path over HTTP/1.1 and answer 404 for anything else.
fn serve(objects: Arc<Mutex<HashMap<String, Vec<u8>>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap();
            let path = request
                .split(' ')
                .nth(1)
                .unwrap_or("")
                .trim_start_matches('/');
            let (status, body) = match objects.lock().unwrap().get(path) {
                Some(body) => ("200 OK", body.clone()),
                None => ("404 Not Found", b"Block not found".to_vec()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    endpoint
}

#[test]
fn publish_verify_checks_keys_local_digests_and_remote_readback() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("milawa");
    source_tree(&source);
    let output = temp.path().join("pack");
    success(run("pack", &source, &output, SHA, false));
    let tsv_text = success(run("publish-dry-run", &source, &output, SHA, false));
    let tsv = temp.path().join("r2.tsv");
    fs::write(&tsv, &tsv_text).unwrap();
    let rows: Vec<Vec<String>> = tsv_text
        .lines()
        .skip(1)
        .map(|row| row.split('\t').map(str::to_owned).collect())
        .collect();

    let report = success(publish_verify(&output, &tsv, &[]));
    assert_eq!(report, success(publish_verify(&output, &tsv, &[])));
    let legacy_tsv = temp.path().join("legacy.tsv");
    fs::write(
        &legacy_tsv,
        tsv_text.replace(
            "https://public-cas.autoresearch.inc/",
            "https://cas.autoresearch.inc/",
        ),
    )
    .unwrap();
    assert_eq!(report, success(publish_verify(&output, &legacy_tsv, &[])));
    assert!(report.contains("\"local\": \"verified\""), "{report}");
    assert!(report.contains("\"online\": null"), "{report}");
    assert!(report.contains(&format!("\"objects\": {}", rows.len())));
    for row in &rows {
        assert!(report.contains(&format!("\"r2_key\": \"{}\"", row[1])));
    }

    // Edited, dropped or extra rows and changed local bytes are rejected.
    let edits: [fn(&str) -> String; 4] = [
        |t| t.replacen("/bytes\t", "/byte\t", 1),
        |t| t.lines().take(2).map(|l| format!("{l}\n")).collect(),
        |t| format!("{t}{}\n", t.lines().nth(1).unwrap()),
        |t| t.replacen("path\t", "file\t", 1),
    ];
    for edit in edits {
        let bad = temp.path().join("bad.tsv");
        fs::write(&bad, edit(&tsv_text)).unwrap();
        assert!(!publish_verify(&output, &bad, &[]).status.success());
    }
    let pack = output.join("packs").join(&rows[0][4]);
    let original = fs::read(&pack).unwrap();
    let mut changed = original.clone();
    changed[0] ^= 1;
    fs::write(&pack, &changed).unwrap();
    assert!(!publish_verify(&output, &tsv, &[]).status.success());
    fs::write(&pack, &original).unwrap();

    if Command::new("curl").arg("--version").output().is_err() {
        eprintln!("skipping online checks: curl is unavailable");
        return;
    }
    let objects = Arc::new(Mutex::new(HashMap::new()));
    let endpoint = serve(objects.clone());
    for row in &rows[1..] {
        let local = if row[0].ends_with("manifest.car") {
            output.join("manifest.car")
        } else {
            output.join("packs").join(&row[4])
        };
        objects
            .lock()
            .unwrap()
            .insert(row[1].clone(), fs::read(local).unwrap());
    }
    let online = ["--online", "--endpoint", &endpoint, "--timeout", "10"];
    let report = success(publish_verify(&output, &legacy_tsv, &online));
    let published = rows.len() - 1;
    assert!(
        report.contains(&format!(
            "\"status\": {{\"missing\": 1, \"published\": {published}}}"
        )),
        "{report}"
    );
    assert!(report.contains(&format!(
        "\"r2_key\": \"{}\", \"raw_cid\": \"{}\", \"kind\": \"pack\", \"bytes\": {}, \"remote\": \"missing\"",
        rows[0][1], rows[0][4], rows[0][3]
    )));
    let strict = [&online[..], &["--require-published"]].concat();
    assert!(!publish_verify(&output, &tsv, &strict).status.success());

    objects
        .lock()
        .unwrap()
        .insert(rows[0][1].clone(), original.clone());
    success(publish_verify(&output, &tsv, &strict));
    objects.lock().unwrap().insert(rows[0][1].clone(), changed);
    let mismatch = publish_verify(&output, &tsv, &online);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stdout).contains("\"remote\": \"mismatch\""));
}
