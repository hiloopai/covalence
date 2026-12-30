use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus},
    time::{Duration, Instant},
};

use covalence_lib_cli::clap::{self, Parser, Subcommand};
use covalence_lib_error::{miette, snafu};
use snafu::ResultExt;

mod plan;

use plan::{Job, Plan, Shard};

#[derive(Parser)]
#[command(version, about = "Covalence development commands")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Build the Rust workspace, Python wheel, JavaScript package and proof artifacts.
    Build {
        #[arg(long)]
        release: bool,
        /// Build only these artifact families; with none, build them all.
        #[arg(value_enum)]
        only: Vec<Artifact>,
    },
    /// Run all project tests.
    Test,
    /// Run the benchmarks and write one report to `target/glu/bench/bmf.json`.
    Bench,
    /// Check the changelog, formatting and Rust workspace lints.
    Check,
    /// Format Rust sources.
    Fmt,
    /// Build the Rust workspace's documentation, denying rustdoc warnings.
    Doc,
    /// Package and verify the crates published to crates.io, without uploading.
    Package,
    /// Run the same checks, build, and tests as CI.
    Ci {
        /// Run one job of this plan from `tools/glu/plan.py` instead.
        #[arg(long, requires = "job")]
        plan: Option<PathBuf>,
        /// The planned job to run.
        #[arg(long, requires = "plan", value_enum)]
        job: Option<Job>,
        /// The planned Rust test shard to run, with `--job rust`.
        #[arg(long, requires = "plan")]
        shard: Option<String>,
    },
    /// Forward arguments directly to Cargo.
    #[command(trailing_var_arg = true)]
    Cargo {
        #[arg(required = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
}

/// A family of artifacts that `glu build` makes.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Artifact {
    /// Every package in the Rust workspace.
    Rust,
    /// The Python wheel in `target/glu/wheels`.
    Python,
    /// The JavaScript package in `target/glu/js`.
    Js,
    /// The proof components and their generator bindings.
    Proofs,
}

#[derive(Debug, snafu::Snafu, miette::Diagnostic)]
#[snafu(crate_root(covalence_lib_error::snafu))]
enum Error {
    #[snafu(display("could not start command: {source}"))]
    Spawn { source: io::Error },
    #[snafu(display("project artifact operation failed: {source}"))]
    Filesystem { source: io::Error },
    #[snafu(display("could not read Cargo workspace metadata: {source}"))]
    Metadata { source: serde_json::Error },
    #[snafu(display("Cargo reported a manifest without a parent directory: {manifest}"))]
    ManifestPath { manifest: String },
    #[snafu(display("expected one built Python wheel, found {count}"))]
    WheelCount { count: usize },
    #[snafu(display("Cargo.lock does not pin one {package} version"))]
    Locked { package: &'static str },
    #[snafu(display("crates/js/package.json does not give the workspace version {version}"))]
    PackageVersion { version: &'static str },
    #[snafu(display(
        "npm package contents differ from package.json (missing: {missing:?}, unexpected: {unexpected:?})"
    ))]
    Packed {
        missing: Vec<String>,
        unexpected: Vec<String>,
    },
    #[snafu(display("package.json {key} {entry:?} must appear in its files list"))]
    EntryPoint { key: &'static str, entry: String },
    #[snafu(display("could not read the JavaScript package manifest: {source}"))]
    Manifest { source: serde_json::Error },
    #[snafu(display("could not read the npm pack listing: {source}"))]
    PackListing { source: serde_json::Error },
    #[snafu(display("could not read the CI plan: {source}"))]
    PlanText { source: serde_json::Error },
    #[snafu(display("invalid CI plan: {message}"))]
    Plan { message: String },
    #[snafu(display("planned test binaries did not run: {missing}"))]
    NotRun { missing: String },
    #[snafu(display("{program} failed with {status}"))]
    Failed {
        program: &'static str,
        status: ExitStatus,
    },
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn subprocess(
    program: &'static str,
    executable: impl AsRef<OsStr>,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    cwd: &Path,
) -> Result<(), Error> {
    let mut command = Command::new(executable);
    if program == "pip" {
        command.env("PIP_CONFIG_FILE", "/dev/null");
    }
    command.args(args).current_dir(cwd);
    run_command(program, &mut command)
}

fn run_command(program: &'static str, command: &mut Command) -> Result<(), Error> {
    let status = command.status().context(SpawnSnafu)?;
    snafu::ensure!(status.success(), FailedSnafu { program, status });
    Ok(())
}

fn cargo_command() -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(root());
    command
}

