mod support;
#[cfg(unix)]
#[path = "support/workloads.rs"]
mod workloads;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::Ordering,
};

use serde_json::Value;
use support::Server;

/// The toolchain on `PATH`, which CI sets per tested release.
fn toolchain() -> String {
    std::env::var("LAKE_TEST_TOOLCHAIN")
        .unwrap_or_else(|_| "leanprover/lean4:nightly-2026-10-30".into())
}
/// elan's directory name for `toolchain()`, under `toolchains/`.
fn elan_directory() -> String {
    let toolchain = toolchain();
    let (origin, tag) = toolchain.split_once(':').unwrap();
    let origin = if tag.starts_with("nightly-") {
        format!("{origin}-nightly")
    } else {
        origin.to_owned()
    };
    format!("{}---{tag}", origin.replace('/', "--"))
}

/// The prefix of the toolchain on `PATH`.
fn path_toolchain() -> PathBuf {
    static PREFIX: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PREFIX
        .get_or_init(|| {
            let output = checked(Command::new("lean").arg("--print-prefix"));
            PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
        })
        .clone()
}

// s3s-fs base64-encodes the entire key in one metadata filename (NAME_MAX=255).
const REPOSITORY: &str = "t/p";

fn checked(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "command failed\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

struct Fixture {
    temporary: tempfile::TempDir,
    root: PathBuf,
    server: Server,
    /// Lake's cache, the host's: every checkout on a host shares it.
    cache: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let cache = temporary.path().join("cache");
        Self::on(temporary, cache)
    }

    /// Another checkout on `host`'s host, publishing to its own pool.
    fn beside(host: &Self) -> Self {
        Self::on(tempfile::tempdir().unwrap(), host.cache.clone())
    }

    fn on(temporary: tempfile::TempDir, cache: PathBuf) -> Self {
        let root = temporary.path().join("project");
        fs::create_dir_all(root.join("Demo")).unwrap();
        fs::write(root.join("lean-toolchain"), format!("{}\n", toolchain())).unwrap();
        fs::write(
            root.join("lakefile.toml"),
            "name = \"demo\"\ndefaultTargets = [\"Demo\"]\n[[lean_lib]]\nname = \"Demo\"\n",
        )
        .unwrap();
        fs::write(root.join(".gitignore"), ".lake/\nbuild/\n").unwrap();
        fs::write(
            root.join("Demo/A.lean"),
            "module\npublic theorem a (n : Nat) : n + 0 = n := by simp\n",
        )
        .unwrap();
        fs::write(
            root.join("Demo/B.lean"),
            "module\npublic theorem b (n : Nat) : 0 + n = n := by simp\n",
        )
        .unwrap();
        fs::write(
            root.join("Demo.lean"),
            "module\npublic import Demo.A\npublic import Demo.B\n",
        )
        .unwrap();
        checked(Command::new("git").args(["init", "-q"]).arg(&root));
        fs::write(temporary.path().join("github-path"), "").unwrap();
        let server = Server::new(&temporary.path().join("s3"));
        let fixture = Self {
            temporary,
            root,
            server,
            cache,
        };
        checked(fixture.lake().args(["env", "true"]));
        fixture.commit();
        fixture
    }

    fn env(&self, command: &mut Command) {
        command
            .current_dir(&self.root)
            .env("ELAN_TOOLCHAIN", toolchain())
            // The toolchain on `PATH`, which no test installs or publishes but
            // the one that removes `LAKE`.
            .env("LAKE", path_toolchain().join("bin/lake"))
            .env("ELAN_HOME", self.temporary.path().join("elan"))
            .env("GITHUB_PATH", self.temporary.path().join("github-path"))
            .env("LAKE_CACHE_DIR", &self.cache)
            .env("LAKE_ARTIFACT_CACHE", "true")
            .env("AWS_REGION", "us-east-1")
            .env("AWS_ENDPOINT_URL", &self.server.endpoint)
            .env("AWS_ACCESS_KEY_ID", "test-key")
            .env("AWS_SECRET_ACCESS_KEY", "test-secret")
            .env_remove("AWS_SESSION_TOKEN")
            .env_remove("AWS_PROFILE")
            .env_remove("COVALENCE_LAKE_SCOPE")
            .env_remove("CURL")
            .env("LAKE_CI_BUCKET", "bucket")
            .env("GITHUB_REPOSITORY", REPOSITORY);
    }

    fn lake(&self) -> Command {
        let mut cmd = Command::new("lake");
        self.env(&mut cmd);
        cmd
    }

    fn cli(&self, action: &str) -> Command {
        self.cli_for(action, REPOSITORY)
    }

    fn cli_for(&self, action: &str, repository: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cov-lake-cache"));
        self.env(&mut cmd);
        cmd.args([action, "--repository", repository]);
        cmd
    }

    fn commit(&self) {
        checked(
            Command::new("git")
                .current_dir(&self.root)
                .args(["add", "."]),
        );
        checked(
            Command::new("git")
                .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
                .current_dir(&self.root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qm",
                    "test fixture",
                ]),
        );
    }

    fn build(&self) {
        checked(self.cli("build").args(["--", "Demo"]));
    }
    fn record(&self, name: &str) -> PathBuf {
        self.root.join("build/lake-cache").join(name)
    }
    /// The publication report of the root package.
    fn publish(&self) -> Value {
        checked(self.cli("put").arg("--seed"));
        let report: Value =
            serde_json::from_slice(&fs::read(self.record("publication.json")).unwrap()).unwrap();
        report["packages"][0].clone()
    }
    fn scope(&self) -> String {
        let receipt: Value =
            serde_json::from_slice(&fs::read(self.record("success.json")).unwrap()).unwrap();
        receipt["identity"]["scope"].as_str().unwrap().to_owned()
    }
    /// The pool object holding the bytes of a local file.
    fn pool_object(&self, path: &Path) -> PathBuf {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(fs::read(path).unwrap());
        let digest = data_encoding::BASE32_NOPAD
            .encode(&digest)
            .to_ascii_lowercase();
        self.temporary
            .path()
            .join("s3/bucket/lake")
            .join(self.scope())
            .join("cas/sha2-256")
            .join(digest)
            .join("bytes.zst")
    }
    fn revision(&self) -> String {
        let output = checked(
            Command::new("git")
                .current_dir(&self.root)
                .args(["rev-parse", "HEAD"]),
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }
    fn reset_local(&self) {
        for directory in [self.root.join(".lake/build"), self.cache.clone()] {
            if directory.exists() {
                fs::remove_dir_all(directory).unwrap();
            }
        }
    }
}

/// Asserts that Lake's artifact cache holds each of `expected`. A restore
/// leaves outputs there; with the cache writable and `restoreAllArtifacts`
/// unset, Lake reads them from the cache and copies only `.ilean` files into
/// `.lake/build`.
fn assert_restored(fixture: &Fixture, expected: &[Vec<u8>]) {
    let cached: Vec<Vec<u8>> = fs::read_dir(fixture.temporary.path().join("cache/artifacts"))
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .collect();
    for (index, bytes) in expected.iter().enumerate() {
        assert!(
            cached.contains(bytes),
            "olean {index} is not in the artifact cache"
        );
    }
}

fn oleans(root: &Path) -> Vec<Vec<u8>> {
    ["A", "B"]
        .into_iter()
        .flat_map(|name| {
            ["olean", "olean.server", "olean.private"].map(|extension| {
                fs::read(root.join(format!(".lake/build/lib/lean/Demo/{name}.{extension}")))
                    .unwrap()
            })
        })
        .collect()
}

#[test]
fn embedded_nul_strings_survive_publication_and_native_restore() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic def withNul : String := \"a\\x00b\"\n",
    )
    .unwrap();
    fixture.commit();
    fixture.build();
    let expected = oleans(&fixture.root);
    fixture.publish();
    fixture.reset_local();
    let restored = log(&checked(&mut fixture.cli("get")));
    // Recorded unpacked: the restore places each output file, and Lake runs
    // no archiver.
    assert!(restored.contains("placed 0 archives and "), "{restored}");
    // `lake env lean` below reads `.lake/build`, which a cache hit fills only
    // when all artifacts are restored.
    let built = log(&checked(
        fixture
            .lake()
            .env("LAKE_RESTORE_ARTIFACTS", "true")
            .args(["build", "--wfail", "Demo"]),
    ));
    assert!(!built.contains("Unpacked"), "{built}");
    assert_restored(&fixture, &expected);
    fs::write(
        fixture.root.join("Check.lean"),
        "import Demo.A\n#eval withNul.toList.map Char.toNat\n",
    )
    .unwrap();
    let result = checked(fixture.lake().args(["env", "lean", "Check.lean"]));
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        "[97, 0, 98]"
    );
}

#[cfg(unix)]
fn private_toolchain(fixture: &Fixture) -> PathBuf {
    use std::os::unix::fs::symlink;

    let prefix = path_toolchain();
    let overlay = fixture.temporary.path().join("toolchain");
    fs::create_dir_all(overlay.join("bin")).unwrap();
    for entry in fs::read_dir(&prefix).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "bin" {
            symlink(entry.path(), overlay.join(entry.file_name())).unwrap();
        }
    }
    for entry in fs::read_dir(prefix.join("bin")).unwrap() {
        let entry = entry.unwrap();
        let destination = overlay.join("bin").join(entry.file_name());
        if matches!(
            entry.file_name().to_str(),
            Some("lean" | "lake" | "leantar")
        ) {
            // Lake prefers the toolchain beside its resolved executable.
            fs::copy(entry.path(), destination).unwrap();
        } else {
            symlink(entry.path(), destination).unwrap();
        }
    }
    overlay
}

#[cfg(unix)]
#[test]
fn changing_the_archive_tool_invalidates_receipts_and_remote_scope() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    let overlay = private_toolchain(&fixture);
    // ELF permits trailing data: change identity without changing behavior.
    let destination = overlay.join("bin/leantar");
    let mut bytes = fs::read(&destination).unwrap();
    bytes.extend_from_slice(b"archive-tool-identity-test");
    fs::write(destination, bytes).unwrap();
    let writes = fixture.server.writes.lock().unwrap().len();
    let result = fixture
        .cli("put")
        .env("LAKE", overlay.join("bin/lake"))
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("receipt does not match"));
    assert_eq!(fixture.server.writes.lock().unwrap().len(), writes);
    fixture.reset_local();
    let result = checked(fixture.cli("get").env("LAKE", overlay.join("bin/lake")));
    assert!(String::from_utf8_lossy(&result.stdout).contains("no published build"));
    assert!(
        !fixture
            .root
            .join(".lake/build/lib/lean/Demo/A.olean")
            .exists()
    );
}

#[test]
fn deep_extension_data_survives_publication_and_native_restore() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("Demo/A.lean"),
        r#"import Lean
open Lean
initialize listExt : SimplePersistentEnvExtension (List Nat) (Array (List Nat)) ←
  registerSimplePersistentEnvExtension {
    addEntryFn := Array.push
    addImportedFn := Array.flatten
  }
"#,
    )
    .unwrap();
    fs::write(
        fixture.root.join("Demo/B.lean"),
        "import Demo.A\nopen Lean\nrun_cmd modifyEnv (listExt.addEntry · (List.range 50000))\n",
    )
    .unwrap();
    fs::write(fixture.root.join("Demo.lean"), "import Demo.B\n").unwrap();
    fixture.commit();
    fixture.build();
    let path = fixture.root.join(".lake/build/lib/lean/Demo/B.olean");
    let expected = fs::read(&path).unwrap();
    fixture.publish();
    fixture.reset_local();
    checked(&mut fixture.cli("get"));
    let result = checked(
        fixture
            .lake()
            .env("LAKE_RESTORE_ARTIFACTS", "true")
            .args(["build", "--wfail", "Demo"]),
    );
    for log in [&result.stdout, &result.stderr] {
        let log = String::from_utf8_lossy(log);
        assert!(
            !log.contains("Built Demo"),
            "recompiled restored data: {log}"
        );
    }
    assert_restored(&fixture, std::slice::from_ref(&expected));
    fs::write(
        fixture.root.join("Check.lean"),
        r#"import Demo.B
open Lean
run_cmd unless listExt.getState (← getEnv) == #[List.range 50000] do
  throwError "restored extension data differs"
"#,
    )
    .unwrap();
    checked(fixture.lake().args(["env", "lean", "Check.lean"]));
}

