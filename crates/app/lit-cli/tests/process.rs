use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_covalence-lit"))
        .current_dir(dir)
        .arg("--json")
        .args(args)
        .output()
        .unwrap()
}

fn success(dir: &Path, args: &[&str]) -> Value {
    let output = run(dir, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    serde_json::from_slice(&output.stdout).unwrap()
}

fn manifest(dir: &Path) {
    fs::write(dir.join("artifact.bin"), vec![0x80; 2 * 1024 * 1024 + 7]).unwrap();
    fs::write(dir.join("manifest.yaml"), r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - slug: document
    work_kind: paper
    title: Concurrency Model
    external_ids: {doi: '10.1256/test'}
    tags: [systems]
    authors: [{family: Smith}]
    artifacts: [{path: artifact.bin, role: other}]
    collections: [pilot]
notes:
  - {slug: annotation, title: Annotation, note_kind: reading_note, targets: ['#1@p2'], body: Read this, author: staff}
distillations:
  - slug: summary
    title: Summary
    distillation_kind: single_work_distillation
    body: A review
    author: staff
    sources: [{target: '#1', role: primary}]
collections:
  - {slug: pilot, title: Pilot}
"#).unwrap();
}

#[test]
fn sqlite_lifecycle_and_all_query_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    manifest(path);
    let init = success(path, &["--store", "local.db", "init"]);
    let initial = init["head"].as_str().unwrap();
    assert_eq!(init["domain_id"].as_str().unwrap().len(), 64);
    let preview = success(
        path,
        &[
            "--store",
            "local.db",
            "apply",
            "-f",
            "manifest.yaml",
            "--dry-run",
        ],
    );
    assert_eq!(preview["head"], initial);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["assigned"].as_array().unwrap().len(), 4);
    assert_eq!(
        fs::read_to_string(path.join("local.db.head"))
            .unwrap()
            .trim(),
        initial
    );
    let applied = success(
        path,
        &["--store", "local.db", "apply", "-f", "manifest.yaml"],
    );
    assert_eq!(applied["previous_head"], initial);
    assert_ne!(applied["head"], init["head"]);
    let work = success(
        path,
        &["--store", "local.db", "show", "doi:10.1256/TEST@p2"],
    );
    assert_eq!(work["record"]["title"], "Concurrency Model");
    assert_eq!(work["kind"], "work");
    let found = success(
        path,
        &[
            "--store",
            "local.db",
            "find",
            "--kind",
            "paper",
            "--author",
            "Smith",
            "--tag",
            "systems",
            "--collection",
            "pilot",
            "--search",
            "concurrency",
        ],
    );
    assert_eq!(found["results"].as_array().unwrap().len(), 1);
    assert_eq!(found["results"][0]["object_id"], work["object_id"]);
    assert_eq!(
        success(path, &["--store", "local.db", "show", "work:document"]),
        work
    );
    assert_eq!(
        success(
            path,
            &["--store", "local.db", "find", "--search", "Concurrency"]
        )["results"],
        found["results"]
    );
    assert_eq!(
        success(path, &["--store", "local.db", "find", "--tag", "missing"])["results"],
        serde_json::json!([])
    );

    let backlinks = success(path, &["--store", "local.db", "backlinks", "#1"]);
    assert_eq!(backlinks["notes"][0]["slug"], "annotation");
    assert_eq!(backlinks["distillations"][0]["slug"], "summary");
    assert_eq!(backlinks["collections"][0]["slug"], "pilot");
    let stale = success(path, &["--store", "local.db", "check-stale", "--all"]);
    assert_eq!(stale["reports"][0]["sources"][0]["status"], "FRESH");
    success(
        path,
        &[
            "--store",
            "local.db",
            "verify-distill",
            "summary",
            "--status",
            "agent_checked",
            "--reviewer",
            "bot",
        ],
    );
    let show = success(path, &["--store", "local.db", "show", "summary"]);
    assert_eq!(show["record"]["verification"]["reviewed_by"], "bot");
    success(path, &["--store", "local.db", "refresh-cuts", "summary"]);
    let verify = success(path, &["--store", "local.db", "verify", "--full-artifacts"]);
    assert_eq!(verify["indexes_verified"], 12);
    assert_eq!(verify["artifacts_verified"], 1);
    let unknown = run(path, &["--store", "local.db", "show", "#999"]);
    assert!(!unknown.status.success());
    assert!(unknown.stdout.is_empty());
    assert!(String::from_utf8(unknown.stderr).unwrap().contains("#999"));

    let dangerous = run(
        path,
        &["--store", "local.db", "export-car", "--out", "./local.db"],
    );
    assert!(!dangerous.status.success());
    success(path, &["--store", "local.db", "show", "#1"]);
}