fn cargo(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<(), Error> {
    run_command("Cargo", cargo_command().args(args))
}

/// Cargo's target directory: `CARGO_TARGET_DIR`, or `target` in the checkout.
fn target_dir() -> PathBuf {
    root().join(std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()))
}

fn artifacts() -> PathBuf {
    target_dir().join("glu")
}

fn artifact_lock() -> Result<fs::File, Error> {
    fs::create_dir_all(artifacts()).context(FilesystemSnafu)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(artifacts().join("task.lock"))
        .context(FilesystemSnafu)?;
    lock.lock().context(FilesystemSnafu)?;
    Ok(lock)
}

fn build_python(release: bool) -> Result<(), Error> {
    let wheels = artifacts().join("wheels");
    if wheels.exists() {
        fs::remove_dir_all(&wheels).context(FilesystemSnafu)?;
    }
    fs::create_dir_all(&wheels).context(FilesystemSnafu)?;
    let mut args: Vec<OsString> = [
        "build",
        "--locked",
        "--manifest-path",
        "crates/python/Cargo.toml",
        "--interpreter",
        "python3",
        "--out",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    args.push(wheels.into_os_string());
    if release {
        args.push("--release".into());
    }
    subprocess("maturin", "maturin", args, &root())
}

/// Installs the built wheel and the test requirements in a new virtual
/// environment. Returns its interpreter and directory.
fn install_python() -> Result<(PathBuf, PathBuf), Error> {
    let wheels = fs::read_dir(artifacts().join("wheels"))
        .context(FilesystemSnafu)?
        .collect::<Result<Vec<_>, _>>()
        .context(FilesystemSnafu)?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|s| s == "whl"))
        .collect::<Vec<_>>();
    snafu::ensure!(
        wheels.len() == 1,
        WheelCountSnafu {
            count: wheels.len()
        }
    );
    let venv = artifacts().join("python-test");
    // Rust removes a final symlink itself; Python's --clear can follow it.
    if venv.symlink_metadata().is_ok() {
        fs::remove_dir_all(&venv).context(FilesystemSnafu)?;
    }
    let has_test_tools = Command::new("python3")
        .args([
            "-I",
            "-c",
            "from importlib.util import find_spec; import sys; \
             sys.exit(not (sys.prefix == sys.base_prefix and \
             all(map(find_spec, ('pytest', 'mypy', 'pytest_benchmark')))))",
        ])
        .current_dir(root())
        .status()
        .context(SpawnSnafu)?
        .success();
    let mut create = Command::new("python3");
    create.args(["-I", "-m", "venv"]).arg(&venv);
    if has_test_tools {
        // The pinned Nix interpreter supplies the test dependencies offline.
        create.arg("--system-site-packages");
    }
    run_command("Python", create.current_dir(root()))?;
    let python = venv.join("bin/python");
    subprocess(
        "pip",
        &python,
        [
            OsStr::new("-I"),
            OsStr::new("-m"),
            OsStr::new("pip"),
            OsStr::new("--isolated"),
            OsStr::new("--disable-pip-version-check"),
            OsStr::new("install"),
            OsStr::new("--no-index"),
            OsStr::new("--no-deps"),
            OsStr::new("--force-reinstall"),
            wheels[0].as_os_str(),
        ],
        &venv,
    )?;
    if !has_test_tools {
        run_command(
            "pip",
            Command::new(&python)
                .args([
                    "-I",
                    "-m",
                    "pip",
                    "--disable-pip-version-check",
                    "install",
                    "--require-hashes",
                    "--only-binary=:all:",
                    "-r",
                ])
                .arg(root().join("crates/python/requirements-test.txt"))
                .current_dir(&venv),
        )?;
    }
    Ok((python, venv))
}