fn log(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn incremental_publish_sends_only_the_difference_and_restore_reuses_proofs() {
    let fixture = Fixture::new();
    fixture.build();
    let first = fixture.publish();
    // Counts of the artifacts each revision names anew; `uploaded` leaves out
    // those the publish by input hash just stored.
    let named = |report: &Value| report["artifacts"].as_u64().unwrap();
    assert!(named(&first) > 2);
    let before = fixture.server.writes.lock().unwrap().len();
    let conditional_before = fixture.server.conditional_writes.lock().unwrap().len();
    let incumbents = fixture
        .server
        .writes
        .lock()
        .unwrap()
        .iter()
        .filter(|key| key.contains("/out/"))
        .map(|key| {
            let path = fixture
                .temporary
                .path()
                .join("s3")
                .join(key.trim_start_matches('/'));
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert!(!incumbents.is_empty());
    // A put takes only outputs written since the last one read Lake's, so a
    // warm put retries them only where the checkout lost that mark.
    fs::remove_file(fixture.record("unpublished-since")).unwrap();
    let warm = fixture.publish();
    assert_eq!(warm["changed"], 0);
    assert_eq!(warm["uploaded"], 0);
    assert_eq!(warm["nodes"], 0);
    // Warm publication attempts atomic creation of existing output mappings.
    // Each must fail its precondition, leaving every incumbent byte unchanged.
    let conditionals = fixture.server.conditional_writes.lock().unwrap();
    let rejected = conditionals[conditional_before..]
        .iter()
        .filter(|(key, _)| key.contains("/out/"))
        .collect::<Vec<_>>();
    assert_eq!(rejected.len(), incumbents.len(), "{rejected:?}");
    assert!(
        rejected.iter().all(|(_, status)| *status == 412),
        "{rejected:?}"
    );
    for (path, bytes) in &incumbents {
        assert_eq!(&fs::read(path).unwrap(), bytes);
    }
    // Actual build writes: only the revision pointer.
    let writes = fixture.server.writes.lock().unwrap();
    let pool = writes[before..]
        .iter()
        .filter(|key| !key.contains("/lake/src/"))
        .collect::<Vec<_>>();
    let output_attempts = pool
        .iter()
        .filter(|key| key.contains("/out/"))
        .collect::<Vec<_>>();
    assert_eq!(output_attempts.len(), rejected.len(), "{output_attempts:?}");
    assert!(output_attempts.iter().all(|key| {
        rejected
            .iter()
            .any(|(rejected, _)| rejected.as_str() == key.as_str())
    }));
    let actual = pool
        .iter()
        .filter(|key| !key.contains("/out/"))
        .collect::<Vec<_>>();
    assert_eq!(actual.len(), 1, "{actual:?}");
    assert!(actual[0].contains("/rev/"));
    // Sources: nothing, as the commit's record names its tree and targets.
    let sources = writes.len() - before - pool.len();
    assert_eq!(sources, 0, "{:?}", &writes[before..]);
    drop(writes);
    drop(conditionals);
    let path = fixture.root.join("Demo/A.lean");
    fs::write(
        &path,
        format!(
            "{}public theorem added (n : Nat) : n = n := rfl\n",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    fixture.commit();
    fixture.build();
    let changed = fixture.publish();
    assert!(changed["parent"].is_string());
    assert!(named(&changed) > 0);
    assert!(changed["changed"].as_u64().unwrap() < changed["entries"].as_u64().unwrap());
    assert!(named(&changed) < named(&first));
    let expected = oleans(&fixture.root);
    let mapping = fs::read_to_string(fixture.record("packages/demo.jsonl")).unwrap();
    let row: Value = serde_json::from_str(mapping.lines().nth(1).unwrap()).unwrap();
    let artifact = fixture
        .temporary
        .path()
        .join("cache/artifacts")
        .join(row[1]["i"].as_str().unwrap_or_else(|| panic!("{row}")));
    let object = fixture.pool_object(&artifact);
    assert!(object.is_file());
    fixture.reset_local();
    checked(&mut fixture.cli("get"));
    let result = log(&checked(fixture.lake().args(["build", "--wfail", "Demo"])));
    assert!(
        !result.contains("Built Demo"),
        "recompiled restored proofs: {result}"
    );
    assert_restored(&fixture, &expected);
    // Same-size corruption of a stored artifact fails its CID check.
    let mut decoded = zstd::stream::decode_all(fs::read(&object).unwrap().as_slice()).unwrap();
    decoded[0] ^= 1;
    fs::write(
        &object,
        zstd::stream::encode_all(decoded.as_slice(), 1).unwrap(),
    )
    .unwrap();
    fixture.reset_local();
    assert!(!fixture.cli("get").output().unwrap().status.success());
}

/// Each file of Lake's artifact cache with its modification time.
fn artifact_listing(fixture: &Fixture) -> Vec<(PathBuf, std::time::SystemTime)> {
    let mut files: Vec<_> = fs::read_dir(fixture.temporary.path().join("cache/artifacts"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.path(), entry.metadata().unwrap().modified().unwrap())
        })
        .collect();
    files.sort();
    files
}

#[test]
fn a_second_restore_into_a_warm_cache_succeeds_and_writes_nothing() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    fixture.reset_local();
    checked(&mut fixture.cli("dependencies"));
    checked(&mut fixture.cli("get"));
    let warm = artifact_listing(&fixture);
    assert!(!warm.is_empty());
    // Forget which roots this host installed, so the restore transfers every
    // entry again into a cache that already holds its read-only artifacts.
    fs::remove_dir_all(fixture.temporary.path().join("cache/covalence/installed")).unwrap();
    fs::remove_dir_all(fixture.temporary.path().join("cache/covalence/mapped")).unwrap();
    checked(&mut fixture.cli("dependencies"));
    let again = log(&checked(&mut fixture.cli("get")));
    assert!(!again.contains(" 0 changed entries"), "{again}");
    assert_eq!(artifact_listing(&fixture), warm);
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
}

#[test]
fn restore_uses_the_nearest_published_ancestor_and_worktrees_share_one_cache() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    let published = fixture.revision();
    fs::write(fixture.root.join("NOTES"), "unpublished\n").unwrap();
    fixture.commit();
    fixture.reset_local();
    let restored = log(&checked(&mut fixture.cli("get")));
    assert!(
        restored.contains(&format!("restoring {published}, 1 commits behind HEAD")),
        "{restored}"
    );
    let worktree = fixture.temporary.path().join("worktree");
    checked(
        Command::new("git")
            .current_dir(&fixture.root)
            .args(["worktree", "add", "-q", "--detach"])
            .arg(&worktree)
            .arg("HEAD"),
    );
    // The second checkout installs nothing: the host already holds this root.
    let reads = fixture.server.reads.lock().unwrap().len();
    let second = log(&checked(
        fixture
            .cli("get")
            .current_dir(&worktree)
            .arg("--root")
            .arg(&worktree),
    ));
    assert!(second.contains("0 changed entries"), "{second}");
    let built = log(&checked(
        fixture
            .lake()
            .current_dir(&worktree)
            .args(["build", "--wfail", "Demo"]),
    ));
    assert!(
        !built.contains("Built Demo"),
        "rebuilt in a worktree: {built}"
    );
    // Pointers and the lookup of a build manifest, which this commit lacks.
    assert!(
        fixture.server.reads.lock().unwrap()[reads..]
            .iter()
            .all(|path| path.contains("/rev/") || path.contains("/builds/"))
    );
}

#[test]
fn unsuccessful_or_stale_receipts_cannot_publish() {
    let fixture = Fixture::new();
    fixture.build();
    let mapping = fixture.record("packages/demo.jsonl");
    let original = fs::read(&mapping).unwrap();
    fs::write(
        &mapping,
        [original.as_slice(), b"[\"0000000000000000\",null]\n"].concat(),
    )
    .unwrap();
    assert!(!fixture.cli("put").status().unwrap().success());
    fs::write(&mapping, original).unwrap();
    assert!(fixture.server.writes.lock().unwrap().is_empty());
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic theorem impossible : False := by trivial\n",
    )
    .unwrap();
    fixture.commit();
    assert!(!fixture.cli("build").status().unwrap().success());
    assert!(!fixture.record("success.json").exists());
    // What did build is shared by input hash; nothing is keyed by the commit.
    checked(fixture.cli("put").arg("--seed"));
    assert!(
        fixture
            .server
            .writes
            .lock()
            .unwrap()
            .iter()
            .all(|key| !key.contains("/rev/"))
    );
}

#[test]
fn a_receipt_of_another_tree_leaves_put_its_outputs() {
    let fixture = Fixture::new();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    let pointers = |fixture: &Fixture| {
        fixture
            .server
            .writes
            .lock()
            .unwrap()
            .iter()
            .filter(|key| key.contains("/rev/"))
            .count()
    };
    let before = pointers(&fixture);
    // A reused checkout's next session builds with Lake alone, no restore,
    // and its tree no longer matches the recorded build.
    fs::write(fixture.root.join("SCRATCH"), "a session's file\n").unwrap();
    checked(fixture.lake().args(["build", "Demo"]));
    let published = log(&checked(&mut fixture.cli("put")));
    assert!(published.contains("publishing outputs only"), "{published}");
    assert_eq!(pointers(&fixture), before);
    // So does a later revision.
    fs::remove_file(fixture.root.join("SCRATCH")).unwrap();
    fs::write(fixture.root.join("NOTES"), "a later commit\n").unwrap();
    fixture.commit();
    let published = log(&checked(&mut fixture.cli("put")));
    assert!(published.contains("of another revision"), "{published}");
    assert_eq!(pointers(&fixture), before);
}

#[test]
fn a_put_after_a_plain_lake_build_publishes_only_what_it_built() {
    let fixture = Fixture::new();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    // A session's later builds run Lake alone, which marks nothing.
    checked(fixture.lake().args(["build", "Demo"]));
    let writes = fixture.server.writes.lock().unwrap().len();
    let again = log(&checked(&mut fixture.cli("put")));
    assert!(again.contains("published 0 of the 0 outputs"), "{again}");
    let written = fixture.server.writes.lock().unwrap()[writes..].to_vec();
    assert!(
        written.iter().all(|key| !key.contains("/out/")),
        "{written:?}"
    );
    fs::write(
        fixture.root.join("Demo/B.lean"),
        "module\npublic theorem b (n : Nat) : 0 + n = n := by omega\n",
    )
    .unwrap();
    checked(fixture.lake().args(["build", "Demo"]));
    let published = log(&checked(&mut fixture.cli("put")));
    assert!(
        published.contains("published 2 of the 2 outputs"),
        "{published}"
    );
}

#[test]
fn a_put_publishes_none_of_what_another_checkout_on_the_host_built() {
    let one = Fixture::new();
    one.build();
    checked(one.cli("put").arg("--seed"));
    let other = Fixture::beside(&one);
    fs::write(
        other.root.join("Demo/A.lean"),
        "module\npublic theorem a' (n : Nat) : n * 1 = n := by simp\n",
    )
    .unwrap();
    other.commit();
    // This checkout's next session restores while the other one builds.
    checked(&mut one.cli("get"));
    other.build();
    let writes = one.server.writes.lock().unwrap().len();
    let again = log(&checked(&mut one.cli("put")));
    assert!(
        again.contains("nothing built since the last put"),
        "{again}"
    );
    let written = one.server.writes.lock().unwrap()[writes..].to_vec();
    assert!(written.is_empty(), "{written:?}");
}

#[test]
fn a_put_after_a_failed_one_and_a_restore_still_publishes_the_build() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.server.deny.store(true, Ordering::SeqCst);
    let failed = fixture.cli("put").output().unwrap();
    fixture.server.deny.store(false, Ordering::SeqCst);
    assert!(!failed.status.success(), "{}", log(&failed));
    checked(&mut fixture.cli("get"));
    let writes = fixture.server.writes.lock().unwrap().len();
    let published = log(&checked(&mut fixture.cli("put")));
    assert!(published.contains("published outputs only"), "{published}");
    let written = fixture.server.writes.lock().unwrap()[writes..].to_vec();
    assert!(
        written.iter().any(|key| key.contains("/out/")),
        "{written:?}"
    );
}

#[test]
fn a_restore_forgets_an_earlier_builds_receipt() {
    let fixture = Fixture::new();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    assert!(fixture.record("success.json").exists());
    // A later session restores this checkout and changes its tree, as a
    // prove worker's sessions do; its `put` still publishes what it built.
    checked(fixture.cli("get").args(["--", "Demo"]));
    assert!(!fixture.record("success.json").exists());
    fs::write(fixture.root.join("SCRATCH"), "a session's file\n").unwrap();
    checked(&mut fixture.cli("put"));
}

