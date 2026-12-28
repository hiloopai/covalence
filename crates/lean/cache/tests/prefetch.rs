#![cfg(feature = "lake-tests")]

mod support;

use std::{fs, process::Command, sync::atomic::Ordering};

fn run(command: &mut Command) -> String {
    let result = command.output().unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.status.success(), "{log}");
    log
}

#[test]
fn a_partial_put_report_warms_only_missing_outputs_and_lake_still_checks_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let cache = dir.path().join("cache");
    let server = support::Server::new(&dir.path().join("s3"));
    let toolchain = std::env::var("LAKE_TEST_TOOLCHAIN")
        .unwrap_or_else(|_| "leanprover/lean4:nightly-2026-10-30".into());
    fs::create_dir_all(root.join("Demo")).unwrap();
    fs::write(root.join("lean-toolchain"), &toolchain).unwrap();
    fs::write(
        root.join("lakefile.toml"),
        "name = \"demo\"\n[[lean_lib]]\nname = \"Demo\"\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), ".lake/\nbuild/\n").unwrap();
    fs::write(
        root.join("Demo.lean"),
        "module\npublic import Demo.A\npublic import Demo.B\npublic import Demo.C\n",
    )
    .unwrap();
    for name in ["A", "B", "C"] {
        fs::write(
            root.join(format!("Demo/{name}.lean")),
            format!("module\npublic def value{name} : Nat := 1\n"),
        )
        .unwrap();
    }
    let lake = run(Command::new("lean")
        .arg("--print-prefix")
        .env("ELAN_TOOLCHAIN", &toolchain));
    let cli = |action: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cov-lake-cache"));
        command
            .current_dir(&root)
            // By-input keys cross workspaces. Use another publisher so this
            // still exercises report-driven prefetch without a snapshot.
            .args([
                action,
                "--repository",
                if action == "put" { "t/q" } else { "t/p" },
            ])
            .env("LAKE", format!("{}/bin/lake", lake.trim()))
            .env("ELAN_TOOLCHAIN", &toolchain)
            .env("LAKE_CACHE_DIR", &cache)
            .env("LAKE_ARTIFACT_CACHE", "true")
            .env_remove("LAKE_CI_POOL_DIR")
            .env_remove("AWS_SESSION_TOKEN")
            .env_remove("AWS_PROFILE")
            .env("LAKE_CI_BUCKET", "bucket")
            .env("AWS_REGION", "us-east-1")
            .env("AWS_ENDPOINT_URL", &server.endpoint)
            .env("AWS_ACCESS_KEY_ID", "test-key")
            .env("AWS_SECRET_ACCESS_KEY", "test-secret");
        command
    };
    run(Command::new("git").current_dir(&root).args(["init", "-q"]));
    run(Command::new("lake")
        .current_dir(&root)
        .env("ELAN_TOOLCHAIN", &toolchain)
        .env("LAKE_CACHE_DIR", &cache)
        .env("LAKE_ARTIFACT_CACHE", "true")
        .args(["build", "Demo"]));
    run(Command::new("git").current_dir(&root).args(["add", "."]));
    run(Command::new("git").current_dir(&root).args([
        "-c",
        "user.name=fixture",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "initial",
    ]));
    run(cli("put").arg("--outputs-only"));
    let report = root.join("build/lake-cache/outputs.json");
    let mut hints: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    let rows = hints["outputs"].as_array_mut().unwrap();
    assert_eq!(rows.len(), 4);
    rows.pop(); // A genuine on-demand lookup.
    let warm = cache
        .join("outputs/demo")
        .join(format!("{}.json", rows[0]["input"].as_str().unwrap()));
    let original = fs::read(&warm).unwrap();
    rows.push(rows[1].clone()); // No duplicate GET.
    let partial = dir.path().join("partial.json");
    fs::write(&partial, serde_json::to_vec(&hints).unwrap()).unwrap();
    for file in fs::read_dir(cache.join("outputs/demo")).unwrap() {
        let path = file.unwrap().path();
        if path != warm {
            fs::remove_file(path).unwrap();
        }
    }
    let build = root.join(".lake/build");
    fs::remove_dir_all(&build).unwrap();
    server.reads.lock().unwrap().clear();
    server.writes.lock().unwrap().clear();
    server.deny.store(true, Ordering::Relaxed);
    let restore = || {
        run(cli("get")
            .env("COVALENCE_LAKE_PREFETCH_OUTPUTS", &partial)
            .args(["--", "Demo"]))
    };
    let log = restore();
    assert!(
        log.contains("prefetched 2 outputs by input hash")
            && log.contains("fetched 3 outputs by input hash")
            && !log.contains("Built Demo"),
        "{log}"
    );
    assert_eq!(fs::read(&warm).unwrap(), original);
    assert_eq!(
        server
            .reads
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.contains("/out/demo/"))
            .count(),
        3
    );
    assert!(run(cli("put").arg("--outputs-only")).contains("nothing built"));
    fs::remove_dir_all(&build).unwrap();
    fs::remove_dir_all(&cache).unwrap();
    fs::write(root.join("Demo.lean"), "module\npublic import Demo.A\npublic import Demo.B\npublic import Demo.C\npublic def combined : Nat := valueA + valueB\n").unwrap();
    let changed = restore();
    assert!(
        changed.contains("prefetched 3 outputs")
            && changed.contains("Built Demo ")
            && !changed.contains("Built Demo."),
        "{changed}"
    );
    assert!(server.writes.lock().unwrap().is_empty());
    assert!(!server.conditional_writes.lock().unwrap().is_empty());
}