fn test_python() -> Result<(), Error> {
    let (python, venv) = install_python()?;
    run_command("Python tests", &mut pytest_command(&python, &venv, "tests"))?;
    // Run each benchmark once, without timing it.
    run_command(
        "Python benchmark tests",
        benchmark_command(&python, &venv).arg("--benchmark-disable"),
    )?;
    run_command(
        "Python unittest discovery",
        Command::new(&python)
            .args(["-I", "-m", "unittest", "discover", "-s"])
            .arg(root().join("crates/python/tests"))
            .arg("-t")
            .arg(root().join("crates/python"))
            .current_dir(&venv),
    )?;
    test_storage_interop(&python, &venv)
}

fn pytest_command(python: &Path, cwd: &Path, suite: &str) -> Command {
    let mut command = Command::new(python);
    command
        .args(["-I", "-m", "pytest", "-c"])
        .arg(root().join("crates/python/pyproject.toml"))
        .arg("-v")
        .arg(root().join("crates/python").join(suite))
        .env("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")
        .current_dir(cwd);
    command
}

/// Runs the Python benchmarks with the pytest-benchmark plugin.
fn benchmark_command(python: &Path, cwd: &Path) -> Command {
    let mut command = pytest_command(python, cwd, "benchmarks");
    command.args(["-p", "benchmark"]);
    command
}

/// Runs the standard Rust and Python benchmarks, then merges their results.
/// A Rust benchmark is standard if `cargo test` runs it too (`test = true`).
fn bench() -> Result<(), Error> {
    let results = artifacts().join("bench");
    if results.exists() {
        fs::remove_dir_all(&results).context(FilesystemSnafu)?;
    }
    fs::create_dir_all(results.join("criterion")).context(FilesystemSnafu)?;
    // Each benchmark runs in its package's directory, so needs a full path.
    let results = fs::canonicalize(&results).context(FilesystemSnafu)?;
    let criterion = results.join("criterion");
    let mut command = cargo_command();
    command.args(["bench", "--locked"]);
    for package in workspace_metadata()?.packages {
        for target in package.targets {
            if target.test && target.kind.iter().any(|kind| kind == "bench") {
                command.args(["-p", &package.name, "--bench", &target.name]);
            }
        }
    }
    timed("run Rust benchmarks", || {
        run_command(
            "Rust benchmarks",
            command
                .args(["--", "--noplot"])
                .env("CRITERION_HOME", &criterion),
        )
    })?;

    timed("build Python wheel", || build_python(true))?;
    let (python, venv) = install_python()?;
    let pytest = results.join("pytest.json");
    timed("run Python benchmarks", || {
        run_command(
            "Python benchmarks",
            benchmark_command(&python, &venv)
                .arg("--benchmark-json")
                .arg(&pytest),
        )
    })?;

    let report = results.join("bmf.json");
    run_command(
        "Benchmark report",
        Command::new("python3")
            .args(["-I", "-B"])
            .arg(root().join("tools/glu/bmf.py"))
            .arg("--criterion")
            .arg(&criterion)
            .arg("--pytest")
            .arg(&pytest)
            .arg("--output")
            .arg(&report)
            .current_dir(root()),
    )?;
    eprintln!("glu: wrote {}", report.display());
    Ok(())
}

fn test_storage_interop(python: &Path, cwd: &Path) -> Result<(), Error> {
    let target = target_dir();
    cargo([
        OsStr::new("build"),
        OsStr::new("--locked"),
        OsStr::new("-p"),
        OsStr::new("covalence-cas-sqlite"),
        OsStr::new("--example"),
        OsStr::new("storage_peer"),
        OsStr::new("--target-dir"),
        target.as_os_str(),
    ])?;
    let peer = fs::canonicalize(
        target
            .join("debug/examples")
            .join(format!("storage_peer{}", std::env::consts::EXE_SUFFIX)),
    )
    .context(FilesystemSnafu)?;
    run_command(
        "SQLite interoperability tests",
        pytest_command(python, cwd, "interop").env("COVALENCE_STORAGE_PEER", peer),
    )
}