#[test]
fn lean_reads_restored_dependency_oleans_from_their_build_folders() {
    let fixture = Fixture::new();
    let dependency = fixture.root.join("Dep");
    fs::create_dir(&dependency).unwrap();
    fs::write(
        dependency.join("lakefile.toml"),
        "name = \"dep\"\n[[lean_lib]]\nname = \"Good\"\n",
    )
    .unwrap();
    fs::write(
        dependency.join("Good.lean"),
        "module\npublic theorem good : True := trivial\n",
    )
    .unwrap();
    let config = fixture.root.join("lakefile.toml");
    fs::write(
        &config,
        format!(
            "{}\n[[require]]\nname = \"dep\"\npath = \"Dep\"\n",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import Good\npublic theorem fromDependency : True := good\n",
    )
    .unwrap();
    checked(fixture.lake().arg("update"));
    fixture.commit();
    fixture.build();
    fixture.publish();
    fixture.reset_local();
    for directory in [
        dependency.join(".lake/build"),
        fixture.root.join(".lake/build"),
    ] {
        if directory.exists() {
            fs::remove_dir_all(directory).unwrap();
        }
    }
    let check = "import Good\n#check good\n";
    // `lake env lean` runs `lean` on the packages' `.lake/build` folders, as
    // evidence scripts and checkers do, without Lake resolving the cache.
    let lean_reads = |root: &Path| {
        fs::write(root.join("Check.lean"), check).unwrap();
        checked(
            fixture
                .lake()
                .current_dir(root)
                .env_remove("LAKE_RESTORE_ARTIFACTS")
                .args(["env", "lean", "Check.lean"]),
        );
    };
    // Fresh: the restore's own build links every dependency output.
    checked(fixture.cli("get").args(["--", "Demo"]));
    assert!(dependency.join(".lake/build/lib/lean/Good.olean").is_file());
    lean_reads(&fixture.root);
    // Warm: a second worktree on the same host.
    let worktree = fixture.temporary.path().join("worktree");
    checked(
        Command::new("git")
            .current_dir(&fixture.root)
            .args(["worktree", "add", "-q", "--detach"])
            .arg(&worktree)
            .arg("HEAD"),
    );
    checked(
        fixture
            .cli("get")
            .current_dir(&worktree)
            .arg("--root")
            .arg(&worktree)
            .args(["--", "Demo"]),
    );
    assert!(
        worktree
            .join("Dep/.lake/build/lib/lean/Good.olean")
            .is_file()
    );
    lean_reads(&worktree);
}

#[test]
fn dependencies_are_recorded_for_the_build_targets_closure_only() {
    // A hyphenated name, which Lake quotes as `«path-dep»` in its manifest.
    let fixture = Fixture::new();
    let dependency = fixture.root.join("Dep");
    fs::create_dir(&dependency).unwrap();
    fs::write(
        dependency.join("lakefile.toml"),
        "name = \"path-dep\"\ndefaultTargets = [\"Unused\"]\n[[lean_lib]]\nname = \"Good\"\n[[lean_lib]]\nname = \"Unused\"\n",
    )
    .unwrap();
    fs::write(
        dependency.join("Good.lean"),
        "module\npublic theorem good : True := trivial\n",
    )
    .unwrap();
    fs::write(
        dependency.join("Unused.lean"),
        "module\npublic theorem impossible : False := by trivial\n",
    )
    .unwrap();
    let config = fixture.root.join("lakefile.toml");
    fs::write(
        &config,
        format!(
            "{}\n[[require]]\nname = \"path-dep\"\npath = \"Dep\"\n",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    checked(fixture.lake().arg("update"));
    fixture.commit();

    // No import needs this package yet; an empty snapshot is not published.
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    let pointers = || {
        fixture
            .server
            .writes
            .lock()
            .unwrap()
            .iter()
            .filter(|key| key.contains("/rev/"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(pointers().iter().all(|key| !key.ends_with("/path-dep")));

    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import Good\npublic theorem fromDependency : True := good\n",
    )
    .unwrap();
    fixture.commit();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    assert!(pointers().iter().any(|key| key.ends_with("/path-dep")));
    assert!(
        !dependency
            .join(".lake/build/lib/lean/Unused.olean")
            .exists()
    );

    // Importing the invalid proof must fail even after a successful snapshot.
    let writes = fixture.server.writes.lock().unwrap().len();
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import Unused\n",
    )
    .unwrap();
    fixture.commit();
    assert!(!fixture.cli("build").output().unwrap().status.success());
    checked(fixture.cli("put").arg("--seed"));
    assert!(
        fixture.server.writes.lock().unwrap()[writes..]
            .iter()
            .all(|key| !key.contains("/rev/"))
    );
}

#[test]
fn transfer_failure_never_publishes_a_pointer() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.server.deny.store(true, Ordering::SeqCst);
    assert!(!fixture.cli("put").status().unwrap().success());
    assert!(
        fixture
            .server
            .writes
            .lock()
            .unwrap()
            .iter()
            .all(|s| !s.contains("/rev/"))
    );
    fixture.server.deny.store(false, Ordering::SeqCst);
    fixture.publish();
}

#[test]
fn unsafe_download_urls_are_rejected_before_network_io() {
    let fixture = Fixture::new();
    for url in [
        "https://covalence-lake.invalid/r/test/../other",
        "https://covalence-lake.invalid/r/test/%2e%2e/escape",
        "https://covalence-lake.invalid/a/test/0000000000000000.art.tmp",
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cov-lake-cache"));
        fixture.env(&mut cmd);
        let output = cmd
            .env("COVALENCE_LAKE_SCOPE", "test")
            .args(["-s", "-L", "-w", "%{stderr}%{json}\n", "--retry", "3", url])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("test-secret"));
    }
    assert!(fixture.server.writes.lock().unwrap().is_empty());
}

#[test]
fn other_services_reach_curl_without_cache_credentials() {
    let fixture = Fixture::new();
    let bin = fixture.temporary.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let seen = fixture.temporary.path().join("curl-call");
    let curl = bin.join("curl");
    fs::write(
        &curl,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nenv >> '{}'\nexit 7\n",
            seen.display(),
            seen.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&curl, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let url = "https://dependency.example/a0/scope/0000000000000001.art";
    let args = ["-s", "-S", "-f", "-o", "/tmp/unused.olean", "-L", url];
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cov-lake-cache"));
    fixture.env(&mut cmd);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let output = cmd
        .env("PATH", path)
        .env("COVALENCE_LAKE_SCOPE", "test")
        .args(args)
        .output()
        .unwrap();
    // curl's own status reaches Lake, which then falls back to building.
    assert_eq!(output.status.code(), Some(7));
    let call = fs::read_to_string(&seen).unwrap();
    assert!(call.starts_with(&format!("{}\n", args.join("\n"))));
    assert!(!call.contains("test-secret"));
    assert!(fixture.server.reads.lock().unwrap().is_empty());
}

#[test]
fn target_restore_fetches_only_the_target_closure_and_then_works_offline() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    let artifacts = |from: usize| {
        fixture.server.reads.lock().unwrap()[from..]
            .iter()
            .filter(|path| path.contains("/cas/"))
            .count()
    };
    let log = |output: Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    fixture.reset_local();
    let start = fixture.server.reads.lock().unwrap().len();
    checked(&mut fixture.cli("get"));
    let everything = artifacts(start);
    fixture.reset_local();
    let start = fixture.server.reads.lock().unwrap().len();
    let restored = log(checked(fixture.cli("get").args(["--", "Demo.A"])));
    assert!(!restored.contains("Built Demo.A"), "rebuilt: {restored}");
    let fetched = artifacts(start);
    assert!(
        0 < fetched && fetched < everything,
        "{fetched} of {everything}"
    );
    let built = fixture.root.join(".lake/build/lib/lean/Demo");
    assert!(built.join("A.olean").exists());
    assert!(!built.join("B.olean").exists());
    // A second targeted restore installs no mappings again.
    let again = log(checked(fixture.cli("get").args(["--", "Demo.A"])));
    assert!(again.contains("demo: 0 changed entries"), "{again}");
    // Once local, a build needs no remote requests.
    let start = fixture.server.reads.lock().unwrap().len();
    let warm = log(checked(fixture.lake().args(["build", "--wfail", "Demo.A"])));
    assert!(!warm.contains("Built Demo.A"), "rebuilt: {warm}");
    assert_eq!(fixture.server.reads.lock().unwrap().len(), start);
    let path = fixture.root.join("Demo/A.lean");
    fs::write(
        &path,
        "module\npublic theorem a (n : Nat) : n + 0 = n := Nat.add_zero n\n",
    )
    .unwrap();
    let edited = log(checked(fixture.lake().args(["build", "--wfail", "Demo.A"])));
    assert!(edited.contains("Built Demo.A"), "{edited}");
    assert_eq!(fixture.server.reads.lock().unwrap().len(), start);
}

#[test]
fn cache_options_require_the_corresponding_operation() {
    let fixture = Fixture::new();
    fixture.build();
    for (action, args, flag) in [
        ("get", &[][..], "--defer-seed-up-to"),
        ("put", &["--seed"], "--defer-seed-up-to"),
        ("put", &[], "--seed-level"),
        ("get", &["--seed"], "--seed-level"),
        ("put", &["--outputs-only"], "--head-workers"),
        ("get", &[], "--head-workers"),
    ] {
        let output = fixture
            .cli(action)
            .args(args)
            .args([flag, "3"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", log(&output));
        assert!(log(&output).contains(flag), "{}", log(&output));
    }
    assert!(fixture.server.writes.lock().unwrap().is_empty());
}

#[test]
fn a_small_module_closure_defers_the_seed_until_a_broad_restore() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    let expected = oleans(&fixture.root);
    fixture.reset_local();
    let start = fixture.server.reads.lock().unwrap().len();
    let narrow = ["--seed", "--defer-seed-up-to", "1", "--", "+Demo.A"];
    let restored = log(&checked(fixture.cli("get").args(narrow)));
    assert!(restored.contains("deferring seed"), "{restored}");
    assert!(!restored.contains("Built Demo"), "{restored}");
    let reads = fixture.server.reads.lock().unwrap()[start..].to_vec();
    assert!(reads.iter().any(|key| key.contains("/cas/sha2-256/")));
    assert!(!reads.iter().any(|key| key.ends_with(".tar.zst")));
    assert_restored(&fixture, &expected[..3]);
    assert!(
        !fixture
            .root
            .join(".lake/build/lib/lean/Demo/B.trace")
            .exists()
    );
    // Even a caller without the option can still seed this host once.
    let broad = log(&checked(fixture.cli("get").args(["--seed", "--", "Demo"])));
    assert!(broad.contains("Lake cache: seeded"), "{broad}");
    assert!(!broad.contains("Built Demo"), "{broad}");
    assert_restored(&fixture, &expected);
    let warm = log(&checked(fixture.cli("get").args(narrow)));
    assert!(!warm.contains("Lake cache: seeded"), "{warm}");
    assert!(!warm.contains("deferring seed"), "{warm}");
}

#[test]
fn deferring_the_seed_still_checks_the_proof_and_the_size_limit() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    fixture.reset_local();
    let options = ["--seed", "--defer-seed-up-to", "1", "--"];
    let broad = log(&checked(fixture.cli("get").args(options).arg("+Demo")));
    assert!(broad.contains("Lake cache: seeded"), "{broad}");
    fixture.reset_local();
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic theorem bad : False := True.intro\n",
    )
    .unwrap();
    let bad = fixture
        .cli("get")
        .args(options)
        .arg("+Demo.A")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let text = log(&bad);
    assert!(
        text.contains("deferring seed") && text.contains("False"),
        "{text}"
    );
}

#[test]
fn a_deferred_seed_never_masks_a_corrupt_artifact() {
    let fixture = Fixture::new();
    fixture.build();
    fixture.publish();
    let trace: Value = serde_json::from_slice(
        &fs::read(fixture.root.join(".lake/build/lib/lean/Demo/A.trace")).unwrap(),
    )
    .unwrap();
    let name = trace["outputs"]["i"].as_str().unwrap();
    let object = fixture.pool_object(&fixture.cache.join("artifacts").join(name));
    let mut bytes = zstd::decode_all(fs::read(&object).unwrap().as_slice()).unwrap();
    bytes[0] ^= 1;
    fs::write(object, zstd::encode_all(bytes.as_slice(), 1).unwrap()).unwrap();
    fixture.reset_local();
    let args = ["--seed", "--defer-seed-up-to", "1", "--", "+Demo.A"];
    let output = fixture.cli("get").args(args).output().unwrap();
    assert!(!output.status.success(), "{}", log(&output));
    assert!(log(&output).contains("deferring seed"), "{}", log(&output));
    assert!(!fixture.cache.join("artifacts").join(name).exists());
    // No matching revision: the original seed is still usable, not a
    // substitute for validating the corrupt object in the request above.
    let shallow = log(&checked(
        fixture
            .cli("get")
            .env("COVALENCE_LAKE_COMMITS", "1".repeat(40))
            .args(args),
    ));
    assert!(shallow.contains("Lake cache: seeded"), "{shallow}");
}

#[test]
fn a_seeded_fresh_host_fetches_no_artifacts_and_unpacks_nothing() {
    let fixture = Fixture::new();
    fixture.build();
    checked(
        fixture
            .cli("put")
            .args(["--seed", "--seed-level", "-1", "--head-workers", "1"]),
    );
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.record("publication.json")).unwrap()).unwrap();
    assert!(report["seed"]["files"].as_u64().unwrap() > 0, "{report}");
    fixture.reset_local();
    let start = fixture.server.reads.lock().unwrap().len();
    let restored = log(&checked(fixture.cli("get").args(["--seed", "--", "Demo"])));
    assert!(restored.contains("Lake cache: seeded"), "{restored}");
    assert!(!restored.contains("Built Demo"), "rebuilt: {restored}");
    let reads = fixture.server.reads.lock().unwrap()[start..].to_vec();
    assert!(
        reads.iter().all(|path| !path.contains("/cas/sha2-256/")),
        "{reads:?}"
    );
    // The seed's outputs name unpacked files, so Lake needs no archives.
    let archives = fs::read_dir(fixture.temporary.path().join("cache/artifacts"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".ltar")
        })
        .count();
    assert_eq!(archives, 0);
    // A warm host already holds the mappings and takes no seed.
    let again = log(&checked(fixture.cli("get").args(["--seed", "--", "Demo"])));
    assert!(!again.contains("Lake cache: seeded"), "{again}");
}

