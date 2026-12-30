#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture {
    dir: PathBuf,
}

const NPM_LISTING: &str = r#"[{
  "filename": "covalence.tgz",
  "size": 100,
  "shasum": "0123456789abcdef0123456789abcdef01234567",
  "files": [
    {"path": "package.json"},
    {"path": "covalence_js.js"},
    {"path": "covalence_js.d.ts"},
    {"path": "covalence_js_bg.wasm"},
    {"path": "covalence_js_bg.wasm.d.ts"},
    {"path": "wasm.js"},
    {"path": "wasm.d.ts"}
  ]
}]"#;

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("covalence-glu-{}-{name}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        // Child processes report canonical paths (/tmp is a symlink on macOS).
        let dir = fs::canonicalize(&dir).unwrap();
        let cargo = dir.join("cargo");
        fs::write(
            &cargo,
            r#"#!/bin/sh
printf '%s\0' "$@" >> "$GLU_TEST_LOG"
printf '%s %s\n' "${0##*/}" "$*" >> "$GLU_TEST_COMMANDS"
printf '%s\n' "${0##*/}" >> "$GLU_TEST_CALLS"
pwd >> "$GLU_TEST_CWD"
printf '%s\n' "${RUSTDOCFLAGS:-}" >> "$GLU_TEST_RUSTDOCFLAGS"
if [ "${GLU_TEST_FAIL_PROGRAM:-}" = "${0##*/}" ]; then exit 23; fi
if [ "${GLU_TEST_STATUS:-0}" != 0 ]; then exit "$GLU_TEST_STATUS"; fi
if [ "${3:-}" = pip ] && [ "${4:-}" = --isolated ] && [ "${PIP_CONFIG_FILE:-}" != /dev/null ]; then exit 24; fi
if [ "${3:-}" = pip ] && [ "${7:-}" = --only-binary=:all: ] && [ "${GLU_TEST_TEST_DEPS_FAIL:-0}" = 1 ]; then exit 27; fi
if [ "${3:-}" = unittest ] && [ "${GLU_TEST_UNITTEST_FAIL:-0}" = 1 ]; then exit 30; fi
if [ "${3:-}" = pytest ]; then
  if [ "${4:-}" != -c ] || [ "${PYTEST_DISABLE_PLUGIN_AUTOLOAD:-}" != 1 ]; then exit 29; fi
fi
case "${0##*/}" in
  cargo)
    runner="$CARGO_TARGET_DIR/glu/shard-runner"
    case "$*" in *shard-runner*) uses_runner=1 ;; *) uses_runner=0 ;; esac
    if [ "$uses_runner" = 1 ] && [ -n "${GLU_TEST_BINARIES:-}" ]; then
      # Each entry is package=name[@hash][!]; a trailing ! makes the binary fail.
      mkdir -p "$CARGO_TARGET_DIR/debug/deps"
      failed=0
      for binary in $GLU_TEST_BINARIES; do
        name=${binary#*=}
        status=0
        case "$name" in *!) status=1; name=${name%!} ;; esac
        hash=0123456789abcdef
        case "$name" in *@*) hash=${name#*@}; name=${name%@*} ;; esac
        exe="$CARGO_TARGET_DIR/debug/deps/$name-$hash"
        printf '#!/bin/sh\nprintf "%%s\\n" "${0##*/}" >> "%s"\nexit %s\n' "$GLU_TEST_RAN" "$status" > "$exe"
        chmod +x "$exe"
        CARGO_PKG_NAME="${binary%%=*}" "$runner" "$exe" 2>> "$GLU_TEST_SKIPPED" || failed=1
      done
      # Cargo stops on a failed test binary and exits 101.
      [ "$failed" = 0 ] || exit 101
    fi
    if [ "${1:-}" = metadata ]; then
      printf '%s\n' '{"packages":[{"name":"public-crate","manifest_path":"/some path/public/Cargo.toml","publish":null,"targets":[{"name":"fast","kind":["bench"],"test":true},{"name":"study","kind":["bench"],"test":false},{"name":"api","kind":["test"],"test":true}]},{"name":"private-crate","manifest_path":"/some path/private/Cargo.toml","publish":[]}]}'
    fi
    if [ "${1:-}" = install ]; then
      while [ "$1" != --root ]; do shift; done
      mkdir -p "$2/bin"
      cp "$0" "$2/bin/wasm-bindgen"
    fi
    if [ "${1:-}" = build ] && [ "${4:-}" = covalence-cas-sqlite ]; then
      if [ "${GLU_TEST_PEER_BUILD_FAIL:-0}" = 1 ]; then exit 25; fi
      if [ "${GLU_TEST_PEER_MISSING:-0}" != 1 ]; then
        mkdir -p "$8/debug/examples"
        cp "$0" "$8/debug/examples/storage_peer"
      fi
    fi
    ;;
  python)
    case "${7:-}" in
      */crates/python/tests)
        if [ "${GLU_TEST_PYTEST_FAIL:-0}" = 1 ]; then exit 28; fi
        ;;
      */crates/python/benchmarks)
        if [ "$8 $9" != "-p benchmark" ] || [ "${GLU_TEST_BENCHMARK_FAIL:-0}" = 1 ]; then exit 31; fi
        ;;
      */crates/python/interop)
        printf '%s\n' "${COVALENCE_STORAGE_PEER:-}" > "$GLU_TEST_PEER_PATH"
        if [ "${GLU_TEST_INTEROP_FAIL:-0}" = 1 ]; then exit 26; fi
        ;;
    esac
    ;;
  maturin)
    while [ "$1" != --out ]; do shift; done
    mkdir -p "$2"
    touch "$2/covalence-test.whl"
    ;;
  wasm-bindgen)
    while [ "$1" != --out-dir ]; do shift; done
    mkdir -p "$2"
    touch "$2/covalence_js.js" "$2/covalence_js.d.ts" "$2/covalence_js_bg.wasm" "$2/covalence_js_bg.wasm.d.ts"
    ;;
  npm)
    printf '%s\n' "$GLU_TEST_NPM_LISTING"
    ;;
  python3)
    if [ "${1:-}" = -I ] && [ "${2:-}" = -c ]; then
      [ "${GLU_TEST_PREINSTALLED:-0}" = 1 ] || exit 1
    fi
    if [ "${1:-}" = -I ] && [ "${2:-}" = -m ] && [ "${3:-}" = venv ]; then
      mkdir -p "$4/bin"
      cp "$0" "$4/bin/python"
    fi
    ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        fs::copy(&cargo, dir.join("maturin")).unwrap();
        fs::copy(&cargo, dir.join("python3")).unwrap();
        fs::copy(&cargo, dir.join("node")).unwrap();
        fs::copy(&cargo, dir.join("npm")).unwrap();
        Self { dir }
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.dir)
            .env("CARGO", self.dir.join("cargo"))
            .env("CARGO_TARGET_DIR", self.dir.join("target"))
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(self.dir.clone())
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .env("GLU_TEST_LOG", self.dir.join("args"))
            .env("GLU_TEST_CWD", self.dir.join("cwd"))
            .env("GLU_TEST_CALLS", self.dir.join("calls"))
            .env("GLU_TEST_COMMANDS", self.dir.join("commands"))
            .env("GLU_TEST_RAN", self.dir.join("ran"))
            .env("GLU_TEST_SKIPPED", self.dir.join("skipped"))
            .env("GLU_TEST_RUSTDOCFLAGS", self.dir.join("rustdocflags"))
            .env("GLU_TEST_PEER_PATH", self.dir.join("peer-path"))
            .env("GLU_TEST_NPM_LISTING", NPM_LISTING)
            .env_remove("RUSTDOCFLAGS");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_glu"))
            .args(args)
            .output()
            .unwrap()
    }

    /// The working directory of each call, in order.
    fn cwds(&self) -> Vec<PathBuf> {
        fs::read_to_string(self.dir.join("cwd"))
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect()
    }

    /// Each call as its program and space-separated arguments, in order.
    fn commands(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("commands"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Writes a CI plan and runs `glu ci --plan` with `args`, with Cargo
    /// running `binaries` (`package=binary` pairs) through the shard runner.
    fn run_plan_with(&self, plan: &str, args: &[&str], binaries: &str) -> Output {
        let path = self.dir.join("plan.json");
        fs::write(&path, plan).unwrap();
        self.command(env!("CARGO_BIN_EXE_glu"))
            .args(["ci", "--plan"])
            .arg(&path)
            .args(args)
            .env("GLU_TEST_BINARIES", binaries)
            .output()
            .unwrap()
    }

    fn run_plan(&self, plan: &str, args: &[&str]) -> Output {
        self.run_plan_with(plan, args, "")
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn args(&self) -> Vec<String> {
        fs::read(self.dir.join("args"))
            .unwrap()
            .split(|&byte| byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8(arg.to_vec()).unwrap())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

#[test]
fn forwards_arguments_and_runs_from_checkout() {
    let fixture = Fixture::new("forward");
    assert!(
        fixture
            .run(&["cargo", "test", "--", "a test"])
            .status
            .success()
    );
    assert_eq!(fixture.args(), ["test", "--", "a test"]);
    assert_eq!(fixture.cwds().last().unwrap(), &root());
}

#[test]
fn ci_stops_and_preserves_child_failure() {
    let fixture = Fixture::new("failure");
    let output = fixture
        .command(env!("CARGO_BIN_EXE_glu"))
        .arg("ci")
        .env("GLU_TEST_STATUS", "17")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(17));
    assert_eq!(fixture.args(), ["fmt", "--all", "--", "--check"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Cargo failed"));
    assert!(stderr.contains("glu: check failed in "), "{stderr}");
    assert!(stderr.contains("glu: ci failed in "), "{stderr}");
}

#[test]
fn build_can_select_only_the_javascript_package() {
    let fixture = Fixture::new("build-js");
    let output = fixture.run(&["build", "--release", "js"]);
    assert!(output.status.success(), "{output:?}");
    let args = fixture.args();
    assert_eq!(
        &args[..7],
        [
            "build",
            "--locked",
            "-p",
            "covalence-js",
            "--target",
            "wasm32-unknown-unknown",
            "--release"
        ]
    );
    assert_eq!(args[7], "install");
    for other in [
        "--workspace",
        "crates/python/Cargo.toml",
        "scripts/proofs/build.py",
        "scripts/proofs/build_api.py",
    ] {
        assert!(!args.iter().any(|arg| arg == other), "{other}: {args:?}");
    }
    assert_eq!(
        fs::read(fixture.dir.join("target/glu/js/package.json")).unwrap(),
        fs::read(root().join("crates/js/package.json")).unwrap()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("glu: build JavaScript package finished in "),
        "{stderr}"
    );
}

#[test]
fn build_rejects_an_unknown_artifact_family() {
    let fixture = Fixture::new("build-unknown");
    let output = fixture.run(&["build", "wheels"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!fixture.dir.join("args").exists());
}

#[test]
fn build_selects_the_whole_workspace() {
    let fixture = Fixture::new("build");
    assert!(fixture.run(&["build", "--release"]).status.success());
    let args = fixture.args();
    assert_eq!(
        &args[..4],
        ["build", "--workspace", "--locked", "--release"]
    );
    assert_eq!(
        &args[4..11],
        [
            "build",
            "--locked",
            "--manifest-path",
            "crates/python/Cargo.toml",
            "--interpreter",
            "python3",
            "--out"
        ]
    );
    assert!(args[11].starts_with(fixture.dir.to_str().unwrap()));
    assert_eq!(args[12], "--release");
    assert_eq!(
        &args[13..20],
        [
            "build",
            "--locked",
            "-p",
            "covalence-js",
            "--target",
            "wasm32-unknown-unknown",
            "--release"
        ]
    );
    let tools = fixture.dir.join("target/glu/tools");
    assert_eq!(
        &args[20..27],
        [
            "install",
            "--locked",
            "wasm-bindgen-cli",
            "--version",
            &format!("={}", locked_wasm_bindgen()),
            "--root",
            tools.to_str().unwrap()
        ]
    );
    let package = fixture.dir.join("target/glu/js");
    let wasm = fixture
        .dir
        .join("target/wasm32-unknown-unknown/release/covalence_js.wasm");
    assert_eq!(
        &args[27..32],
        [
            "--target",
            "web",
            "--out-dir",
            package.to_str().unwrap(),
            wasm.to_str().unwrap()
        ]
    );
    assert_eq!(
        &args[32..],
        [
            "scripts/proofs/build.py",
            "--output",
            "target/glu/methane/swap.wasm",
            "--release",
            "scripts/proofs/build.py",
            "--output",
            "target/glu/hol/hol.wasm",
            "--hol",
            "--release",
            "scripts/proofs/build_api.py",
        ]
    );
    assert_eq!(
        fs::read(package.join("package.json")).unwrap(),
        fs::read(root().join("crates/js/package.json")).unwrap()
    );
}

/// The wasm-bindgen version in the checkout's `Cargo.lock`.
fn locked_wasm_bindgen() -> String {
    let lock = fs::read_to_string(root().join("Cargo.lock")).unwrap();
    let mut lines = lock.lines().map(str::trim);
    lines
        .find(|line| *line == "name = \"wasm-bindgen\"")
        .unwrap();
    let version = lines.next().unwrap();
    version.split('"').nth(1).unwrap().to_owned()
}

#[test]
fn launcher_compiles_only_glu() {
    let fixture = Fixture::new("launcher");
    let mut paths = vec![fixture.dir.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let output = fixture
        .command(root().join("bin/glu"))
        .env("PATH", std::env::join_paths(paths).unwrap())
        .args(["cargo", "test", "--", "a test"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.cwds().last().unwrap(), &root());
    let args = fixture.args();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--package", "covalence-tools-glu"])
    );
    assert!(!args.iter().any(|arg| arg == "--workspace"));
    assert_eq!(&args[args.len() - 4..], ["cargo", "test", "--", "a test"]);
}

#[test]
fn ci_builds_one_wheel_and_tests_an_isolated_install() {
    let fixture = Fixture::new("pipeline");
    let old = fixture.dir.join("precious");
    fs::create_dir(&old).unwrap();
    fs::write(old.join("sentinel"), "preserve").unwrap();
    fs::create_dir_all(fixture.dir.join("target/glu")).unwrap();
    std::os::unix::fs::symlink(&old, fixture.dir.join("target/glu/python-test")).unwrap();
    let output = fixture.run(&["ci"]);
    assert!(output.status.success(), "{output:?}");
    assert!(old.join("sentinel").exists());
    let calls = fs::read_to_string(fixture.dir.join("calls")).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "python3",
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "maturin",
            "cargo",
            "cargo",
            "wasm-bindgen",
            "python3",
            "python3",
            "python3",
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "cargo",
            "python3",
            "python3",
            "python",
            "python",
            "python",
            "python",
            "python",
            "cargo",
            "python",
            "node",
            // The release package: build, probe the stub wasm-bindgen,
            // install it, bind, test and list what npm would pack.
            "cargo",
            "wasm-bindgen",
            "cargo",
            "wasm-bindgen",
            "node",
            "npm"
        ]
    );
    let args = fixture.args();
    assert_eq!(
        args.iter()
            .filter(|arg| *arg == "--no-default-features")
            .count(),
        5
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-p", "covalence-blob-verify"])
    );
    assert!(args.windows(4).any(|args| args
        == [
            "-p",
            "covalence-cas-object-index",
            "--features",
            "retention"
        ]));
    for codec in ["zstd", "deflate", "brotli"] {
        assert!(args.windows(2).any(|pair| pair == ["--features", codec]));
    }
    assert_eq!(args.iter().filter(|arg| *arg == "--isolated").count(), 1);
    assert_eq!(args.iter().filter(|arg| *arg == "-I").count(), 9);
    assert!(args.iter().any(|arg| arg == "--require-hashes"));
    assert!(!args.iter().any(|arg| arg == "--clear"));
    assert_eq!(args.iter().filter(|arg| *arg == "pytest").count(), 3);
    assert!(args.iter().any(|arg| arg == "--benchmark-disable"));
    assert_eq!(
        args.iter()
            .filter(|arg| arg.ends_with("crates/python/pyproject.toml"))
            .count(),
        3
    );
    assert!(
        args.iter()
            .any(|arg| arg.ends_with("crates/python/requirements-test.txt"))
    );
    assert!(
        args.windows(3)
            .any(|args| args == ["unittest", "discover", "-s"])
    );
    assert_eq!(args.iter().filter(|arg| *arg == "storage_peer").count(), 1);
    let peer = fs::read_to_string(fixture.dir.join("peer-path")).unwrap();
    assert_eq!(
        PathBuf::from(peer.trim()),
        fixture.dir.join("target/debug/examples/storage_peer")
    );
    // Python tests run in the test environment. Node and npm run from the checkout.
    let cwds = fixture.cwds();
    assert_eq!(cwds.len(), calls.lines().count());
    for (call, cwd) in calls.lines().zip(cwds) {
        match call {
            "python" => assert_eq!(cwd, fixture.dir.join("target/glu/python-test")),
            "node" | "npm" => assert_eq!(cwd, root()),
            _ => {}
        }
    }
}

#[test]
fn doc_denies_rustdoc_warnings_for_the_workspace() {
    let fixture = Fixture::new("doc");
    let output = fixture.run(&["doc"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fixture.args(),
        [
            "doc",
            "--no-deps",
            "--workspace",
            "--locked",
            "doc",
            "--no-deps",
            "-p",
            "covalence-js",
            "--locked",
            "--target",
            "wasm32-unknown-unknown"
        ]
    );
    let flags = fs::read_to_string(fixture.dir.join("rustdocflags")).unwrap();
    let flags: Vec<_> = flags.lines().collect();
    assert_eq!(
        flags,
        ["-D warnings -D rustdoc::broken_intra_doc_links -D rustdoc::private_intra_doc_links"; 2]
    );
}

#[test]
fn package_dry_runs_publishing_the_workspace() {
    let fixture = Fixture::new("package");
    let output = fixture.run(&["package"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fixture.args(),
        [
            "metadata",
            "--no-deps",
            "--locked",
            "--format-version",
            "1",
            "publish",
            "--workspace",
            "--dry-run",
            "--locked",
            "--allow-dirty",
            "--config",
            r#"patch.crates-io.public-crate.path="/some path/public""#
        ]
    );
}

#[test]
fn build_propagates_python_packaging_failure() {
    let fixture = Fixture::new("package_failure");
    let output = fixture
        .command(env!("CARGO_BIN_EXE_glu"))
        .arg("build")
        .env("GLU_TEST_FAIL_PROGRAM", "maturin")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(23));
}

#[test]
fn check_propagates_changelog_failure() {
    let fixture = Fixture::new("changelog_failure");
    let output = fixture
        .command(env!("CARGO_BIN_EXE_glu"))
        .arg("check")
        .env("GLU_TEST_FAIL_PROGRAM", "python3")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(23));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Changelog check failed"));
    assert!(
        fixture
            .args()
            .iter()
            .any(|arg| arg.ends_with("tools/glu/check_changelog.py"))
    );
}

#[test]
fn changelog_checker_and_benchmark_report_regression_cases() {
    for cases in ["test_changelog.py", "test_bmf.py"] {
        let output = Command::new("python3")
            .args(["-I", "-B", "-m", "unittest", "discover", "-s", "tools/glu"])
            .args(["-p", cases])
            .current_dir(root())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn bench_runs_standard_benchmarks_and_merges_new_results() {
    let fixture = Fixture::new("bench");
    let results = fixture.dir.join("target/glu/bench");
    fs::create_dir_all(&results).unwrap();
    fs::write(results.join("stale"), "").unwrap();
    let output = fixture.run(&["bench"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!results.join("stale").exists());
    let commands = fixture.commands();
    // The study is a benchmark that `cargo test` does not run.
    assert_eq!(
        commands[1],
        "cargo bench --locked -p public-crate --bench fast -- --noplot"
    );
    assert!(commands[2].starts_with("maturin build ") && commands[2].ends_with(" --release"));
    let (dir, root) = (results.display(), root());
    let pytest = &commands[commands.len() - 2];
    assert!(
        pytest.ends_with(&format!(
            "crates/python/benchmarks -p benchmark --benchmark-json {dir}/pytest.json"
        )),
        "{pytest}"
    );
    let report = commands.last().unwrap();
    assert!(
        report.contains("tools/glu/bmf.py")
            && report.ends_with(&format!(
                "--criterion {dir}/criterion --pytest {dir}/pytest.json --output {dir}/bmf.json"
            )),
        "{report}"
    );
    assert_eq!(fixture.cwds().last().unwrap(), &root);
    for program in ["cargo", "maturin", "python"] {
        let fixture = Fixture::new(&format!("bench-{program}"));
        let output = fixture
            .command(env!("CARGO_BIN_EXE_glu"))
            .arg("bench")
            .env("GLU_TEST_FAIL_PROGRAM", program)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert!(!fixture.args().iter().any(|arg| arg == "--output"));
    }
}

#[test]
fn interop_build_missing_artifact_and_test_failures_stop_the_pipeline() {
    for (name, variable, status, diagnostic) in [
        ("peer_build", "GLU_TEST_PEER_BUILD_FAIL", 25, "Cargo failed"),
        (
            "peer_missing",
            "GLU_TEST_PEER_MISSING",
            1,
            "artifact operation failed",
        ),
        (
            "interop",
            "GLU_TEST_INTEROP_FAIL",
            26,
            "SQLite interoperability tests failed",
        ),
    ] {
        let fixture = Fixture::new(name);
        let output = fixture
            .command(env!("CARGO_BIN_EXE_glu"))
            .arg("ci")
            .env(variable, "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{output:?}"
        );
        if variable != "GLU_TEST_INTEROP_FAIL" {
            assert!(!fixture.dir.join("peer-path").exists());
        }
    }
}

#[test]
fn python_dependency_and_suite_failures_stop_before_interop_build() {
    for (name, variable, status) in [
        ("test_dependencies", "GLU_TEST_TEST_DEPS_FAIL", 27),
        ("pytest", "GLU_TEST_PYTEST_FAIL", 28),
        ("benchmarks", "GLU_TEST_BENCHMARK_FAIL", 31),
        ("unittest", "GLU_TEST_UNITTEST_FAIL", 30),
    ] {
        let fixture = Fixture::new(name);
        let output = fixture
            .command(env!("CARGO_BIN_EXE_glu"))
            .arg("ci")
            .env(variable, "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        assert!(!fixture.args().iter().any(|arg| arg == "storage_peer"));
        assert!(!fixture.dir.join("peer-path").exists());
    }
}

#[test]
fn python_ci_uses_preinstalled_test_tools_without_fetching_dependencies() {
    let fixture = Fixture::new("python_preinstalled");
    let output = fixture
        .command(env!("CARGO_BIN_EXE_glu"))
        .arg("ci")
        .env("GLU_TEST_PREINSTALLED", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let args = fixture.args();
    assert!(args.iter().any(|arg| arg == "--system-site-packages"));
    assert!(
        !args
            .iter()
            .any(|arg| arg.ends_with("requirements-test.txt"))
    );
    assert!(args.iter().any(|arg| arg == "--no-index"));
    assert!(args.iter().any(|arg| arg == "unittest"));
}

/// A targeted plan: the jobs that check the whole workspace, and two shards.
const PARTIAL: &str = r#"{
  "version": 2, "full": false, "reasons": [],
  "packages": ["covalence-cas-kv", "covalence-math-hol"], "proofs": false,
  "jobs": ["build", "doc", "lint", "rust"],
  "shards": [
    {"name": "units", "proofs": true, "doc": false, "examples": false,
     "variants": ["covalence-cas-kv"], "tests": [
      {"package": "covalence-cas-kv", "target": "lib:covalence_cas_kv"},
      {"package": "covalence-app-algebra", "target": "bin:covalence-app-algebra"},
      {"package": "covalence-app-algebra", "target": "lib:covalence_app_algebra"}
    ]},
    {"name": "hol", "proofs": false, "doc": true, "examples": true, "variants": [], "tests": [
      {"package": "covalence-math-hol", "target": "test:nat_iter"},
      {"package": "covalence-math-hol", "target": "example-test:pin"}
    ]}
  ],
  "known": [
    {"package": "covalence-cas-kv", "target": "lib:covalence_cas_kv"},
    {"package": "covalence-cas-kv", "target": "test:kv"},
    {"package": "covalence-app-algebra", "target": "bin:covalence-app-algebra"},
    {"package": "covalence-app-algebra", "target": "lib:covalence_app_algebra"},
    {"package": "covalence-lib-dasl", "target": "lib:covalence_lib_dasl"},
    {"package": "covalence-math-hol", "target": "test:nat_iter"},
    {"package": "covalence-math-hol", "target": "example-test:pin"}
  ]
}"#;

#[test]
fn the_js_job_tests_the_debug_and_release_packages_and_what_npm_packs() {
    let plan = PARTIAL.replace(r#""jobs": ["build""#, r#""jobs": ["js", "build""#);
    let fixture = Fixture::new("plan-js");
    let output = fixture.run_plan(&plan, &["--job", "js"]);
    assert!(output.status.success(), "{output:?}");
    let package = fixture.dir.join("target/glu/js");
    for file in ["wasm.js", "wasm.d.ts"] {
        assert_eq!(
            fs::read(package.join(file)).unwrap(),
            fs::read(root().join("crates/js/src").join(file)).unwrap()
        );
    }
    let package = package.display();
    let wasm = |profile: &str| {
        format!(
            "wasm-bindgen --target web --out-dir {package} {}/target/wasm32-unknown-unknown/{profile}/covalence_js.wasm",
            fixture.dir.display()
        )
    };
    let commands = fixture.commands();
    let commands: Vec<&str> = commands
        .iter()
        .map(String::as_str)
        .filter(|command| {
            !command.starts_with("cargo install ") && *command != "wasm-bindgen --version"
        })
        .collect();
    let tests = commands
        .iter()
        .find(|command| command.starts_with("node --test "))
        .unwrap();
    assert!(tests.ends_with(".test.mjs"), "{tests}");
    assert_eq!(
        commands,
        [
            "cargo build --locked -p covalence-js --target wasm32-unknown-unknown",
            &wasm("debug"),
            tests,
            "cargo build --locked -p covalence-js --target wasm32-unknown-unknown --release",
            &wasm("release"),
            tests,
            &format!("npm pack --dry-run --json --ignore-scripts {package}"),
        ]
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(
        "glu: npm would pack covalence.tgz (100 bytes, sha1 0123456789abcdef0123456789abcdef01234567)"
    ));
}

#[test]
fn the_js_job_rejects_invalid_npm_pack_results() {
    let plan = PARTIAL.replace(r#""jobs": ["build""#, r#""jobs": ["js", "build""#);
    let mut listing: serde_json::Value = serde_json::from_str(NPM_LISTING).unwrap();
    listing[0]["files"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"path": "README.md"}));
    let extra = listing.to_string();
    listing[0]["files"]
        .as_array_mut()
        .unwrap()
        .retain(|file| file["path"] != "README.md" && file["path"] != "covalence_js_bg.wasm.d.ts");
    let missing = listing.to_string();
    listing[0]["files"][0] = serde_json::json!({});
    let malformed = listing.to_string();

    for (name, variable, value, code, message) in [
        (
            "missing",
            "GLU_TEST_NPM_LISTING",
            missing.as_str(),
            1,
            r#"missing: ["covalence_js_bg.wasm.d.ts"], unexpected: []"#,
        ),
        (
            "extra",
            "GLU_TEST_NPM_LISTING",
            extra.as_str(),
            1,
            r#"missing: [], unexpected: ["README.md"]"#,
        ),
        (
            "malformed",
            "GLU_TEST_NPM_LISTING",
            malformed.as_str(),
            1,
            "could not read the npm pack listing: missing field `path`",
        ),
        (
            "npm-fails",
            "GLU_TEST_FAIL_PROGRAM",
            "npm",
            23,
            "npm pack failed with exit status: 23",
        ),
    ] {
        let fixture = Fixture::new(&format!("plan-js-{name}"));
        let path = fixture.dir.join("plan.json");
        fs::write(&path, &plan).unwrap();
        let output = fixture
            .command(env!("CARGO_BIN_EXE_glu"))
            .args(["ci", "--plan"])
            .arg(&path)
            .args(["--job", "js"])
            .env(variable, value)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{name}: {stderr}");
        let diagnostic = stderr
            .lines()
            .map(|line| line.trim_start_matches([' ', '│', '×']))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(diagnostic.contains(message), "{name}: {stderr}");
    }
}

#[test]
fn planned_workspace_jobs_match_their_glu_commands() {
    for (job, command) in [("lint", "check"), ("doc", "doc")] {
        let planned = Fixture::new(&format!("plan-{job}"));
        let output = planned.run_plan(PARTIAL, &["--job", job]);
        assert!(output.status.success(), "{output:?}");
        let unplanned = Fixture::new(&format!("plan-{job}-glu"));
        assert!(unplanned.run(&[command]).status.success());
        let expected = if job == "doc" {
            assert!(unplanned.run(&["package"]).status.success());
            unplanned.commands()
        } else {
            unplanned.commands()
        };
        assert_eq!(planned.commands(), expected, "{job}");
    }
    let fixture = Fixture::new("plan-build");
    let output = fixture.run_plan(PARTIAL, &["--job", "build"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.commands(), ["cargo build --workspace --locked"]);
}

#[test]
fn shards_build_the_workspace_tests_and_run_only_their_binaries() {
    let fixture = Fixture::new("plan-units");
    let output = fixture.run_plan_with(
        PARTIAL,
        &["--job", "rust", "--shard", "units"],
        "covalence-cas-kv=covalence_cas_kv covalence-app-algebra=covalence_app_algebra@1111111111111111 \
         covalence-app-algebra=covalence_app_algebra@2222222222222222 \
         covalence-lib-dasl=covalence_lib_dasl covalence-cas-kv=kv",
    );
    assert!(output.status.success(), "{output:?}");
    let commands = fixture.commands();
    assert!(commands[0].contains("scripts/proofs/build.py --output target/glu/methane/swap.wasm"));
    assert!(commands[1].contains("scripts/proofs/build.py --output target/glu/hol/hol.wasm --hol"));
    let runner = fixture.dir.join("target/glu/shard-runner");
    assert_eq!(
        commands[2],
        format!(
            "cargo test --workspace --locked --features covalence-cas-vfs/sqlite-copy \
             --bin covalence-app-algebra --lib --config target.'cfg(all())'.runner = [\"{}\"]",
            runner.display()
        )
    );
    assert_eq!(
        commands[3..],
        [
            "cargo test -p covalence-cas-kv --locked --no-default-features",
            "cargo test -p covalence-cas-kv --locked --no-default-features --features zstd",
            "cargo test -p covalence-cas-kv --locked --no-default-features --features deflate",
            "cargo test -p covalence-cas-kv --locked --no-default-features --features brotli",
        ]
    );
    assert_eq!(
        fixture.read("ran"),
        "covalence_cas_kv-0123456789abcdef\ncovalence_app_algebra-1111111111111111\n\
         covalence_app_algebra-2222222222222222\n"
    );
    let skipped = fixture.read("skipped");
    assert!(
        skipped.contains("another shard runs covalence-lib-dasl/covalence_lib_dasl"),
        "{skipped}"
    );
    assert!(
        skipped.contains("another shard runs covalence-cas-kv/kv"),
        "{skipped}"
    );

    let fixture = Fixture::new("plan-hol");
    let output = fixture.run_plan_with(
        PARTIAL,
        &["--job", "rust", "--shard", "hol"],
        "covalence-math-hol=nat_iter covalence-math-hol=pin",
    );
    assert!(output.status.success(), "{output:?}");
    let commands = fixture.commands();
    assert!(commands[0].starts_with(
        "cargo test --workspace --locked --features covalence-cas-vfs/sqlite-copy --example pin --test nat_iter --config "
    ));
    assert_eq!(
        commands[1..],
        [
            "cargo test --workspace --locked --features covalence-cas-vfs/sqlite-copy --doc",
            "cargo build --workspace --locked --features covalence-cas-vfs/sqlite-copy --profile test --examples",
        ]
    );
}

#[test]
fn a_planned_binary_that_does_not_run_fails_the_shard() {
    // The library's and the binary's unit tests share a file name stem, so
    // one run of that stem does not stand for both.
    for (name, binaries) in [
        ("plan-missing", "covalence-cas-kv=covalence_cas_kv"),
        (
            "plan-one-of-two",
            "covalence-cas-kv=covalence_cas_kv covalence-app-algebra=covalence_app_algebra",
        ),
    ] {
        let fixture = Fixture::new(name);
        let output =
            fixture.run_plan_with(PARTIAL, &["--job", "rust", "--shard", "units"], binaries);
        assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("planned test binaries did not run"),
            "{name}: {stderr}"
        );
        assert!(stderr.contains("covalence_app_algebra"), "{name}: {stderr}");
        assert!(!stderr.contains("covalence_cas_kv"), "{name}: {stderr}");
    }
}

#[test]
fn a_binary_no_shard_runs_fails_the_shard() {
    let fixture = Fixture::new("plan-stranger");
    let output = fixture.run_plan_with(
        PARTIAL,
        &["--job", "rust", "--shard", "hol"],
        "covalence-math-hol=nat_iter covalence-math-hol=pin covalence-lib-cid=new_test",
    );
    assert_eq!(output.status.code(), Some(101), "{output:?}");
    let skipped = fixture.read("skipped");
    assert!(
        skipped.contains("no shard runs covalence-lib-cid/new_test"),
        "{skipped}"
    );
    // The shard stops at Cargo's failure, before doctests and examples.
    assert_eq!(fixture.commands().len(), 1);
}

#[test]
fn a_failing_test_binary_fails_the_shard_with_its_status() {
    let fixture = Fixture::new("plan-failing");
    let output = fixture.run_plan_with(
        PARTIAL,
        &["--job", "rust", "--shard", "hol"],
        "covalence-math-hol=nat_iter! covalence-math-hol=pin",
    );
    assert_eq!(output.status.code(), Some(101), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Cargo failed"));
    assert_eq!(
        fixture.read("ran"),
        "nat_iter-0123456789abcdef\npin-0123456789abcdef\n"
    );
}

#[test]
fn plans_refuse_jobs_and_shards_they_do_not_select() {
    for (name, plan, args, message) in [
        (
            "plan-unplanned",
            PARTIAL,
            &["--job", "python"][..],
            "does not run the python job",
        ),
        (
            "plan-no-shard",
            PARTIAL,
            &["--job", "rust"],
            "needs --shard",
        ),
        (
            "plan-bad-shard",
            PARTIAL,
            &["--job", "rust", "--shard", "x"],
            "no Rust shard x",
        ),
        (
            "plan-lint-shard",
            PARTIAL,
            &["--job", "lint", "--shard", "hol"],
            "only the Rust job",
        ),
        (
            "plan-version",
            &PARTIAL.replace(r#""version": 2"#, r#""version": 1"#),
            &["--job", "lint"],
            "expected version 2",
        ),
        (
            "plan-text",
            "{",
            &["--job", "lint"],
            "could not read the CI plan",
        ),
        (
            "plan-target",
            &PARTIAL.replace("test:nat_iter", "widget:nat_iter"),
            &["--job", "rust", "--shard", "hol"],
            "unknown target widget:nat_iter",
        ),
        (
            "plan-quote",
            &PARTIAL.replace("test:nat_iter", "test:a'b"),
            &["--job", "rust", "--shard", "hol"],
            "unknown target test:a'b",
        ),
        (
            "plan-unknown-shard-test",
            &PARTIAL.replace(
                r#"{"package": "covalence-math-hol", "target": "test:nat_iter"},
      {"package": "covalence-math-hol", "target": "example-test:pin"}
    ]}"#,
                r#"{"package": "covalence-math-hol", "target": "test:other"}
    ]}"#,
            ),
            &["--job", "rust", "--shard", "hol"],
            "the shard runs covalence-math-hol/other",
        ),
        (
            "plan-variant",
            &PARTIAL.replace(r#""variants": []"#, r#""variants": ["covalence-lib-cid"]"#),
            &["--job", "rust", "--shard", "hol"],
            "covalence-lib-cid has no feature variants",
        ),
    ] {
        let fixture = Fixture::new(name);
        let output = fixture.run_plan(plan, args);
        assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{name}: {stderr}");
        assert!(fixture.commands().is_empty(), "{name}");
    }
    let fixture = Fixture::new("plan-without-job");
    let output = fixture.run(&["ci", "--job", "lint"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn planner_regression_cases() {
    let output = Command::new("python3")
        .args([
            "-I",
            "-B",
            "-m",
            "unittest",
            "discover",
            "-s",
            "tools/glu",
            "-p",
            "test_plan.py",
        ])
        .current_dir(root())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}