#[test]
fn archive_only_exchange_contains_the_full_new_closure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    manifest(path);
    let init = success(path, &["--car-out", "initial.car", "init"]);
    let initial = init["head"].as_str().unwrap();
    let changed = success(
        path,
        &[
            "--car-in",
            "initial.car",
            "--head",
            initial,
            "--car-out",
            "next.car",
            "apply",
            "-f",
            "manifest.yaml",
        ],
    );
    let head = changed["head"].as_str().unwrap();
    assert_ne!(head, initial);
    assert_eq!(changed["previous_head"], initial);
    let checked = success(
        path,
        &[
            "--car-in",
            "next.car",
            "--head",
            head,
            "verify",
            "--full-artifacts",
        ],
    );
    assert_eq!(checked["artifacts_verified"], 1);
    assert_eq!(checked["head"], head);
    let old = success(path, &["--car-in", "next.car", "--head", initial, "find"]);
    assert_eq!(old["head"], initial);
    assert_eq!(old["results"], serde_json::json!([]));
    success(
        path,
        &["--store", "restored.db", "import-car", "--in", "next.car"],
    );
    let found = success(path, &["--store", "restored.db", "show", "#1"]);
    assert_eq!(found["slug"], "document");
    success(
        path,
        &[
            "--store",
            "restored.db",
            "export-car",
            "--out",
            "restored.car",
        ],
    );
    let restored = success(
        path,
        &["--car-in", "restored.car", "check-stale", "summary"],
    );
    assert_eq!(restored["head"], head);
    assert_eq!(restored["reports"][0]["sources"][0]["status"], "FRESH");
    success(
        path,
        &[
            "--car-in",
            "next.car",
            "--head",
            head,
            "--car-out",
            "preview.car",
            "apply",
            "-f",
            "manifest.yaml",
            "--dry-run",
        ],
    );
    assert!(!path.join("preview.car").exists());
}

#[test]
fn simultaneous_writers_publish_both_batches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    success(path, &["--store", "library.db", "init"]);
    let mut children = Vec::new();
    for slug in ["first", "second"] {
        let file = format!("{slug}.json");
        fs::write(
            path.join(&file),
            serde_json::to_vec(&serde_json::json!({
                "schema": "vc.cov.lit.ingest-manifest.v1",
                "works": [{"slug": slug, "work_kind": "paper", "title": slug}],
            }))
            .unwrap(),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_covalence-lit"))
            .current_dir(path)
            .args(["--json", "--store", "library.db", "apply", "-f", &file])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        children.push(child);
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let found = success(path, &["--store", "library.db", "find"]);
    let records = found["results"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["number"], 1);
    assert_eq!(records[1]["number"], 2);
}

#[test]
fn moria_commands_validate_before_advancing_the_head() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    fs::create_dir_all(path.join("papers/works/sample")).unwrap();
    fs::write(path.join("papers/works/sample/work.json"),
        br#"{"schema":"moria.paper.v1","id":"sample","csl":{"type":"paper-conference","title":"A sample paper"}}"#,
    ).unwrap();
    fs::write(path.join("papers/works/sample/notes.md"), "# Work notes").unwrap();
    let init = success(path, &["--store", "library.db", "init"]);
    let preview = success(
        path,
        &[
            "--store",
            "library.db",
            "import-moria",
            "--dry-run",
            "--dir",
            "papers",
        ],
    );
    assert_eq!(preview["head"], init["head"]);
    let imported = success(
        path,
        &["--store", "library.db", "import-moria", "--dir", "papers"],
    );
    assert_ne!(imported["head"], init["head"]);
    let exported = success(
        path,
        &["--store", "library.db", "export-moria", "--dir", "restored"],
    );
    assert_eq!(exported["works"], 1);
    assert_eq!(exported["notes"], 1);
    for name in ["notes.md", "work.json"] {
        assert_eq!(
            fs::read(path.join(format!("papers/works/sample/{name}"))).unwrap(),
            fs::read(path.join(format!("restored/works/sample/{name}"))).unwrap(),
        );
    }
}