/// The target the JavaScript package compiles for.
const WASM: &str = "wasm32-unknown-unknown";

/// The one version of `package` in `Cargo.lock`.
fn locked_version(package: &'static str) -> Result<String, Error> {
    let lock = fs::read_to_string(root().join("Cargo.lock")).context(FilesystemSnafu)?;
    version_in(&lock, package)
}

/// The one version of `package` in the text of a `Cargo.lock`, whatever its
/// line endings.
fn version_in(lock: &str, package: &'static str) -> Result<String, Error> {
    let name = format!("name = \"{package}\"");
    let mut versions = lock.split("[[package]]").filter_map(|entry| {
        let mut lines = entry.lines().map(str::trim).filter(|line| !line.is_empty());
        if lines.next()? != name {
            return None;
        }
        let version = lines
            .next()?
            .strip_prefix("version = \"")?
            .strip_suffix('"')?;
        Some(version.to_owned())
    });
    match (versions.next(), versions.next()) {
        (Some(version), None) => Ok(version),
        _ => LockedSnafu { package }.fail(),
    }
}

/// The wasm-bindgen command at the version `Cargo.lock` pins, installed
/// under the artifacts directory on first use.
fn wasm_bindgen() -> Result<PathBuf, Error> {
    let version = locked_version("wasm-bindgen")?;
    let tools = artifacts().join("tools");
    let command = tools
        .join("bin")
        .join(format!("wasm-bindgen{}", std::env::consts::EXE_SUFFIX));
    let installed = Command::new(&command)
        .arg("--version")
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .nth(1)
                    == Some(version.as_str())
        });
    if !installed {
        cargo([
            OsStr::new("install"),
            OsStr::new("--locked"),
            OsStr::new("wasm-bindgen-cli"),
            OsStr::new("--version"),
            OsStr::new(&format!("={version}")),
            OsStr::new("--root"),
            tools.as_os_str(),
        ])?;
    }
    Ok(command)
}

/// Whether `package.json` text gives the workspace version.
fn gives_workspace_version(manifest: &str) -> bool {
    manifest.contains(&format!("\"version\": \"{}\"", env!("CARGO_PKG_VERSION")))
}

fn build_js(release: bool) -> Result<(), Error> {
    let manifest = root().join("crates/js/package.json");
    let text = fs::read_to_string(&manifest).context(FilesystemSnafu)?;
    snafu::ensure!(
        gives_workspace_version(&text),
        PackageVersionSnafu {
            version: env!("CARGO_PKG_VERSION")
        }
    );
    let mut args = vec!["build", "--locked", "-p", "covalence-js", "--target", WASM];
    if release {
        args.push("--release");
    }
    cargo(args)?;
    let wasm = target_dir()
        .join(WASM)
        .join(if release { "release" } else { "debug" })
        .join("covalence_js.wasm");
    let package = artifacts().join("js");
    if package.exists() {
        fs::remove_dir_all(&package).context(FilesystemSnafu)?;
    }
    subprocess(
        "wasm-bindgen",
        wasm_bindgen()?,
        [
            OsStr::new("--target"),
            OsStr::new("web"),
            OsStr::new("--out-dir"),
            package.as_os_str(),
            wasm.as_os_str(),
        ],
        &root(),
    )?;
    for file in ["wasm.js", "wasm.d.ts"] {
        fs::copy(root().join("crates/js/src").join(file), package.join(file))
            .context(FilesystemSnafu)?;
    }
    fs::write(package.join("package.json"), text).context(FilesystemSnafu)?;
    Ok(())
}

/// Every `*.test.mjs` file in `crates/js/tests`, in name order.
fn js_tests() -> Result<Vec<PathBuf>, Error> {
    let mut tests = fs::read_dir(root().join("crates/js/tests"))
        .context(FilesystemSnafu)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .context(FilesystemSnafu)?;
    tests.retain(|path| {
        path.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.ends_with(".test.mjs"))
    });
    tests.sort();
    Ok(tests)
}

fn test_js() -> Result<(), Error> {
    run_command(
        "JavaScript tests",
        Command::new("node")
            .arg("--test")
            .args(js_tests()?)
            .env("COVALENCE_JS", artifacts().join("js"))
            .current_dir(root()),
    )
}

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct JsManifest {
    files: BTreeSet<String>,
    main: String,
    types: String,
}