#[test]
fn a_targeted_get_can_seed_once_without_a_matching_revision_map() {
    let fixture = Fixture::new();
    fixture.build();
    let scope = fixture.scope();
    fixture.publish();
    fixture.reset_local();
    // A shallow checkout knows no published ancestor. Change B so that
    // neither a build manifest nor the seed can satisfy the whole build.
    fs::write(
        fixture.root.join("Demo/B.lean"),
        "module\npublic theorem b (n : Nat) : 0 + n = n := Nat.zero_add n\n",
    )
    .unwrap();
    let get = || {
        let mut cmd = fixture.cli("get");
        cmd.env("COVALENCE_LAKE_COMMITS", "1".repeat(40))
            .arg("--seed");
        cmd
    };
    let start = fixture.server.reads.lock().unwrap().len();
    checked(&mut get());
    assert!(
        fixture.server.reads.lock().unwrap()[start..]
            .iter()
            .all(|key| !key.contains("/seed/"))
    );
    let first = log(&checked(get().args(["--", "Demo"])));
    assert!(first.contains("no published build"), "{first}");
    assert!(first.contains("Lake cache: seeded"), "{first}");
    assert!(!first.contains("Built Demo.A"), "{first}");
    assert!(first.contains("Built Demo.B"), "{first}");
    let mapped = fixture
        .cache
        .join("covalence/mapped")
        .join(scope)
        .join("demo");
    assert!(!mapped.exists());
    let start = fixture.server.reads.lock().unwrap().len();
    checked(get().args(["--", "Demo"]));
    assert!(
        fixture.server.reads.lock().unwrap()[start..]
            .iter()
            .all(|key| !key.contains("/seed/"))
    );
    // A real map later becomes reachable. The seed is not a diff base.
    checked(fixture.cli("get").args(["--", "Demo"]));
    assert!(mapped.is_file());
}

/// Publish two workspaces, then seed the host from the other one.
fn install_other_workspace(fixture: &Fixture) -> (PathBuf, String) {
    checked(fixture.cli_for("build", "t/q").args(["--", "Demo"]));
    checked(fixture.cli_for("put", "t/q").arg("--seed"));
    let revision = fixture.revision();
    // Publish a fork with the same package, sharing A but not B.
    fs::write(
        fixture.root.join("Demo/B.lean"),
        "module\npublic theorem b (n : Nat) : 0 + n = n := Nat.zero_add n\n",
    )
    .unwrap();
    fixture.commit();
    fixture.build();
    let scope = fixture.scope();
    fixture.publish();
    fixture.reset_local();
    fs::write(
        fixture.root.join("new.txt"),
        "avoid the exact-tree shortcut",
    )
    .unwrap();
    checked(
        fixture
            .cli_for("get", "t/q")
            .env("COVALENCE_LAKE_COMMITS", &revision)
            .arg("--seed"),
    );
    let mapped = fixture
        .cache
        .join("covalence/mapped")
        .join(scope)
        .join("demo");
    (mapped, revision)
}

#[test]
fn a_matching_revision_can_seed_over_another_workspaces_map() {
    let fixture = Fixture::new();
    let (mapped, other) = install_other_workspace(&fixture);
    let original = fs::read(&mapped).unwrap();
    let start = fixture.server.reads.lock().unwrap().len();
    let broad = ["--seed", "--", "Demo"];
    let first = log(&checked(fixture.cli("get").args(broad)));
    assert!(first.contains("Lake cache: seeded"), "{first}");
    assert!(!first.contains("Built Demo"), "{first}");
    assert_ne!(fs::read(mapped).unwrap(), original);
    assert!(
        fixture.server.reads.lock().unwrap()[start..]
            .iter()
            .all(|key| !key.contains("/cas/sha2-256/"))
    );
    // Switching the shared map back and forth should not reseed either workspace.
    let start = fixture.server.reads.lock().unwrap().len();
    checked(
        fixture
            .cli_for("get", "t/q")
            .env("COVALENCE_LAKE_COMMITS", other)
            .args(broad),
    );
    checked(fixture.cli("get").args(broad));
    assert!(
        fixture.server.reads.lock().unwrap()[start..]
            .iter()
            .all(|key| !key.contains("/seed/"))
    );
}

#[test]
fn another_workspaces_map_does_not_suppress_a_targeted_seed() {
    let fixture = Fixture::new();
    let (mapped, _) = install_other_workspace(&fixture);
    let original = fs::read(&mapped).unwrap();
    // Make the shared record distinguishable without changing its meaning.
    let modules: Value =
        serde_json::from_slice(&fs::read(fixture.record("modules/demo.json")).unwrap()).unwrap();
    let input = modules["modules"]["Demo.A"].as_str().unwrap();
    let shared = fixture.cache.join(format!("outputs/demo/{input}.json"));
    let mut incumbent = fs::read(&shared).unwrap();
    incumbent.push(b'\n');
    fs::write(&shared, &incumbent).unwrap();
    let shallow = |mut cmd: Command| {
        log(&checked(
            cmd.env("COVALENCE_LAKE_COMMITS", "1".repeat(40))
                .args(["--seed", "--", "Demo"]),
        ))
    };
    let start = fixture.server.reads.lock().unwrap().len();
    let first = shallow(fixture.cli("get"));
    assert!(first.contains("no published build"), "{first}");
    assert!(first.contains("Lake cache: seeded"), "{first}");
    assert!(!first.contains("Built Demo"), "{first}");
    assert!(
        fixture.server.reads.lock().unwrap()[start..]
            .iter()
            .all(|key| !key.contains("/out/") && !key.contains("/cas/sha2-256/"))
    );
    assert_eq!(fs::read(mapped).unwrap(), original);
    assert_eq!(fs::read(shared).unwrap(), incumbent);
    // Both workspaces are now warm, even with no map in the search window.
    let start = fixture.server.reads.lock().unwrap().len();
    shallow(fixture.cli("get"));
    shallow(fixture.cli_for("get", "t/q"));
    assert!(
        fixture.server.reads.lock().unwrap()[start..]
            .iter()
            .all(|key| !key.contains("/seed/"))
    );
}

#[test]
fn a_failed_seed_with_no_matching_map_can_be_retried() {
    let fixture = Fixture::new();
    fixture.build();
    let scope = fixture.scope();
    fixture.publish();
    fixture.reset_local();
    let chunk = fixture
        .temporary
        .path()
        .join("s3/bucket/lake")
        .join(scope)
        .join("seed/t/p/a/0.tar.zst");
    let saved = fs::read(&chunk).unwrap();
    fs::write(&chunk, vec![0; saved.len()]).unwrap();
    let get = || {
        log(&checked(
            fixture
                .cli("get")
                .env("COVALENCE_LAKE_COMMITS", "1".repeat(40))
                .args(["--seed", "--", "Demo"]),
        ))
    };
    // Avoid the exact-tree shortcut, including on the second attempt.
    fs::write(fixture.root.join("new.txt"), "dirty").unwrap();
    let failed = get();
    assert!(failed.contains("restoring without the seed"), "{failed}");
    assert!(!failed.contains("Lake cache: seeded"), "{failed}");
    fs::write(chunk, saved).unwrap();
    let retried = get();
    assert!(retried.contains("Lake cache: seeded"), "{retried}");
}