/// The literal paths the JavaScript package ships.
fn js_package_files(manifest: &[u8]) -> Result<BTreeSet<String>, Error> {
    let JsManifest {
        mut files,
        main,
        types,
    } = serde_json::from_slice(manifest).context(ManifestSnafu)?;
    for (key, entry) in [("main", main), ("types", types)] {
        snafu::ensure!(files.contains(&entry), EntryPointSnafu { key, entry });
    }
    files.insert("package.json".into());
    Ok(files)
}

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct NpmPackage {
    filename: String,
    size: u64,
    shasum: String,
    files: Vec<NpmFile>,
}

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct NpmFile {
    path: String,
}

/// Checks the release tarball's file list and reports its checksum.
fn check_js_package() -> Result<(), Error> {
    let package = artifacts().join("js");
    let listed =
        js_package_files(&fs::read(package.join("package.json")).context(FilesystemSnafu)?)?;
    let output = Command::new("npm")
        .args(["pack", "--dry-run", "--json", "--ignore-scripts"])
        .arg(package)
        .current_dir(root())
        .stderr(std::process::Stdio::inherit())
        .output()
        .context(SpawnSnafu)?;
    snafu::ensure!(
        output.status.success(),
        FailedSnafu {
            program: "npm pack",
            status: output.status
        }
    );
    let [
        NpmPackage {
            filename,
            size,
            shasum,
            files,
        },
    ] = serde_json::from_slice(&output.stdout).context(PackListingSnafu)?;
    let packed: BTreeSet<_> = files.into_iter().map(|file| file.path).collect();
    snafu::ensure!(
        packed == listed,
        PackedSnafu {
            missing: listed.difference(&packed).cloned().collect::<Vec<_>>(),
            unexpected: packed.difference(&listed).cloned().collect::<Vec<_>>(),
        }
    );
    eprintln!("glu: npm would pack {filename} ({size} bytes, sha1 {shasum})");
    Ok(())
}

/// Tests the release build and checks the tarball npm would produce.
fn check_js_release() -> Result<(), Error> {
    timed("build JavaScript release package", || build_js(true))?;
    timed("test JavaScript release package", test_js)?;
    timed("check JavaScript package files", check_js_package)
}

fn build_proof_components(release: bool) -> Result<(), Error> {
    for (output, hol) in [
        ("target/glu/methane/swap.wasm", false),
        ("target/glu/hol/hol.wasm", true),
    ] {
        let mut args = vec!["scripts/proofs/build.py", "--output", output];
        if hol {
            args.push("--hol");
        }
        if release {
            args.push("--release");
        }
        subprocess("Proof component build", "python3", args, &root())?;
    }
    Ok(())
}

/// Builds the `only` artifact families, or all of them when `only` is empty.
fn build(release: bool, only: &[Artifact]) -> Result<(), Error> {
    let wanted = |artifact| only.is_empty() || only.contains(&artifact);
    if wanted(Artifact::Rust) {
        timed("build Rust workspace", || {
            let mut args = vec!["build", "--workspace", "--locked"];
            if release {
                args.push("--release");
            }
            cargo(args)
        })?;
    }
    if wanted(Artifact::Python) {
        timed("build Python wheel", || build_python(release))?;
    }
    if wanted(Artifact::Js) {
        timed("build JavaScript package", || build_js(release))?;
    }
    if wanted(Artifact::Proofs) {
        timed("build proof components", || build_proofs(release))?;
    }
    Ok(())
}

/// Builds the proof components and their generator bindings.
fn build_proofs(release: bool) -> Result<(), Error> {
    build_proof_components(release)?;
    subprocess(
        "Proof generator bindings",
        "python3",
        ["scripts/proofs/build_api.py"],
        &root(),
    )
}

/// Runs one step and reports its wall time on standard error, so CI logs
/// show where a run spent its time.
fn timed<T>(step: &str, run: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    let start = Instant::now();
    let result = run();
    let outcome = if result.is_ok() { "finished" } else { "failed" };
    eprintln!("glu: {step} {outcome} in {}", duration(start.elapsed()));
    result
}