fn concurrent_gets(fixture: &Fixture, args: &[&str]) -> Vec<Output> {
    // Four checkouts of this commit on one fresh host restore at once.
    let checkouts = (0..4)
        .map(|index| {
            let copy = fixture.temporary.path().join(format!("checkout-{index}"));
            checked(Command::new("cp").arg("-a").arg(&fixture.root).arg(&copy));
            copy
        })
        .collect::<Vec<_>>();
    let runs = checkouts
        .iter()
        .map(|copy| {
            fixture
                .cli("get")
                .args(args)
                .current_dir(copy)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect::<Vec<_>>();
    runs.into_iter()
        .map(|run| {
            let output = run.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", log(&output));
            output
        })
        .collect()
}

#[test]
fn concurrent_seeded_restores_on_one_host_seed_once() {
    let fixture = Fixture::new();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    fixture.reset_local();
    let logs = concurrent_gets(&fixture, &["--seed", "--", "Demo"])
        .iter()
        .map(log)
        .collect::<Vec<_>>();
    let seeded = logs
        .iter()
        .filter(|log| log.contains("Lake cache: seeded"))
        .count();
    assert_eq!(seeded, 1, "{logs:#?}");
    for log in &logs {
        assert!(!log.contains("Built Demo"), "rebuilt: {log}");
    }
}

#[cfg(unix)]
#[test]
fn manifest_reuses_the_version_but_build_rechecks_it() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let lake = fixture.temporary.path().join("lake");
    let probes = fixture.temporary.path().join("versions");
    fs::write(
        &lake,
        r#"#!/bin/sh
if [ "$5" = --version ]; then
    if [ -n "$CHANGE_VERSION" ] && [ -s "$PROBES" ]; then
        echo 'another Lean version'
        exit 0
    fi
    echo version >> "$PROBES"
fi
exec "$REAL_LAKE" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&lake, fs::Permissions::from_mode(0o755)).unwrap();
    let cli = |action: &str, change: &str| {
        let mut cmd = fixture.cli(action);
        cmd.env("LAKE", &lake)
            .env("REAL_LAKE", path_toolchain().join("bin/lake"))
            .env("PROBES", &probes)
            .env("CHANGE_VERSION", change);
        cmd
    };
    checked(cli("build", "").args(["--", "Demo"]));
    assert!(fixture.record("build.json").is_file());
    assert_eq!(fs::read_to_string(&probes).unwrap(), "version\nversion\n");

    checked(&mut cli("put", ""));

    fs::remove_file(&probes).unwrap();
    let changed = cli("build", "yes").args(["--", "Demo"]).output().unwrap();
    assert!(!changed.status.success());
    assert!(log(&changed).contains("build identity changed"));
    assert!(!fixture.record("success.json").exists());
    assert!(!fixture.record("build.json").exists());

    // A restore of the published tree needs one version for both the
    // pool scope and the manifest.
    fs::remove_dir_all(fixture.root.join(".lake/build")).unwrap();
    fs::remove_file(&probes).unwrap();
    let restored = log(&checked(cli("get", "").args(["--", "Demo"])));
    assert!(restored.contains("without Lake"), "{restored}");
    assert_eq!(fs::read_to_string(&probes).unwrap(), "version\n");
}

#[test]
fn toolchain_identity_is_checked_and_missing_pointers_are_misses() {
    let fixture = Fixture::new();
    let miss = log(&checked(&mut fixture.cli("get")));
    assert!(miss.contains("no published build"), "{miss}");
    fixture.build();
    let path = fixture.record("success.json");
    let mut receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    receipt["identity"]["scope"] = Value::String("other-platform/other-toolchain".into());
    fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    assert!(!fixture.cli("put").status().unwrap().success());
    assert!(fixture.server.writes.lock().unwrap().is_empty());
}

#[test]
fn one_targeted_get_serves_every_package_of_the_workspace() {
    // A hyphenated name, which Lake quotes as `«git-dep»` in its manifest.
    let fixture = Fixture::new();
    let dependency = fixture.temporary.path().join("dep");
    fs::create_dir(&dependency).unwrap();
    fs::write(
        dependency.join("lakefile.toml"),
        "name = \"git-dep\"\ndefaultTargets = [\"Good\"]\n[[lean_lib]]\nname = \"Good\"\n[[lean_lib]]\nname = \"Better\"\n",
    )
    .unwrap();
    fs::write(
        dependency.join("Good.lean"),
        "module\npublic theorem good : True := trivial\n",
    )
    .unwrap();
    fs::write(
        dependency.join("Better.lean"),
        "module\npublic theorem better : True := trivial\n",
    )
    .unwrap();
    fs::write(dependency.join(".gitignore"), ".lake/\n").unwrap();
    let git = |directory: &Path, args: &[&str]| {
        checked(
            Command::new("git")
                .current_dir(directory)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args),
        )
    };
    git(&dependency, &["init", "-q"]);
    git(&dependency, &["add", "."]);
    git(
        &dependency,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "dep"],
    );
    let config = fixture.root.join("lakefile.toml");
    fs::write(
        &config,
        format!(
            "{}\n[[require]]\nname = \"git-dep\"\ngit = \"{}\"\nrev = \"HEAD\"\n",
            fs::read_to_string(&config).unwrap(),
            dependency.display()
        ),
    )
    .unwrap();
    checked(fixture.lake().arg("update"));
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import Good\npublic theorem a : True := good\n",
    )
    .unwrap();
    fixture.commit();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    let dep_entries = || {
        let report: Value =
            serde_json::from_slice(&fs::read(fixture.record("publication.json")).unwrap()).unwrap();
        report["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|package| package["package"] == "git-dep")
            .map(|package| package["entries"].as_u64().unwrap())
    };
    let first = dep_entries().expect("first publication records the dependency");
    // A second closure of the same pin adds to the pool's map.
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import Good\npublic import Better\npublic theorem a : True := good\n",
    )
    .unwrap();
    fixture.commit();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    assert!(
        fixture
            .server
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|key| key.contains("/rev/") && key.ends_with("/git-dep"))
    );
    assert!(
        dep_entries().unwrap() > first,
        "the union lost the first closure"
    );
    fixture.reset_local();
    let packaged = fixture.root.join(".lake/packages/git-dep/.lake/build");
    if packaged.exists() {
        fs::remove_dir_all(&packaged).unwrap();
    }
    let restored = log(&checked(fixture.cli("get").args(["--", "Demo"])));
    assert!(restored.contains("Lake cache: git-dep: "), "{restored}");
    assert!(
        !restored.contains("Built Good"),
        "rebuilt the dependency: {restored}"
    );
    assert!(
        !restored.contains("Built Demo"),
        "rebuilt the root: {restored}"
    );
}

#[test]
fn native_objects_of_platform_independent_dependencies_are_published() {
    // Lake's `-o` drops platform-dependent outputs of such packages, as it
    // does for Mathlib and Aesop.
    let fixture = Fixture::new();
    let dependency = fixture.root.join("Dep");
    fs::create_dir(&dependency).unwrap();
    fs::write(
        dependency.join("lakefile.toml"),
        "name = \"dep\"\nplatformIndependent = true\n[[lean_lib]]\nname = \"Good\"\n",
    )
    .unwrap();
    fs::write(dependency.join("Good.lean"), "def good : Nat := 42\n").unwrap();
    fs::write(
        fixture.root.join("Main.lean"),
        "import Good\ndef main : IO Unit := IO.println good\n",
    )
    .unwrap();
    let config = fixture.root.join("lakefile.toml");
    fs::write(
        &config,
        format!(
            "{}\n[[lean_exe]]\nname = \"demo-exe\"\nroot = \"Main\"\n[[require]]\nname = \"dep\"\npath = \"Dep\"\n",
            fs::read_to_string(&config).unwrap()
        ),
    )
    .unwrap();
    checked(fixture.lake().arg("update"));
    fixture.commit();
    checked(fixture.cli("build").args(["--", "demo-exe"]));
    let recorded = fs::read_to_string(fixture.record("packages/dep.jsonl")).unwrap();
    assert!(recorded.contains(".o\"]"), "{recorded}");
    checked(fixture.cli("put").arg("--seed"));
    fixture.reset_local();
    let packaged = dependency.join(".lake/build");
    if packaged.exists() {
        fs::remove_dir_all(&packaged).unwrap();
    }
    let restored = log(&checked(fixture.cli("get").args(["--", "demo-exe"])));
    assert!(
        !restored.contains("Built Good:c.o"),
        "compiled the dependency's object: {restored}"
    );
}

#[test]
fn an_older_checkout_seeds_from_a_later_commit_and_takes_the_rest_from_the_pool() {
    let fixture = Fixture::new();
    let old = fixture.revision();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    // Two later publishes take both seed slots.
    for proof in ["Nat.zero_add n", "by omega"] {
        fs::write(
            fixture.root.join("Demo/B.lean"),
            format!("module\npublic theorem b (n : Nat) : 0 + n = n := {proof}\n"),
        )
        .unwrap();
        fixture.commit();
        fixture.build();
        checked(fixture.cli("put").arg("--seed"));
    }
    let newest = fixture.revision();
    checked(
        Command::new("git")
            .current_dir(&fixture.root)
            .args(["checkout", "-q", "--detach", &old]),
    );
    fixture.reset_local();
    let restored = log(&checked(fixture.cli("get").args(["--seed", "--", "Demo"])));
    assert!(
        restored.contains(&format!(
            "no seed for {old}; seeding from {newest} (not an ancestor)"
        )),
        "{restored}"
    );
    assert!(restored.contains("Lake cache: seeded"), "{restored}");
    assert!(!restored.contains("Built Demo"), "rebuilt: {restored}");
}

#[test]
fn module_traces_name_the_recorded_inputs_and_targeted_restores_prefetch_them() {
    let fixture = Fixture::new();
    fixture.build();
    // The input hash in each module's trace is the one Lake's `-o` records,
    // which the module index relies on.
    let recorded = fs::read_to_string(fixture.record("packages/demo.jsonl")).unwrap();
    let trace: Value = serde_json::from_slice(
        &fs::read(fixture.root.join(".lake/build/lib/lean/Demo/A.trace")).unwrap(),
    )
    .unwrap();
    let input = trace["depHash"].as_str().unwrap();
    assert!(
        recorded.contains(&format!("[\"{input}\",")),
        "{input} not in {recorded}"
    );
    let index: Value =
        serde_json::from_slice(&fs::read(fixture.record("modules/demo.json")).unwrap()).unwrap();
    assert_eq!(index["modules"]["Demo.A"], input);
    checked(fixture.cli("put").arg("--seed"));
    assert!(
        fixture
            .server
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|key| key.contains("/modules/") && key.ends_with("/demo"))
    );
    fixture.reset_local();
    let restored = log(&checked(fixture.cli("get").args(["--", "Demo.A"])));
    assert!(
        restored.contains("prefetching 1 of the 1 workspace modules"),
        "{restored}"
    );
    assert!(!restored.contains("Built Demo.A"), "rebuilt: {restored}");
    assert!(
        !restored.contains("Unpacked Demo.A"),
        "unpacked: {restored}"
    );
    // This host installed that base: another restore has nothing to place.
    let again = log(&checked(fixture.cli("get").args(["--", "Demo.A"])));
    assert!(!again.contains("prefetching"), "{again}");
    assert!(!again.contains("Built Demo.A"), "rebuilt: {again}");
}

#[test]
fn recording_after_a_seeded_restore_packs_no_archive() {
    let fixture = Fixture::new();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    let published = fs::read_to_string(fixture.record("packages/demo.jsonl")).unwrap();
    assert!(!published.contains(".ltar"), "{published}");
    fixture.reset_local();
    checked(fixture.cli("get").args(["--seed", "--", "Demo"]));
    // A new tree, so the build records instead of placing the published one.
    fs::write(fixture.root.join("NOTES"), "outside every target\n").unwrap();
    fixture.commit();
    // The seed holds unpacked files only, and the recording takes them as
    // they are: Lake packs no archive.
    checked(fixture.cli("build").args(["--", "Demo"]));
    assert_eq!(
        fs::read_to_string(fixture.record("packages/demo.jsonl")).unwrap(),
        published
    );
}

#[test]
fn a_published_tree_restores_and_records_again_without_lake() {
    let fixture = Fixture::new();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.record("publication.json")).unwrap()).unwrap();
    assert!(report["build_files"].as_u64().unwrap() > 0, "{report}");
    // A second checkout of the tree: the host's cache holds every artifact.
    fs::remove_dir_all(fixture.root.join(".lake/build")).unwrap();
    let restored = log(&checked(fixture.cli("get").args(["--", "Demo"])));
    assert!(restored.contains("without Lake"), "{restored}");
    assert!(!restored.contains("Built Demo"), "{restored}");
    // Lake finds the placed build complete and rewrites none of it.
    let trace = fixture.root.join(".lake/build/lib/lean/Demo/A.trace");
    let written = fs::metadata(&trace).unwrap().modified().unwrap();
    let checked_again = log(&checked(fixture.lake().args(["build", "--wfail", "Demo"])));
    for verb in ["Built", "Fetched", "Unpacked", "Replayed"] {
        assert!(!checked_again.contains(verb), "{checked_again}");
    }
    assert_eq!(fs::metadata(&trace).unwrap().modified().unwrap(), written);
    // Recording the published commit again leaves nothing to publish.
    let recorded = log(&checked(fixture.cli("build").args(["--", "Demo"])));
    assert!(recorded.contains("nothing to record"), "{recorded}");
    let writes = fixture.server.writes.lock().unwrap().len();
    let put = log(&checked(fixture.cli("put").arg("--seed")));
    assert!(put.contains("is published already"), "{put}");
    assert_eq!(fixture.server.writes.lock().unwrap().len(), writes);
}