/// A wall time as minutes and seconds, such as `3m 07s`, or seconds alone.
fn duration(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

fn check() -> Result<(), Error> {
    cargo(["fmt", "--all", "--", "--check"])?;
    cargo([
        "clippy",
        "--workspace",
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    // Consumers enable this feature for upstream conformance tests; nothing
    // here does, so lint it on its own.
    cargo([
        "clippy",
        "-p",
        "covalence-kv-object-store",
        "--all-targets",
        "--features",
        "integration",
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    cargo([
        "clippy",
        "-p",
        "covalence-js",
        "--target",
        WASM,
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    subprocess(
        "Changelog check",
        "python3",
        [
            OsStr::new("-I"),
            OsStr::new("-B"),
            root().join("tools/glu/check_changelog.py").as_os_str(),
        ],
        &root(),
    )
}

fn doc() -> Result<(), Error> {
    let flags =
        "-D warnings -D rustdoc::broken_intra_doc_links -D rustdoc::private_intra_doc_links";
    run_command(
        "Cargo",
        cargo_command()
            .args(["doc", "--no-deps", "--workspace", "--locked"])
            .env("RUSTDOCFLAGS", flags),
    )?;
    run_command(
        "Cargo",
        cargo_command()
            .args(["doc", "--no-deps", "-p", "covalence-js", "--locked"])
            .args(["--target", WASM])
            .env("RUSTDOCFLAGS", flags),
    )
}

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct WorkspaceMetadata {
    packages: Vec<PackageMetadata>,
}

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct PackageMetadata {
    name: String,
    manifest_path: String,
    publish: Option<Vec<String>>,
    #[serde(default)]
    targets: Vec<TargetMetadata>,
}

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct TargetMetadata {
    name: String,
    kind: Vec<String>,
    /// Whether `cargo test` runs the target.
    #[serde(default)]
    test: bool,
}

fn workspace_metadata() -> Result<WorkspaceMetadata, Error> {
    let output = cargo_command()
        .args(["metadata", "--no-deps", "--locked", "--format-version", "1"])
        .output()
        .context(SpawnSnafu)?;
    if !output.status.success() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return Err(Error::Failed {
            program: "Cargo",
            status: output.status,
        });
    }
    serde_json::from_slice(&output.stdout).context(MetadataSnafu)
}

fn package() -> Result<(), Error> {
    let metadata = workspace_metadata()?;

    // Dry-run verification can resolve already published versions. Patch those
    // dependencies to the checkout so the tarballs are checked together.
    let mut command = cargo_command();
    command.args([
        "publish",
        "--workspace",
        "--dry-run",
        "--locked",
        "--allow-dirty",
    ]);
    for package in metadata.packages {
        if package
            .publish
            .as_ref()
            .is_some_and(|registries| !registries.iter().any(|registry| registry == "crates-io"))
        {
            continue;
        }
        let directory =
            Path::new(&package.manifest_path)
                .parent()
                .ok_or_else(|| Error::ManifestPath {
                    manifest: package.manifest_path.clone(),
                })?;
        let path = serde_json::to_string(directory).context(MetadataSnafu)?;
        command
            .arg("--config")
            .arg(format!("patch.crates-io.{}.path={path}", package.name));
    }
    run_command("Cargo", &mut command)
}

/// The package selection and features of every workspace test run, so that
/// each shard builds the same test binaries as one `cargo test --workspace`.
const WORKSPACE_TESTS: [&str; 4] = [
    "--workspace",
    "--locked",
    "--features",
    "covalence-cas-vfs/sqlite-copy",
];

fn test_rust() -> Result<(), Error> {
    cargo(["test"].into_iter().chain(WORKSPACE_TESTS))?;
    test_variants(|_| true)
}

/// The packages `test_variants` also tests with other features.
const VARIANTS: [&str; 3] = [
    "covalence-blob-verify",
    "covalence-cas-kv",
    "covalence-cas-object-index",
];

/// Tests the feature variants of the packages `selected` accepts.
fn test_variants(selected: impl Fn(&str) -> bool) -> Result<(), Error> {
    if selected("covalence-cas-object-index") {
        cargo([
            "test",
            "--locked",
            "-p",
            "covalence-cas-object-index",
            "--features",
            "retention",
        ])?;
    }
    if selected("covalence-cas-kv") {
        let minimal = [
            "test",
            "-p",
            "covalence-cas-kv",
            "--locked",
            "--no-default-features",
        ];
        eprintln!("Testing KvCas with identity storage only");
        cargo(minimal)?;
        for codec in ["zstd", "deflate", "brotli"] {
            eprintln!("Testing KvCas with only the {codec} codec feature");
            cargo(minimal.into_iter().chain(["--features", codec]))?;
        }
    }
    if selected("covalence-blob-verify") {
        eprintln!("Testing covalence-blob-verify without Tokio");
        cargo([
            "test",
            "-p",
            "covalence-blob-verify",
            "--locked",
            "--no-default-features",
        ])?;
    }
    Ok(())
}

/// Runs one Rust test shard. Cargo builds what the shard's targets need with
/// the workspace's features, and a generated runner lets only the shard's
/// test binaries run; every one of them must run.
fn test_shard(shard: &Shard, known: &[plan::Test]) -> Result<(), Error> {
    if let Some(unknown) = shard
        .variants
        .iter()
        .find(|package| !VARIANTS.contains(&package.as_str()))
    {
        return PlanSnafu {
            message: format!("{unknown} has no feature variants"),
        }
        .fail();
    }
    if shard.proofs {
        build_proof_components(false)?;
    }
    if !shard.tests.is_empty() {
        let runner = plan::Runner::write(&artifacts(), &shard.tests, known)?;
        let mut command = cargo_command();
        command
            .arg("test")
            .args(WORKSPACE_TESTS)
            .args(plan::target_filters(&shard.tests)?)
            .arg("--config")
            .arg(runner.config())
            .env("GLU_SHARD_LOG", runner.log());
        run_command("Cargo", &mut command)?;
        runner.check()?;
    }
    if shard.doc {
        cargo(["test"].into_iter().chain(WORKSPACE_TESTS).chain(["--doc"]))?;
    }
    if shard.examples {
        cargo(["build"].into_iter().chain(WORKSPACE_TESTS).chain([
            "--profile",
            "test",
            "--examples",
        ]))?;
    }
    test_variants(|package| shard.variants.iter().any(|name| name == package))
}

/// Runs one job of a CI plan.
fn ci_job(plan: &Plan, job: Job, shard: Option<&str>) -> Result<(), Error> {
    let shard = plan.select(job, shard)?;
    match job {
        Job::Lint => check(),
        Job::Doc => {
            doc()?;
            package()
        }
        Job::Build => {
            cargo(["build", "--workspace", "--locked"])?;
            if plan.proofs() {
                build_proofs(false)?;
            }
            Ok(())
        }
        Job::Python => {
            build_python(false)?;
            test_python()
        }
        Job::Js => {
            timed("build JavaScript package", || build_js(false))?;
            timed("test JavaScript", test_js)?;
            check_js_release()
        }
        Job::Rust => test_shard(shard.expect("the Rust job selects a shard"), plan.known()),
    }
}

fn test() -> Result<(), Error> {
    timed("build proof components", || build_proof_components(false))?;
    timed("test Rust", test_rust)?;
    timed("build Python wheel", || build_python(false))?;
    timed("test Python", test_python)?;
    timed("build JavaScript package", || build_js(false))?;
    timed("test JavaScript", test_js)
}

fn run(task: Task) -> Result<(), Error> {
    // Coordinate the wheel, the JavaScript package, the installed tools and
    // the test environment across simultaneous glu tasks.
    let _lock = if matches!(
        &task,
        Task::Build { .. } | Task::Test | Task::Bench | Task::Ci { .. }
    ) {
        Some(artifact_lock()?)
    } else {
        None
    };
    match task {
        Task::Build { release, only } => build(release, &only),
        Task::Test => test(),
        Task::Bench => bench(),
        Task::Check => check(),
        Task::Fmt => cargo(["fmt", "--all"]),
        Task::Doc => doc(),
        Task::Package => package(),
        Task::Ci {
            plan: Some(plan),
            job: Some(job),
            shard,
        } => timed("ci job", || {
            ci_job(&Plan::read(&plan)?, job, shard.as_deref())
        }),
        Task::Ci { .. } => timed("ci", || {
            // Step times depend on the parallelism the machine offers.
            if let Ok(cpus) = std::thread::available_parallelism() {
                eprintln!("glu: ci running with {cpus} CPUs available");
            }
            timed("check", check)?;
            timed("doc", doc)?;
            timed("package", package)?;
            build(false, &[])?;
            timed("test Rust", test_rust)?;
            timed("test Python", test_python)?;
            timed("test JavaScript", test_js)?;
            check_js_release()
        }),
        Task::Cargo { args } => cargo(args),
    }
}

fn failure_code(error: &Error) -> u8 {
    if let Error::Failed { status, .. } = error {
        if let Some(code) = status.code() {
            return u8::try_from(code).unwrap_or(1);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return u8::try_from(128 + signal).unwrap_or(1);
            }
        }
    }
    1
}

fn main() -> ExitCode {
    match run(Cli::parse().task) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let code = failure_code(&error);
            eprintln!("{:?}", miette::Report::new(error));
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn js_package_files_requires_a_manifest_and_its_entry_points() {
        assert!(matches!(
            js_package_files(br#"{"files": ["#),
            Err(Error::Manifest { .. })
        ));
        for key in ["main", "types"] {
            let mut manifest = serde_json::json!({
                "files": ["binding.js", "binding.d.ts"],
                "main": "binding.js",
                "types": "binding.d.ts",
            });
            manifest[key] = "package.json".into();
            assert!(matches!(js_package_files(manifest.to_string().as_bytes()),
                    Err(Error::EntryPoint { key: actual, entry })
                        if actual == key && entry == "package.json"));
        }
    }

    #[test]
    fn the_package_version_is_the_workspace_version() {
        let manifest = fs::read_to_string(root().join("crates/js/package.json")).unwrap();
        assert!(gives_workspace_version(&manifest));
        assert!(!gives_workspace_version(r#"{ "version": "0.0.0" }"#));
    }

    #[test]
    fn lock_versions_parse_with_either_line_ending() {
        let lock = "[[package]]\nname = \"a\"\nversion = \"1.2.3\"\n\n[[package]]\nname = \"ab\"\nversion = \"9.9.9\"\n";
        assert_eq!(version_in(lock, "a").unwrap(), "1.2.3");
        assert_eq!(
            version_in(&lock.replace('\n', "\r\n"), "a").unwrap(),
            "1.2.3"
        );
        let twice = format!("{lock}[[package]]\nname = \"a\"\nversion = \"2.0.0\"\n");
        assert!(matches!(version_in(&twice, "a"), Err(Error::Locked { .. })));
    }

    #[test]
    fn locked_versions_come_from_cargo_lock() {
        let version = locked_version("wasm-bindgen").unwrap();
        assert!(version.starts_with("0.2."), "{version}");
        assert!(matches!(
            locked_version("no-such-package"),
            Err(Error::Locked { .. })
        ));
    }

    #[test]
    fn durations_show_seconds_or_minutes_and_seconds() {
        assert_eq!(duration(Duration::from_millis(4_250)), "4.2s");
        assert_eq!(duration(Duration::from_secs(59)), "59.0s");
        assert_eq!(duration(Duration::from_secs(60)), "1m 00s");
        assert_eq!(duration(Duration::from_secs(3_727)), "62m 07s");
    }

    #[test]
    fn cargo_preserves_flags_spaces_and_separator() {
        let cli = Cli::try_parse_from([
            "glu",
            "cargo",
            "test",
            "--package",
            "two words",
            "--",
            "--exact",
            "a test",
        ])
        .unwrap();
        let Task::Cargo { args } = cli.task else {
            panic!("expected Cargo task");
        };
        assert_eq!(
            args,
            ["test", "--package", "two words", "--", "--exact", "a test"]
        );
    }
}