#[test]
fn any_host_shares_what_its_lake_built_by_input_hash() {
    let fixture = Fixture::new();
    // A host builds, with plain Lake, a change no published build holds.
    let path = fixture.root.join("Demo/A.lean");
    fs::write(
        &path,
        format!(
            "{}public theorem shared (n : Nat) : n = n := rfl\n",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    fixture.commit();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    let writes = fixture.server.writes.lock().unwrap().len();
    let published = log(&checked(fixture.cli("put").arg("--seed")));
    assert!(published.contains("published outputs only"), "{published}");
    let written = fixture.server.writes.lock().unwrap()[writes..].to_vec();
    assert!(
        written.iter().any(|key| key.contains("/out/")),
        "{written:?}"
    );
    // No `build` recorded this commit, so nothing is keyed by it.
    assert!(
        written.iter().all(|key| !key.contains("/rev/")),
        "{written:?}"
    );
    // A later run publishes only what its own Lake builds.
    checked(&mut fixture.cli("get"));
    let again = log(&checked(&mut fixture.cli("put")));
    assert!(
        again.contains("nothing built since the last put"),
        "{again}"
    );
    // Hide the new hint to exercise legacy per-input demand on a fresh host.
    let pointer = written
        .iter()
        .find(|key| key.ends_with("/snapshots/t/p/latest"))
        .unwrap();
    fs::remove_file(
        fixture
            .temporary
            .path()
            .join("s3")
            .join(pointer.trim_start_matches('/')),
    )
    .unwrap();
    fixture.reset_local();
    let output = checked(
        fixture
            .cli("get")
            .env("COVALENCE_LAKE_DEMAND_PROGRESS", "1")
            .args(["--", "Demo"]),
    );
    let restored = log(&output);
    let prefix = "Lake cache: demand v1 ";
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Lake cache: partial demand"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains(prefix));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut summaries = stderr.lines().filter_map(|s| s.strip_prefix(prefix));
    let fields = summaries
        .next()
        .unwrap()
        .split_whitespace()
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap();
            (key, value.parse::<u64>().unwrap())
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert!(summaries.next().is_none());
    assert!(fields["gets"] >= fields["hits"] && fields["hits"] > 0);
    assert!(fields["bytes"] > 0 && fields["peak"] > 0);
    assert!(!restored.contains("Built Demo"), "rebuilt: {restored}");
    let fetched = restored
        .lines()
        .find_map(|line| {
            line.strip_prefix("Lake cache: fetched ")?
                .strip_suffix(" outputs by input hash")?
                .parse::<usize>()
                .ok()
        })
        .unwrap_or_else(|| panic!("no fetch count: {restored}"));
    assert!(fetched > 0, "{restored}");
    assert_eq!(fields["records"], fetched as u64);
}

#[test]
fn a_put_publishes_nothing_the_pool_served_even_after_lake_rewrote_it() {
    let fixture = Fixture::new();
    // Outputs no published build holds, shared only by input hash.
    let path = fixture.root.join("Demo/A.lean");
    fs::write(
        &path,
        format!(
            "{}public theorem served (n : Nat) : n = n := rfl\n",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    fixture.commit();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(&mut fixture.cli("put"));
    // A fresh host takes them through Lake's lookups.
    fixture.reset_local();
    let restored = log(&checked(fixture.cli("get").args(["--", "Demo"])));
    assert!(!restored.contains("Built Demo"), "rebuilt: {restored}");
    assert!(
        !restored.contains("fetched 0 outputs by input hash"),
        "{restored}"
    );
    // Lake rewrites a record it took when it unpacks or packs the module's
    // archive, which dates it like one it built.
    let outputs = fixture.cache.join("outputs");
    let mut rewritten = 0;
    for package in fs::read_dir(&outputs).unwrap() {
        for record in fs::read_dir(package.unwrap().path()).unwrap() {
            let record = record.unwrap().path();
            let bytes = fs::read(&record).unwrap();
            fs::write(&record, bytes).unwrap();
            rewritten += 1;
        }
    }
    assert!(rewritten > 0);
    let (writes, reads) = (
        fixture.server.writes.lock().unwrap().len(),
        fixture.server.reads.lock().unwrap().len(),
    );
    let again = log(&checked(&mut fixture.cli("put")));
    assert!(
        again.contains("nothing built since the last put"),
        "{again}"
    );
    let written = fixture.server.writes.lock().unwrap()[writes..].to_vec();
    assert!(
        written.iter().all(|key| !key.contains("/out/")),
        "{written:?}"
    );
    let read = fixture.server.reads.lock().unwrap()[reads..].to_vec();
    assert!(
        read.iter()
            .all(|key| !key.contains("/out/") && !key.contains("/cas/")),
        "{read:?}"
    );
}

#[test]
fn restores_into_a_workspace_lake_has_not_configured_install_without_lock_failures() {
    // Several packages' mappings install at once; on a fresh checkout each
    // Lake run would otherwise reconfigure the workspace concurrently.
    let fixture = Fixture::new();
    let mut config = fs::read_to_string(fixture.root.join("lakefile.toml")).unwrap();
    for name in ["DepA", "DepB", "DepC"] {
        let dependency = fixture.root.join(name);
        fs::create_dir(&dependency).unwrap();
        fs::write(
            dependency.join("lakefile.toml"),
            format!(
                "name = \"{}\"\n[[lean_lib]]\nname = \"{name}\"\n",
                name.to_lowercase()
            ),
        )
        .unwrap();
        fs::write(
            dependency.join(format!("{name}.lean")),
            format!(
                "module\npublic theorem {} : True := trivial\n",
                name.to_lowercase()
            ),
        )
        .unwrap();
        config.push_str(&format!(
            "\n[[require]]\nname = \"{}\"\npath = \"{name}\"\n",
            name.to_lowercase()
        ));
    }
    fs::write(fixture.root.join("lakefile.toml"), config).unwrap();
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import DepA\npublic import DepB\npublic import DepC\npublic theorem a (n : Nat) : n + 0 = n := by simp\n",
    )
    .unwrap();
    checked(fixture.lake().arg("update"));
    fixture.commit();
    fixture.build();
    checked(fixture.cli("put").arg("--seed"));
    for _ in 0..3 {
        fixture.reset_local();
        // Drop every package's configuration, as on a fresh checkout.
        for dir in [".lake", "DepA/.lake", "DepB/.lake", "DepC/.lake"] {
            let path = fixture.root.join(dir);
            if path.exists() {
                fs::remove_dir_all(path).unwrap();
            }
        }
        checked(fixture.cli("get").args(["--", "Demo"]));
    }
}

#[test]
fn a_dependency_the_pool_already_maps_is_recorded_without_a_replay() {
    let fixture = Fixture::new();
    let dependency = fixture.temporary.path().join("dep");
    fs::create_dir(&dependency).unwrap();
    fs::write(
        dependency.join("lakefile.toml"),
        "name = \"git-dep\"\n[[lean_lib]]\nname = \"Good\"\n",
    )
    .unwrap();
    fs::write(
        dependency.join("Good.lean"),
        "module\npublic theorem good : True := trivial\n",
    )
    .unwrap();
    fs::write(dependency.join(".gitignore"), ".lake/\n").unwrap();
    let git = |directory: &Path, args: &[&str]| {
        checked(
            Command::new("git")
                .current_dir(directory)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args),
        )
    };
    git(&dependency, &["init", "-q"]);
    git(&dependency, &["add", "."]);
    git(
        &dependency,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "dep"],
    );
    let config = fixture.root.join("lakefile.toml");
    fs::write(
        &config,
        format!(
            "{}\n[[require]]\nname = \"git-dep\"\ngit = \"{}\"\nrev = \"HEAD\"\n",
            fs::read_to_string(&config).unwrap(),
            dependency.display()
        ),
    )
    .unwrap();
    checked(fixture.lake().arg("update"));
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic import Good\npublic theorem a : True := good\n",
    )
    .unwrap();
    fixture.commit();
    let first = log(&checked(fixture.cli("build").args(["--", "Demo"])));
    assert!(!first.contains("without replaying"), "{first}");
    checked(fixture.cli("put").arg("--seed"));
    let replayed = fs::read_to_string(fixture.record("packages/git-dep.jsonl")).unwrap();
    // A root-only change: the pin's map in the pool holds everything.
    fs::write(
        fixture.root.join("Demo/B.lean"),
        "module\npublic theorem b (n : Nat) : 0 + n = n := Nat.zero_add n\n",
    )
    .unwrap();
    fixture.commit();
    let second = log(&checked(fixture.cli("build").args(["--", "Demo"])));
    assert!(
        second.contains("recorded 1 dependencies from the pool's maps"),
        "{second}"
    );
    let rows = |text: &str| {
        let mut rows = text.lines().map(str::to_owned).collect::<Vec<_>>();
        rows.sort();
        rows
    };
    assert_eq!(
        rows(&fs::read_to_string(fixture.record("packages/git-dep.jsonl")).unwrap()),
        rows(&replayed)
    );
    checked(fixture.cli("put").arg("--seed"));
}

/// `PATH` without any directory holding `lean` or `lake`.
fn path_without_lean() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap();
    std::env::join_paths(
        std::env::split_paths(&path).filter(|directory| {
            !directory.join("lean").exists() && !directory.join("lake").exists()
        }),
    )
    .unwrap()
}

/// A missing toolchain installs from its release, then, once `put` has
/// published it, from the pool while the seed downloads; Lake runs from it
/// without any Lean on `PATH`, with the bundled `leantar` and overlay.
#[cfg(unix)]
#[test]
fn a_missing_toolchain_installs_from_its_release_then_from_the_pool() {
    let fixture = Fixture::new();
    // The release archive's layout: the command, its `leantar` and overlays.
    let binary = Path::new(env!("CARGO_BIN_EXE_cov-lake-cache"));
    // A child forked by another test can hold a copy open for writing until
    // it execs, making our exec fail with ETXTBSY. A hard link avoids the
    // writer and, unlike a symlink, keeps current_exe() beside the tools.
    let tools = tempfile::tempdir_in(binary.parent().unwrap()).unwrap();
    let tools = tools.path();
    let command = tools.join("cov-lake-cache");
    fs::hard_link(binary, &command).unwrap();
    fs::copy(path_toolchain().join("bin/leantar"), tools.join("leantar")).unwrap();
    let overlays = binary.with_file_name("lake-overlay");
    if overlays.is_dir() {
        std::os::unix::fs::symlink(&overlays, tools.join("lake-overlay")).unwrap();
    }
    let home = fixture
        .temporary
        .path()
        .join("elan/toolchains")
        .join(elan_directory());
    let cli = |action: &str| {
        let mut cmd = Command::new(&command);
        fixture.env(&mut cmd);
        cmd.env_remove("LAKE")
            .env("PATH", path_without_lean())
            .args([action, "--repository", REPOSITORY]);
        cmd
    };

    let missed = log(&checked(&mut cli("get")));
    assert!(missed.contains("from https://"), "{missed}");
    assert!(missed.contains("no published build"), "{missed}");
    assert!(!home.is_symlink() && home.join("bin/lake").is_file());
    assert_eq!(
        fs::read(home.join("bin/leantar")).unwrap(),
        fs::read(tools.join("leantar")).unwrap()
    );
    if overlays.is_dir() {
        assert!(missed.contains("Lake overlay for Lean"), "{missed}");
    }
    assert_eq!(
        fs::read_to_string(fixture.temporary.path().join("github-path")).unwrap(),
        format!("{}\n", home.join("bin").display())
    );
    checked(cli("build").args(["--", "Demo"]));
    let published = log(&checked(cli("put").arg("--seed")));
    assert!(published.contains("published Lean"), "{published}");
    let key = format!(
        "lake/toolchains/{}-{}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        elan_directory()
    );
    let record: Value = serde_json::from_slice(
        &fs::read(fixture.temporary.path().join("s3/bucket").join(&key)).unwrap(),
    )
    .unwrap();
    assert!(
        record["url"].as_str().unwrap().starts_with("https://"),
        "{record}"
    );
    // Published once.
    let again = log(&checked(cli("put").arg("--seed")));
    assert!(!again.contains("published Lean"), "{again}");

    // A fresh host: no toolchain, no cache.
    fs::remove_dir_all(&home).unwrap();
    fixture.reset_local();
    let start = fixture.server.reads.lock().unwrap().len();
    let restored = log(&checked(cli("get").args(["--seed", "--", "Demo"])));
    assert!(restored.contains("from the pool"), "{restored}");
    assert!(
        restored.contains(&format!("restoring {}", fixture.revision())),
        "the scope named before the toolchain arrived missed the build: {restored}"
    );
    assert!(restored.contains("Lake cache: seeded"), "{restored}");
    assert!(!restored.contains("Built Demo"), "rebuilt: {restored}");
    let reads = fixture.server.reads.lock().unwrap()[start..].to_vec();
    assert!(
        reads
            .iter()
            .any(|path| path.contains("/lake/toolchains/cas/sha2-256/")),
        "{reads:?}"
    );
    assert_eq!(
        fs::read(home.join("bin/leantar")).unwrap(),
        fs::read(tools.join("leantar")).unwrap()
    );
    // A host that keeps Lake's cache keeps the archive too: it only unpacks it.
    fs::remove_dir_all(&home).unwrap();
    let start = fixture.server.reads.lock().unwrap().len();
    let unpacked = log(&checked(cli("get").args(["--seed", "--", "Demo"])));
    assert!(unpacked.contains("from this host's copy"), "{unpacked}");
    let reads = fixture.server.reads.lock().unwrap()[start..].to_vec();
    assert!(
        reads
            .iter()
            .all(|path| !path.contains("/lake/toolchains/cas/")),
        "{reads:?}"
    );
    assert!(home.join("bin/lake").is_file());
    // The receipt a build records names the scope the restore predicted.
    checked(cli("build").args(["--", "Demo"]));
    let rebuilt = log(&checked(cli("put").arg("--seed")));
    assert!(!rebuilt.contains("published Lean"), "{rebuilt}");
}

/// A pool in a local directory beside `fixture`'s checkout, which no test
/// here gives a bucket: the folder, and where its commands keep temporary
/// files.
struct LocalPool {
    directory: PathBuf,
    temporary: PathBuf,
}

impl LocalPool {
    fn new(fixture: &Fixture) -> Self {
        let pool = Self {
            directory: fixture.temporary.path().join("pool"),
            temporary: fixture.temporary.path().join("tmp"),
        };
        fs::create_dir(&pool.directory).unwrap();
        fs::create_dir(&pool.temporary).unwrap();
        pool
    }

    fn cli(&self, fixture: &Fixture, action: &str) -> Command {
        let mut command = fixture.cli(action);
        command
            .env_remove("LAKE_CI_BUCKET")
            .env("LAKE_CI_POOL_DIR", &self.directory)
            .env("TMPDIR", &self.temporary);
        command
    }

    /// Every key the pool holds.
    fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let mut folders = vec![self.directory.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let key = path.strip_prefix(&self.directory).unwrap();
                    keys.push(key.to_str().unwrap().to_owned());
                }
            }
        }
        keys.sort();
        keys
    }

    /// Asserts that no command asked a bucket or opened the socket a
    /// bucket's requests go through, whose folder outlives its process.
    fn assert_offline(&self, fixture: &Fixture) {
        assert!(fixture.server.reads.lock().unwrap().is_empty());
        assert!(fixture.server.writes.lock().unwrap().is_empty());
        for entry in fs::read_dir(&self.temporary).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().starts_with("cov-lake-"), "{name:?}");
        }
    }
}

/// What the last `put` reported of each output it found.
fn outputs_report(fixture: &Fixture) -> Vec<Value> {
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.record("outputs.json")).unwrap()).unwrap();
    report["outputs"].as_array().unwrap().clone()
}

fn fetched_by_input_hash(log: &str) -> usize {
    log.lines()
        .find_map(|line| {
            line.strip_prefix("Lake cache: fetched ")?
                .strip_suffix(" outputs by input hash")?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no fetch count: {log}"))
}

#[test]
fn an_empty_local_pool_disables_input_lookups_and_keeps_the_offline_transport() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    fs::write(
        fixture.root.join("Demo/A.lean"),
        r#"module
#eval show IO Unit from do
  if (← IO.getEnv "LAKE_OUTPUTS_ENDPOINT").isSome then
    throw (IO.userError "unexpected output lookup endpoint")
  if (← IO.getEnv "CURL").isNone then
    throw (IO.userError "missing offline transport")
"#,
    )
    .unwrap();
    fixture.commit();
    for action in ["get", "build"] {
        fixture.reset_local();
        let run = log(&checked(
            pool.cli(&fixture, action)
                .env("LAKE_OUTPUTS_ENDPOINT", "inherited")
                .args(["--", "Demo"]),
        ));
        assert_eq!(fetched_by_input_hash(&run), 0);
    }
    assert!(pool.keys().is_empty());
    pool.assert_offline(&fixture);
}

#[test]
fn a_local_pool_shares_outputs_by_input_hash_with_no_bucket_or_socket() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    // A host builds, with plain Lake, a change no published build holds.
    let path = fixture.root.join("Demo/A.lean");
    fs::write(
        &path,
        format!(
            "{}public theorem pooled (n : Nat) : n = n := rfl\n",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    fixture.commit();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    // A put that fails leaves no report, not even an earlier put's, and
    // the next one still publishes the build.
    let report = fixture.record("outputs.json");
    fs::create_dir_all(report.parent().unwrap()).unwrap();
    fs::write(&report, r#"{"outputs": []}"#).unwrap();
    let file = fixture.temporary.path().join("file");
    fs::write(&file, "").unwrap();
    let failed = pool
        .cli(&fixture, "put")
        .arg("--outputs-only")
        .env("LAKE_CI_POOL_DIR", &file)
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{}", log(&failed));
    assert!(
        log(&failed).contains("is not a directory"),
        "{}",
        log(&failed)
    );
    assert!(!report.exists());
    let published = log(&checked(pool.cli(&fixture, "put").arg("--outputs-only")));
    assert!(published.contains("published outputs only"), "{published}");
    // The snapshot adds packs, a root and a workspace pointer, never a revision.
    let keys = pool.keys();
    let entries = keys.iter().filter(|key| key.contains("/out/demo/")).count();
    assert!(
        keys.iter().all(|key| key.starts_with("lake/")
            && (key.contains("/out/demo/")
                || key.contains("/cas/sha2-256/")
                || key.contains("/cas/blake3/")
                || key.contains("/packs/v1/")
                || key.ends_with("/snapshots/t/p/latest"))),
        "{keys:?}"
    );
    let outputs = outputs_report(&fixture);
    assert!(!outputs.is_empty());
    assert_eq!(outputs.len(), entries, "{outputs:?} {keys:?}");
    for output in &outputs {
        assert_eq!(output["package"], "demo");
        assert_eq!(output["outcome"], "created");
        assert!(keys.contains(&output["key"].as_str().unwrap().to_owned()));
    }
    // A second put finds nothing, says so and leaves the pool as it is.
    let again = log(&checked(pool.cli(&fixture, "put").arg("--outputs-only")));
    assert!(
        again.contains("nothing built since the last put"),
        "{again}"
    );
    assert!(outputs_report(&fixture).is_empty());
    assert_eq!(pool.keys(), keys);
    // Another host takes those outputs by input hash and writes nothing to the pool.
    fixture.reset_local();
    let restored = log(&checked(
        pool.cli(&fixture, "get")
            .env("COVALENCE_LAKE_DEMAND_PROGRESS", "1")
            .args(["--", "Demo"]),
    ));
    assert!(!restored.contains("demand v1"), "{restored}");
    assert!(!restored.contains("Built Demo"), "rebuilt: {restored}");
    assert_eq!(fetched_by_input_hash(&restored), entries, "{restored}");
    assert_eq!(pool.keys(), keys);
    // What it took, it does not publish again.
    let served = log(&checked(pool.cli(&fixture, "put").arg("--outputs-only")));
    assert!(
        served.contains("nothing built since the last put"),
        "{served}"
    );
    pool.assert_offline(&fixture);
}

#[test]
fn lakes_curl_answers_from_a_local_pool_itself_and_asks_no_other_service() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(pool.cli(&fixture, "put").arg("--outputs-only"));
    let output = outputs_report(&fixture).remove(0);
    // `lake/<os>-<arch>/<toolchain>/out/<package>/<input>.json`
    let key = output["key"].as_str().unwrap();
    let parts = key.split('/').collect::<Vec<_>>();
    let scope = format!("{}/{}", parts[1], parts[2]);
    fixture.reset_local();
    let folder = fixture.cache.join("outputs/demo");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(fixture.cache.join("artifacts")).unwrap();
    // A `curl` that says it ran.
    let bin = fixture.temporary.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let ran = fixture.temporary.path().join("curl-ran");
    fs::write(
        bin.join("curl"),
        format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
    )
    .unwrap();
    fs::set_permissions(
        bin.join("curl"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let served = fixture.temporary.path().join("served");
    // The stand-in as Lake runs it: no process to ask, and no socket.
    let curl = |destination: &Path, url: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cov-lake-cache"));
        fixture.env(&mut command);
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        command
            .env("PATH", path)
            .env_remove("LAKE_CI_BUCKET")
            .env("LAKE_CI_POOL_DIR", &pool.directory)
            .env("TMPDIR", &pool.temporary)
            .env("COVALENCE_LAKE_SCOPE", &scope)
            .env("COVALENCE_LAKE_SERVED", &served)
            .args(["-s", "-S", "-f", "-o"])
            .arg(destination)
            .args(["-L", url])
            .output()
            .unwrap()
    };
    let file = parts[5];
    let record = folder.join(file);
    let found = curl(
        &record,
        &format!("https://covalence-lake.invalid/o/{scope}/demo/{file}"),
    );
    assert_eq!(found.status.code(), Some(0), "{}", log(&found));
    let lake: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(!lake["data"].is_null(), "{lake}");
    assert!(
        fs::read_dir(fixture.cache.join("artifacts"))
            .unwrap()
            .count()
            > 0
    );
    assert_eq!(
        fs::read_to_string(&served).unwrap(),
        format!("demo\t{}\n", output["input"].as_str().unwrap())
    );
    // An input the pool lacks is a miss, as curl's 404 under `--fail`.
    let missing = folder.join("0000000000000001.json");
    let missed = curl(
        &missing,
        &format!("https://covalence-lake.invalid/o/{scope}/demo/0000000000000001.json"),
    );
    assert_eq!(missed.status.code(), Some(22), "{}", log(&missed));
    assert!(!missing.exists());
    // So is another service's artifact: a local pool is offline.
    let other = curl(
        Path::new("/tmp/unused.olean"),
        "https://dependency.example/a0/scope/0000000000000001.art",
    );
    assert_eq!(other.status.code(), Some(22), "{}", log(&other));
    assert!(log(&other).contains("offline"), "{}", log(&other));
    assert!(!ran.exists());
    pool.assert_offline(&fixture);
}

#[test]
fn a_local_pool_is_named_alone_and_refuses_what_needs_the_network() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    let refused = |command: &mut Command, reason: &str| {
        let output = command.output().unwrap();
        assert!(!output.status.success(), "{}", log(&output));
        assert!(log(&output).contains(reason), "{}", log(&output));
    };
    // `dependencies` fetches upstream's snapshots.
    refused(
        &mut pool.cli(&fixture, "dependencies"),
        "dependencies fetches upstream snapshots",
    );
    // A bucket and a directory cannot both be the pool.
    refused(
        pool.cli(&fixture, "get").env("LAKE_CI_BUCKET", "bucket"),
        "both name a pool",
    );
    // A pool that is not there is no empty pool.
    refused(
        pool.cli(&fixture, "get")
            .env("LAKE_CI_POOL_DIR", pool.directory.join("missing")),
        "locate LAKE_CI_POOL_DIR",
    );
    refused(
        pool.cli(&fixture, "put").args(["--outputs-only", "--seed"]),
        "--outputs-only applies to put without --seed",
    );
    refused(
        pool.cli(&fixture, "get").arg("--outputs-only"),
        "--outputs-only applies to put without --seed",
    );
    assert!(pool.keys().is_empty());
    pool.assert_offline(&fixture);
}

#[test]
fn a_recorded_build_restores_from_a_local_pool_and_outputs_only_keys_nothing_by_its_commit() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    checked(pool.cli(&fixture, "build").args(["--", "Demo"]));
    let expected = oleans(&fixture.root);
    // Even with the build's receipt, `--outputs-only` publishes outputs
    // alone: no map, module index, build manifest, source tree or seed.
    let outputs = log(&checked(pool.cli(&fixture, "put").arg("--outputs-only")));
    assert!(outputs.contains("published outputs only"), "{outputs}");
    let keys = pool.keys();
    assert!(!keys.is_empty());
    assert!(
        keys.iter().all(|key| key.contains("/out/")
            || key.contains("/cas/sha2-256/")
            || key.contains("/cas/blake3/")
            || key.contains("/packs/v1/")
            || key.ends_with("/snapshots/t/p/latest")),
        "{keys:?}"
    );
    // The receipt stays for a put that publishes the commit, here with its
    // seed.
    checked(pool.cli(&fixture, "put").arg("--seed"));
    let keys = pool.keys();
    for part in ["/rev/t/p/", "/modules/t/p/", "/builds/t/p/", "/seed/t/p/"] {
        assert!(keys.iter().any(|key| key.contains(part)), "{part} {keys:?}");
    }
    assert!(keys.iter().any(|key| key.starts_with("lake/src/rev/t/p/")));
    // A fresh host restores the commit's map from the directory.
    fixture.reset_local();
    let restored = log(&checked(&mut pool.cli(&fixture, "get")));
    assert!(
        restored.contains(&format!("restoring {}", fixture.revision())),
        "{restored}"
    );
    let built = log(&checked(
        fixture
            .lake()
            .env("LAKE_RESTORE_ARTIFACTS", "true")
            .args(["build", "--wfail", "Demo"]),
    ));
    assert!(!built.contains("Built Demo"), "rebuilt: {built}");
    assert_restored(&fixture, &expected);
    // Another takes the seed and builds the targets, compiling nothing.
    fixture.reset_local();
    let seeded = log(&checked(
        pool.cli(&fixture, "get").args(["--seed", "--", "Demo"]),
    ));
    assert!(!seeded.contains("Built Demo"), "rebuilt: {seeded}");
    assert_eq!(pool.keys(), keys);
    pool.assert_offline(&fixture);
}

#[test]
fn a_failed_build_leaves_its_completed_outputs_for_the_retry() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    // `Demo.A` checks and `Demo.B` does not, so the build fails with one
    // module of the two complete.
    fs::write(
        fixture.root.join("Demo/B.lean"),
        "module\npublic theorem b (n : Nat) : 0 + n = n + 1 := by simp\n",
    )
    .unwrap();
    fixture.commit();
    let failed = pool
        .cli(&fixture, "get")
        .args(["--", "Demo"])
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{}", log(&failed));
    assert!(log(&failed).contains("Built Demo.A"), "{}", log(&failed));
    // The completed module's outputs are published, and nothing of the
    // failed one.
    checked(pool.cli(&fixture, "put").arg("--outputs-only"));
    let outputs = outputs_report(&fixture);
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    assert_eq!(outputs[0]["outcome"], "created");
    let keys = pool.keys();
    // A retry on a fresh host takes them and compiles only what failed.
    fixture.reset_local();
    let retried = pool
        .cli(&fixture, "get")
        .args(["--", "Demo"])
        .output()
        .unwrap();
    assert!(!retried.status.success(), "{}", log(&retried));
    assert!(!log(&retried).contains("Built Demo.A"), "{}", log(&retried));
    // The retry's own put finds nothing new.
    checked(pool.cli(&fixture, "put").arg("--outputs-only"));
    assert!(outputs_report(&fixture).is_empty());
    assert_eq!(pool.keys(), keys);
    pool.assert_offline(&fixture);
}

#[test]
fn snapshot_prefills_only_the_target_closure_without_per_input_reads() {
    let fixture = Fixture::new();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    let put = checked(fixture.cli("put").args(["--outputs-only", "--json"]));
    let stdout = String::from_utf8(put.stdout).unwrap();
    assert!(stdout.contains("Lake cache: published outputs only, as --outputs-only asks\n"));
    let report: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(report["snapshot"]["records"], 3);
    let root = report["snapshot"]["root"].as_str().unwrap();
    root.parse::<covalence_lib_cid::Blake3>().unwrap();
    fixture.reset_local();
    let start = fixture.server.reads.lock().unwrap().len();
    let path = fixture.temporary.path().join("report.json");
    let restored = log(&checked(
        fixture
            .cli("get")
            .arg("--json")
            .arg(&path)
            .args(["--", "Demo.A"]),
    ));
    assert!(!restored.contains("Built Demo"), "{restored}");
    assert_eq!(fetched_by_input_hash(&restored), 1);
    let get: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(get["snapshot"]["root"], root);
    assert_eq!(get["snapshot"]["installed"], 1);
    let reads = fixture.server.reads.lock().unwrap()[start..].to_vec();
    assert!(reads.iter().all(|k| !k.contains("/out/")), "{reads:?}");
    assert_eq!(
        reads.iter().filter(|k| k.contains("/cas/blake3/")).count(),
        1
    );
    assert_eq!(
        fs::read_dir(fixture.cache.join("outputs/demo"))
            .unwrap()
            .count(),
        1
    );
    let outputs = fixture.root.join(".lake/build/lib/lean/Demo");
    assert!(outputs.join("A.olean").exists());
    assert!(!outputs.join("B.olean").exists());
}

#[test]
fn simultaneous_snapshot_restores_check_every_root_but_share_one_install() {
    let fixture = Fixture::new();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(fixture.cli("put").arg("--outputs-only"));
    fixture.reset_local();
    fixture.server.reads.lock().unwrap().clear();
    let mut installed = Vec::new();
    for output in concurrent_gets(&fixture, &["--json"]) {
        let stdout = String::from_utf8(output.stdout).unwrap();
        let report: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        assert_eq!(report["snapshot"]["status"], "restored");
        installed.push(report["snapshot"]["installed"].as_u64().unwrap());
    }
    installed.sort_unstable();
    assert_eq!(installed, [0, 0, 0, 3]);
    let reads = fixture.server.reads.lock().unwrap().clone();
    assert_eq!(
        reads.iter().filter(|k| k.contains("/cas/blake3/")).count(),
        4
    );
    assert_eq!(reads.iter().filter(|k| k.contains("/packs/v1/")).count(), 1);
    assert!(!reads.iter().any(|k| k.contains("/cas/sha2-256/")));

    // An old lock file is not evidence of success. Remove one record;
    // even a corrupt local hit must now be checked again for that record.
    let records = fixture.cache.join("outputs/demo");
    let record = fs::read_dir(&records)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let output: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let artifact = fixture
        .cache
        .join("artifacts")
        .join(output["data"]["o"][0].as_str().unwrap());
    fs::remove_file(&record).unwrap();
    fs::remove_file(&artifact).unwrap();
    fs::write(&artifact, b"corrupt").unwrap();
    let retry = fixture.cli("get").output().unwrap();
    assert!(!retry.status.success(), "{}", log(&retry));
    assert!(log(&retry).contains("Lake hash"), "{}", log(&retry));
    assert!(!record.exists());
    assert_eq!(fs::read(artifact).unwrap(), b"corrupt");
}

#[test]
fn snapshot_packs_collapse_gets_and_fall_back_without_changing_the_root() {
    let fixture = Fixture::new();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(fixture.cli("put").arg("--outputs-only"));
    let pack = fixture
        .server
        .conditional_writes
        .lock()
        .unwrap()
        .iter()
        .find(|(key, code)| key.contains("/packs/v1/") && *code == 200)
        .unwrap()
        .0
        .clone();
    let path = fixture
        .temporary
        .path()
        .join("s3")
        .join(pack.trim_start_matches('/'));
    let restore = |packed: bool| {
        fixture.reset_local();
        fixture.server.reads.lock().unwrap().clear();
        let output = checked(fixture.cli("get").args(["--json", "--", "Demo"]));
        assert!(!log(&output).contains("Built Demo"));
        let stdout = String::from_utf8(output.stdout).unwrap();
        let report: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        let reads = fixture.server.reads.lock().unwrap();
        assert_eq!(reads.iter().filter(|k| **k == pack).count(), 1);
        assert!(!reads.iter().any(|k| k.contains("/out/")));
        let files = fs::read_dir(fixture.cache.join("artifacts"))
            .unwrap()
            .map(|f| {
                let f = f.unwrap();
                assert!(f.metadata().unwrap().permissions().readonly());
                (f.file_name(), fs::read(f.path()).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(report["snapshot"]["installed"], 3);
        assert_eq!(report["snapshot"]["downloaded"], files.len());
        assert_eq!(
            reads
                .iter()
                .filter(|k| k.contains("/cas/sha2-256/"))
                .count(),
            if packed { 0 } else { files.len() }
        );
        (report["snapshot"].clone(), files)
    };
    let expected = restore(true);
    // A level-1 pack from the original writer works under the same key.
    let mut raw = zstd::decode_all(fs::File::open(&path).unwrap()).unwrap();
    fs::write(&path, zstd::bulk::compress(&raw, 1).unwrap()).unwrap();
    assert_eq!(restore(true), expected);
    // Keep the frame valid and the length unchanged. A bad final member
    // must cause every member to fall back, including the first.
    *raw.last_mut().unwrap() ^= 1;
    fs::write(&path, zstd::encode_all(raw.as_slice(), 1).unwrap()).unwrap();
    assert_eq!(restore(false), expected);
    fs::remove_file(path).unwrap();
    assert_eq!(restore(false), expected);
    // Missing records, but warm artifacts: no body reads, not even a probe.
    fs::remove_dir_all(fixture.cache.join("outputs")).unwrap();
    fs::remove_dir_all(fixture.root.join(".lake/build")).unwrap();
    fixture.server.reads.lock().unwrap().clear();
    let warm = log(&checked(fixture.cli("get").args(["--json", "--", "Demo"])));
    assert!(warm.contains("\"downloaded\":0"), "{warm}");
    assert!(
        fixture
            .server
            .reads
            .lock()
            .unwrap()
            .iter()
            .all(|k| !k.contains("/packs/") && !k.contains("/cas/sha2-256/"))
    );
}

#[test]
fn a_pack_never_repairs_a_bad_local_file_or_masks_a_corrupt_fallback() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(pool.cli(&fixture, "put").arg("--outputs-only"));
    let object = |part: &str| {
        pool.directory
            .join(pool.keys().into_iter().find(|k| k.contains(part)).unwrap())
    };
    let pack = object("/packs/v1/");
    let blob = object("/cas/sha2-256/");
    let artifacts = fixture.cache.join("artifacts");
    let local = fs::read_dir(&artifacts)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let fails = || {
        let output = pool
            .cli(&fixture, "get")
            .args(["--", "Demo"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", log(&output));
        assert_eq!(
            fs::read_dir(fixture.cache.join("outputs/demo"))
                .unwrap()
                .count(),
            0
        );
    };
    fixture.reset_local();
    fs::create_dir_all(&artifacts).unwrap();
    fs::write(&local, b"wrong").unwrap();
    fails();
    assert_eq!(fs::read(local).unwrap(), b"wrong");
    fixture.reset_local();
    fs::write(pack, b"truncated").unwrap();
    fs::write(blob, zstd::encode_all(&b"wrong"[..], 1).unwrap()).unwrap();
    fails();
}

#[test]
fn corrupt_snapshot_falls_back_to_the_same_legacy_records() {
    let fixture = Fixture::new();
    let pool = LocalPool::new(&fixture);
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(pool.cli(&fixture, "put").arg("--outputs-only"));
    let inventory = || {
        ["artifacts", "outputs/demo"]
            .into_iter()
            .flat_map(|dir| {
                fs::read_dir(fixture.cache.join(dir)).unwrap().map(|file| {
                    let file = file.unwrap();
                    (file.file_name(), fs::read(file.path()).unwrap())
                })
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    fixture.reset_local();
    let restore = || {
        log(&checked(
            pool.cli(&fixture, "get").args(["--json", "--", "Demo"]),
        ))
    };
    let first = restore();
    assert!(first.contains("\"status\":\"restored\""), "{first}");
    let expected = inventory();
    assert!(expected.len() > 3);
    let object = pool
        .keys()
        .into_iter()
        .find(|k| k.contains("/cas/blake3/"))
        .unwrap();
    // The original writer used level 1. Re-encoding cannot change the CID.
    let path = pool.directory.join(object);
    let raw = zstd::decode_all(fs::File::open(&path).unwrap()).unwrap();
    fs::write(&path, zstd::encode_all(raw.as_slice(), 1).unwrap()).unwrap();
    fixture.reset_local();
    let old = restore();
    assert!(old.contains("\"status\":\"restored\""), "{old}");
    assert_eq!(inventory(), expected);
    fs::write(path, zstd::encode_all(&b"{}"[..], 1).unwrap()).unwrap();
    fixture.reset_local();
    let fallback = restore();
    assert!(fallback.contains("\"status\":\"fallback\""), "{fallback}");
    assert_eq!(fetched_by_input_hash(&fallback), 3);
    assert!(!fallback.contains("Built Demo"), "{fallback}");
    assert_eq!(inventory(), expected);
    pool.assert_offline(&fixture);
}

#[test]
fn a_partial_snapshot_leaves_other_inputs_to_demand_and_changed_targets_to_lake() {
    let fixture = Fixture::new();
    checked(fixture.lake().args(["build", "--wfail", "Demo"]));
    checked(fixture.cli("put").arg("--outputs-only"));
    // An incremental publisher replaces the hint, not the previous outputs.
    fs::write(
        fixture.root.join("Demo/A.lean"),
        "module\npublic def changed : Nat := 42\n",
    )
    .unwrap();
    checked(fixture.lake().args(["build", "--wfail", "Demo.A"]));
    checked(fixture.cli("put").arg("--outputs-only"));
    let entries = outputs_report(&fixture);
    assert_eq!(entries.len(), 1);
    let covered = entries[0]["key"].as_str().unwrap();
    fixture.reset_local();
    fixture.server.reads.lock().unwrap().clear();
    let restored = log(&checked(fixture.cli("get").args(["--json", "--", "Demo"])));
    // A came from the snapshot, B from demand, and Demo's input changed.
    assert!(restored.contains("\"installed\":1"), "{restored}");
    assert_eq!(fetched_by_input_hash(&restored), 2);
    assert!(restored.contains("Built Demo "), "{restored}");
    assert!(!restored.contains("Built Demo."), "{restored}");
    let reads = fixture.server.reads.lock().unwrap();
    assert!(reads.iter().any(|k| k.contains("/out/demo/")));
    assert!(!reads.iter().any(|k| k.ends_with(covered)));
}
