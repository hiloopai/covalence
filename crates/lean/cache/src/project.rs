use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use covalence_kv_trait::Kv;
use covalence_lib_serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    error::{Error, IoResult, Result, encode, invalid, json},
    gc, mapping,
    modules::Index,
    pool,
    toolchain::Lean,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Identity {
    pub scope: String,
    pub revision: String,
}

#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Receipt {
    pub identity: Identity,
    /// The SHA-256 of each recorded package's Lake mapping.
    pub packages: BTreeMap<String, String>,
    pub artifacts: PathBuf,
    /// The Lake targets the build checked.
    pub targets: Vec<String>,
    /// Git dependencies whose mapping is the pool's map of their pin, which
    /// already held everything the build used; `put` leaves them as they are.
    #[serde(default)]
    pub pooled: BTreeSet<String>,
}

/// Where a package's sources, and so its revision pointer, come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// The root, or a path dependency: this repository at `HEAD`.
    Repository,
    /// A Git dependency, pinned by the manifest.
    Git { repository: String, commit: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Package {
    pub name: String,
    pub source: Source,
    /// The package's directory, relative to the root.
    pub dir: PathBuf,
}

pub(crate) struct Project {
    pub root: PathBuf,
    pub repository: String,
    /// The workspace's folder in the repository, empty for its root. A
    /// repository can hold several Lake workspaces; each keeps its own
    /// revision maps, module indexes and seeds.
    pub workspace: String,
    pub record: PathBuf,
    /// The Lake this command runs, which waits for its toolchain.
    pub lean: Lean,
}

/// `LAKE_CACHE_DIR`, else `$XDG_CACHE_HOME/lake`, else `~/.cache/lake`.
pub(crate) fn host_cache_dir() -> Option<PathBuf> {
    env::var_os("LAKE_CACHE_DIR")
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
        .or_else(default_cache_dir)
}

fn default_cache_dir() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map(|home| home.join("lake"))
}

/// A manifest package name as Lake's `--package` and cache directories spell
/// it: without the `«»` quotes Lean puts around names that are not identifiers.
pub(crate) fn package_name(name: &str) -> &str {
    name.strip_prefix('«')
        .and_then(|name| name.strip_suffix('»'))
        .unwrap_or(name)
}

/// The repository path of a Git URL: `owner/name` on GitHub, else the host
/// followed by the path.
pub(crate) fn repository_of(url: &str) -> Result<String> {
    let rest = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .trim_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let path = rest.strip_prefix("github.com/").unwrap_or(rest);
    mapping::segment_path(path)?;
    Ok(path.to_owned())
}

pub(crate) fn run(program: &'static str, command: &mut Command) -> Result<()> {
    let status = command.status().operation(format!("start {program}"))?;
    if !status.success() {
        return Err(Error::Process { program, status });
    }
    Ok(())
}

pub(crate) fn output(program: &'static str, command: &mut Command) -> Result<String> {
    let result = command
        .stderr(Stdio::inherit())
        .output()
        .operation(format!("start {program}"))?;
    if !result.status.success() {
        return Err(Error::Process {
            program,
            status: result.status,
        });
    }
    String::from_utf8(result.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| invalid(format!("{program} returned non-UTF-8 output")))
}

pub(crate) fn digest(path: &Path) -> Result<String> {
    let mut file = File::open(path).operation(format!("open {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).operation("hash cache metadata")?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(data_encoding::HEXLOWER.encode(&hash.finalize()))
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            operation: format!("remove {}", path.display()),
            source,
        }),
    }
}

/// Run `command` without the `AWS_*` variables among `inherited`, this
/// process's environment.
///
/// Lake and the lakefiles it runs get no AWS credentials, nor a way to find
/// them: this process serves every pool request of theirs
/// (`outputs::Service`).
pub(crate) fn without_aws(
    command: &mut Command,
    inherited: impl IntoIterator<Item = std::ffi::OsString>,
) {
    for name in inherited {
        if name.to_str().is_some_and(|name| name.starts_with("AWS_")) {
            command.env_remove(name);
        }
    }
}

impl Project {
    /// Lake in this project, once its toolchain is ready, with
    /// `LAKE_CACHE_DIR` defaulting to `$XDG_CACHE_HOME/lake`, else
    /// `~/.cache/lake`, instead of Lake's per-toolchain directory, so CI can
    /// save one host-wide cache.
    pub fn lake(&self) -> Result<Command> {
        self.lean.ready(&self.root)?;
        let mut command = Command::new(self.lean.program());
        command.current_dir(&self.root);
        without_aws(&mut command, env::vars_os().map(|(name, _)| name));
        if let Some(directory) = host_cache_dir() {
            command.env("LAKE_CACHE_DIR", directory);
        }
        // A restored module's files live in the artifact cache. Lake links
        // only its `.ilean` into the package's `.lake/build` unless it
        // restores all artifacts, and tools that run `lean` on that folder
        // need the rest. Every package that does not set
        // `restoreAllArtifacts` itself inherits this.
        if env::var_os("LAKE_RESTORE_ARTIFACTS").is_none() {
            command.env("LAKE_RESTORE_ARTIFACTS", "true");
        }
        Ok(command)
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        output(
            "git",
            Command::new("git").current_dir(&self.root).args(args),
        )
    }

    pub fn clean(&self) -> Result<()> {
        if !self.git(&["status", "--porcelain"])?.is_empty() {
            return Err(invalid(
                "cache recording/publication requires a clean source tree",
            ));
        }
        Ok(())
    }

    /// The workspace's packages from its manifest: the root first.
    pub fn packages(&self) -> Result<Vec<Package>> {
        let manifest: serde_json::Value =
            json(&fs::read(self.root.join("lake-manifest.json")).operation("read Lake manifest")?)?;
        let name_of = |value: &serde_json::Value| {
            let name = package_name(
                value["name"]
                    .as_str()
                    .ok_or_else(|| invalid("Lake manifest package has no name"))?,
            );
            mapping::segment_path(name)?;
            Ok(name.to_owned())
        };
        let mut packages = vec![Package {
            name: name_of(&manifest)?,
            source: Source::Repository,
            dir: PathBuf::new(),
        }];
        let packages_dir = Path::new(manifest["packagesDir"].as_str().unwrap_or(".lake/packages"));
        for package in manifest["packages"]
            .as_array()
            .ok_or_else(|| invalid("Lake manifest has no package list"))?
        {
            let name = name_of(package)?;
            let (source, dir) = match package["type"].as_str() {
                Some("path") => (
                    Source::Repository,
                    PathBuf::from(
                        package["dir"]
                            .as_str()
                            .ok_or_else(|| invalid("Lake manifest path package has no dir"))?,
                    ),
                ),
                Some("git") => {
                    let commit = package["rev"].as_str().unwrap_or_default();
                    if !mapping::hex(commit, 40) {
                        return Err(invalid("Lake manifest pins a non-commit revision"));
                    }
                    let dir = packages_dir.join(&name);
                    (
                        Source::Git {
                            repository: repository_of(package["url"].as_str().unwrap_or_default())?,
                            commit: commit.to_owned(),
                        },
                        match package["subDir"].as_str() {
                            Some(sub) => dir.join(sub),
                            None => dir,
                        },
                    )
                }
                _ => return Err(invalid("unsupported Lake manifest package type")),
            };
            packages.push(Package { name, source, dir });
        }
        Ok(packages)
    }

    /// The repository, followed by the workspace's folder unless it is the
    /// root: the name this workspace's own builds and seeds are kept under.
    /// A second workspace's path dependency on the root, such as
    /// `../..`, then never overwrites the root workspace's map of it.
    pub fn namespace(&self) -> String {
        if self.workspace.is_empty() {
            self.repository.clone()
        } else {
            format!("{}/{}", self.repository, self.workspace)
        }
    }

    /// The workspace folder of `root` in its Git repository, empty at the
    /// root.
    pub fn workspace_of(root: &Path) -> Result<String> {
        let prefix = output(
            "git",
            Command::new("git")
                .current_dir(root)
                .args(["rev-parse", "--show-prefix"]),
        )?;
        let workspace = prefix.trim_end_matches('/').to_owned();
        if !workspace.is_empty() {
            mapping::segment_path(&workspace)?;
        }
        Ok(workspace)
    }

    /// The pool key of `package`'s revision pointer at `commit` of this
    /// repository, or at its own pin.
    pub fn revision_key(&self, scope: &str, package: &Package, commit: &str) -> Result<String> {
        match &package.source {
            Source::Repository => {
                pool::revision_key(scope, &self.namespace(), commit, &package.name)
            }
            Source::Git { repository, commit } => {
                pool::revision_key(scope, repository, commit, &package.name)
            }
        }
    }

    /// The pool key of `package`'s module index at `commit` of this
    /// repository, or at its own pin.
    pub fn modules_key(&self, scope: &str, package: &Package, commit: &str) -> Result<String> {
        match &package.source {
            Source::Repository => {
                pool::modules_key(scope, &self.namespace(), commit, &package.name)
            }
            Source::Git { repository, commit } => {
                pool::modules_key(scope, repository, commit, &package.name)
            }
        }
    }

    /// Where `build` records `package`'s module index.
    pub fn modules(&self, package: &str) -> PathBuf {
        self.record.join("modules").join(format!("{package}.json"))
    }

    /// Lake's cache directory, which every worktree on this host shares
    /// unless `LAKE_CACHE_DIR` says otherwise.
    pub fn cache_dir(&self) -> Result<PathBuf> {
        // Every Lake this tool runs gets this directory (see `lake`), so
        // there is no need to ask Lake.
        let directory = host_cache_dir().ok_or_else(|| invalid("Lake has no cache directory"))?;
        let artifacts = directory.join("artifacts");
        fs::create_dir_all(&artifacts).operation("create Lake artifact directory")?;
        artifacts
            .parent()
            .ok_or_else(|| invalid("Lake cache directory has no parent"))?
            .canonicalize()
            .operation("locate Lake cache directory")
    }

    /// The commits to try for this repository's published builds: those
    /// [`COMMITS`] names, else `HEAD` then its ancestors, newest first. Every
    /// parent is walked: a branch that merged `main` in holds `main`'s newest
    /// commits as second parents.
    pub fn ancestors(&self) -> Result<Vec<String>> {
        if let Some(named) = env::var_os(COMMITS) {
            let named = named
                .into_string()
                .map_err(|_| invalid(format!("{COMMITS} is not UTF-8")))?;
            return named_commits(&named);
        }
        let list = self.git(&["rev-list", &format!("--max-count={ANCESTORS}"), "HEAD"])?;
        list.lines()
            .map(|commit| {
                if !mapping::hex(commit, 40) {
                    return Err(invalid("expected 40-digit Git revisions"));
                }
                Ok(commit.to_owned())
            })
            .collect()
    }

    /// The commit this checkout's build is recorded and published under:
    /// [`COMMIT`]'s, else `HEAD`.
    pub fn commit(&self) -> Result<String> {
        let named = env::var_os(COMMIT)
            .map(|named| {
                named
                    .into_string()
                    .map_err(|_| invalid(format!("{COMMIT} is not UTF-8")))
            })
            .transpose()?;
        self.commit_named(named.as_deref())
    }

    /// `named`, which must hold `HEAD`'s tree where this checkout has it,
    /// else `HEAD`.
    fn commit_named(&self, named: Option<&str>) -> Result<String> {
        let Some(named) = named else {
            let head = self.git(&["rev-parse", "HEAD"])?;
            if !mapping::hex(&head, 40) {
                return Err(invalid("expected a 40-digit Git revision"));
            }
            return Ok(head);
        };
        if !mapping::hex(named, 40) {
            return Err(invalid(format!(
                "{COMMIT} names a 40-digit lowercase Git revision, not {named:?}"
            )));
        }
        // A remote build's checkout lacks the commit; the caller vouches
        // for its tree there.
        if let Ok(tree) = self.git(&["rev-parse", "--verify", "-q", &format!("{named}^{{tree}}")])
            && tree != self.git(&["rev-parse", "HEAD^{tree}"])?
        {
            return Err(invalid(format!(
                "{COMMIT} {named} holds another tree than HEAD"
            )));
        }
        Ok(named.to_owned())
    }

    pub fn identity(&self) -> Result<Identity> {
        self.identity_with_version().map(|(identity, _)| identity)
    }

    /// Return the Lean version used for this scope so a build manifest can
    /// name the same toolchain without starting Lake again. Never carry it
    /// across a build or a receipt check.
    pub(crate) fn identity_with_version(&self) -> Result<(Identity, String)> {
        if !self.repository.is_empty() {
            mapping::segment_path(&self.repository)?;
        }
        let mut hash = Sha256::new();
        hash.update(pool::FORMAT.as_bytes());
        hash.update([0]);
        // A toolchain still arriving from the pool needs no Lean to name.
        let (version, leantar) = match self.lean.predicted()? {
            Some(predicted) => predicted,
            None => {
                // Elan selects the toolchain from the project's cwd. Give each
                // probe its own empty Lake directory, not the workspace.
                let query = |flag: &str| {
                    let empty =
                        tempfile::tempdir().operation("create toolchain query directory")?;
                    output(
                        "Lean",
                        self.lake()?
                            .arg("--dir")
                            .arg(empty.path())
                            .args(["env", "lean", flag]),
                    )
                };
                // Neither probe needs the other's output. Join both even on
                // failure and keep reporting a version error first.
                let (version, sysroot) = std::thread::scope(|threads| {
                    let prefix = threads.spawn(|| query("--print-prefix"));
                    let version = query("--version");
                    (version, prefix.join().unwrap_or(Err(Error::Worker)))
                });
                let version = version?;
                let sysroot = sysroot?;
                let leantar = Path::new(&sysroot)
                    .join("bin/leantar")
                    .with_extension(env::consts::EXE_EXTENSION);
                (version, leantar)
            }
        };
        hash.update(version.as_bytes());
        // Patched and stock leantar both write `LTR4` and report the same
        // version, and stock leantar decodes the patched opcodes 0xa0 and
        // 0xb0 as constructors instead of rejecting them. Only the
        // executable identifies the codec.
        hash.update(b"\0leantar\0");
        hash.update(digest(&leantar)?);
        let revision = self.commit()?;
        let arch = env::consts::ARCH;
        let os = match env::consts::OS {
            "macos" => "darwin",
            os => os,
        };
        let scope = format!(
            "{os}-{arch}/{}",
            data_encoding::HEXLOWER.encode(&hash.finalize())
        );
        let toolchain = match fs::read_to_string(self.root.join("lean-toolchain")) {
            Ok(toolchain) => Some(toolchain),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(Error::Io {
                    operation: "read Lean toolchain".into(),
                    source,
                });
            }
        };
        gc::record_use(
            &self.cache_dir()?,
            &scope,
            toolchain.as_deref().map(str::trim),
        )?;
        Ok((Identity { scope, revision }, version))
    }

    pub fn mapping(&self, package: &str) -> PathBuf {
        self.record
            .join("packages")
            .join(format!("{package}.jsonl"))
    }

    /// A restore replaces this checkout's build, so an earlier `build`'s
    /// receipt no longer describes it. Left in place, it fails every later
    /// `put` here once the tree changes, and with it the outputs that `put`
    /// would publish by input hash.
    pub fn forget_receipt(&self) -> Result<()> {
        remove(&self.record.join("success.json"))?;
        remove(&self.published())
    }

    /// Run one strict build, then record each package's outputs: the
    /// repository's own packages always, and Git dependencies that `skip`
    /// does not exclude.
    pub fn build(&self, kv: &Arc<dyn Kv>, targets: &[String]) -> Result<()> {
        let receipt = self.record.join("success.json");
        remove(&receipt)?;
        remove(&self.build_manifest())?;
        remove(&self.published())?;
        let packages_dir = self.record.join("packages");
        for directory in [&packages_dir, &self.record.join("modules")] {
            if directory.exists() {
                fs::remove_dir_all(directory).operation("remove prior build records")?;
            }
        }
        fs::create_dir_all(&packages_dir).operation("create build record directory")?;
        self.clean()?;
        let (identity, version) = self.identity_with_version()?;
        let packages = self.packages()?;
        // A commit published with this tree's build needs no second record.
        let root = self.revision_key(&identity.scope, &packages[0], &identity.revision)?;
        if crate::storage::pointer(&**kv, &root)?.is_some()
            && let Some(manifest) =
                crate::builds::find(self, &**kv, &identity.scope, &version, targets)?
        {
            let artifacts = self.cache_dir()?.join("artifacts");
            if manifest.present(&artifacts)? && manifest.place(self, &packages, &artifacts)? {
                println!(
                    "Lake cache: {} is published with this build already; nothing to record",
                    identity.revision
                );
                return crate::atomic::write(
                    &self.published(),
                    &identity.revision,
                    "record the published commit",
                );
            }
        }
        crate::builds::forget(self)?;
        let mut recorded = BTreeMap::new();
        let mut pooled = BTreeSet::new();
        for (index, package) in packages.iter().enumerate() {
            let mapping = self.mapping(&package.name);
            let build = self.root.join(&package.dir).join(".lake/build");
            // The root build checked every package; a dependency's replay
            // only records its outputs, which the pool may hold already.
            if index > 0
                && let Some(rows) =
                    crate::modules::pooled_mapping(self, kv, &identity.scope, package)?
            {
                mapping::write(&mapping, &rows)?;
                Index::record(&build, &mapping)?.save(&self.modules(&package.name))?;
                recorded.insert(package.name.clone(), digest(&mapping)?);
                pooled.insert(package.name.clone());
                continue;
            }
            let mut command = self.lake()?;
            crate::outputs::lookups(&mut command, self, &identity.scope)?;
            // The bundled overlay records a module without an archive as its
            // outputs, instead of packing one: restores take either.
            command
                .args(["build", "--wfail", "-o"])
                .arg(&mapping)
                .env("LAKE_ARTIFACT_CACHE", "true")
                .env("LAKE_OUTPUTS_UNPACKED", "1");
            // The first build checks everything; later ones only replay
            // traces to record another package's outputs.
            if index > 0 {
                command.args(["--package", &package.name]);
            }
            run("Lake build", command.args(targets))?;
            let artifacts = self.cache_dir()?.join("artifacts");
            record_outputs(&mapping, &build, &artifacts)?.save(&self.modules(&package.name))?;
            recorded.insert(package.name.clone(), digest(&mapping)?);
        }
        self.clean()?;
        let (checked, version) = self.identity_with_version()?;
        if checked != identity || self.packages()? != packages {
            return Err(invalid("build identity changed while checking"));
        }
        let artifacts = self.cache_dir()?.join("artifacts");
        for package in recorded.keys().filter(|package| !pooled.contains(*package)) {
            mapping::check_artifacts(&self.mapping(package), &artifacts)?;
        }
        if let Some(change) = crate::builds::changed(self)? {
            println!("Lake cache: no build manifest: {change} differs from the commit");
        } else if let Some(tree) = crate::builds::tree(self)?
            && let Some(manifest) = crate::builds::Manifest::record(
                self,
                &packages,
                &artifacts,
                crate::builds::lake_for_version(&version)?,
                tree,
                targets,
            )?
        {
            manifest.save(&self.build_manifest())?;
        }
        if !pooled.is_empty() {
            println!(
                "Lake cache: recorded {} dependencies from the pool's maps of their pins without replaying them",
                pooled.len()
            );
        }
        let record = Receipt {
            identity,
            packages: recorded,
            artifacts,
            targets: targets.to_vec(),
            pooled,
        };
        crate::atomic::write(&receipt, encode(&record)?, "save successful build receipt")
    }

    /// Where `build` names the commit it found published already, which
    /// leaves `put` nothing to do.
    pub fn published(&self) -> PathBuf {
        self.record.join("published")
    }

    /// Where `build` records the manifest of the build folders it checked.
    pub fn build_manifest(&self) -> PathBuf {
        self.record.join("build.json")
    }

    /// Whether this checkout holds a recorded build `put` may publish under
    /// its commit: one found published already at `HEAD`, or a receipt of
    /// this clean tree, revision, platform and toolchain. A receipt of
    /// another tree or revision describes an earlier build in a reused
    /// checkout, not this one; `put` then publishes outputs only. A receipt
    /// of another platform or toolchain, or of this tree with a mapping
    /// changed since, still fails ([`receipt`]).
    pub fn recorded(&self) -> Result<bool> {
        if fs::read_to_string(self.published()).is_ok_and(|published| {
            self.commit()
                .is_ok_and(|commit| published.trim() == commit.trim())
        }) {
            return Ok(true);
        }
        let path = self.record.join("success.json");
        if !path.is_file() {
            return Ok(false);
        }
        let receipt: Receipt = json(&fs::read(&path).operation("read successful build receipt")?)?;
        let identity = self.identity()?;
        // This host's outputs belong to the scope it built them in; another
        // platform or toolchain since the build must not publish them.
        if receipt.identity.scope != identity.scope {
            return Err(invalid(
                "cache receipt does not match this platform and toolchain",
            ));
        }
        if !self.git(&["status", "--porcelain"])?.is_empty() {
            println!(
                "Lake cache: the tree changed since the recorded build; publishing outputs only"
            );
            return Ok(false);
        }
        if receipt.identity.revision != identity.revision {
            println!(
                "Lake cache: the recorded build is of another revision; publishing outputs only"
            );
            return Ok(false);
        }
        self.receipt().map(|_| true)
    }

    pub fn receipt(&self) -> Result<Receipt> {
        self.clean()?;
        let receipt: Receipt = json(
            &fs::read(self.record.join("success.json"))
                .operation("read successful build receipt")?,
        )?;
        if receipt.identity != self.identity()? {
            return Err(invalid(
                "cache receipt does not match this revision, platform and toolchain",
            ));
        }
        for (package, sha256) in &receipt.packages {
            if *sha256 != digest(&self.mapping(package))? {
                return Err(invalid("cache mapping changed after successful build"));
            }
        }
        Ok(receipt)
    }
}

// A later trace can add an archive to a previously absent mapping row.
// Keep its possible replacement compact until we know we need it. Only
// round-trip strings, flags and lists of names; preserve arbitrary JSON
// (in particular numbers) directly.
enum Expected {
    Parsed(serde_json::Map<String, serde_json::Value>),
    Pending(Vec<u8>),
}

impl Expected {
    fn pending(outputs: serde_json::Map<String, serde_json::Value>) -> Result<Self> {
        use serde_json::Value;
        let simple = |v: &Value| {
            v.is_string()
                || v.is_boolean()
                || v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        };
        if outputs.values().all(simple) {
            Ok(Self::Pending(encode(&outputs)?))
        } else {
            Ok(Self::Parsed(outputs))
        }
    }

    fn unpack(self) -> Result<serde_json::Map<String, serde_json::Value>> {
        match self {
            Self::Parsed(outputs) => Ok(outputs),
            Self::Pending(bytes) => json(&bytes),
        }
    }
}

enum Output {
    Artifact(String),
    Module(Expected),
}

struct Trace {
    input: String,
    name: Option<String>,
    output: Option<Output>,
}

impl Trace {
    fn read(build: &Path, path: &Path, rows: &BTreeMap<String, String>) -> Result<Option<Self>> {
        use serde_json::Value;
        let Some((input, outputs)) = crate::modules::trace::record(path)? else {
            return Ok(None);
        };
        let output = match outputs {
            Value::String(name) if mapping::hex(&input, 16) && mapping::artifact_name(&name) => {
                Some(Output::Artifact(name))
            }
            Value::Object(mut outputs) => {
                outputs.remove("l");
                match rows.get(&input) {
                    Some(row) if !row.starts_with('"') => None,
                    Some(_) => Some(Output::Module(Expected::Parsed(outputs))),
                    None => Some(Output::Module(Expected::pending(outputs)?)),
                }
            }
            _ => None,
        };
        Ok(Some(Self {
            input,
            name: Index::trace_name(build, path),
            output,
        }))
    }
}

/// Read ahead only on regular files. Reconcile in the original walk order.
fn scan_traces(
    build: &Path,
    rows: &mut BTreeMap<String, String>,
    mut apply: impl FnMut(&mut BTreeMap<String, String>, Trace),
) -> Result<()> {
    let (paths, regular) = files_with_kind(build, "trace")?;
    let workers = if regular && paths.len() >= 256 {
        // Disk-backed overlays contend on concurrent lookups sooner than tmpfs.
        let limit = if crate::storage::on_tmpfs(build) {
            4
        } else {
            2
        };
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(limit)
    } else {
        1
    };
    if workers == 1 {
        for path in paths {
            if let Some(trace) = Trace::read(build, &path, rows)? {
                apply(rows, trace);
            }
        }
        return Ok(());
    }
    // A batch can add only string rows, never replace an existing
    // row. Thus each reader can discard objects for known non-string
    // rows. Apply additions, duplicates and errors in walk order.
    let mut paths = paths.into_iter();
    while !paths.as_slice().is_empty() {
        let window: Vec<_> = paths.by_ref().take(1024).collect();
        let batches: Vec<_> = window.chunks(32).collect();
        let records = crate::storage::parallel_with(workers, &batches, |_, batch| {
            Ok(batch
                .iter()
                .map(|path| Trace::read(build, path, rows))
                .collect::<Result<Vec<_>>>())
        })?;
        for batch in records {
            for trace in batch?.into_iter().flatten() {
                apply(rows, trace);
            }
        }
    }
    Ok(())
}

/// Reconcile Lake's mapping and index its final inputs in one trace walk.
/// `-o` omits native outputs of platform-independent packages. Add those
/// present in the cache, and check archives against module traces before
/// deciding which inputs the index can advertise.
fn record_outputs(mapping: &Path, build: &Path, artifacts: &Path) -> Result<Index> {
    use serde_json::Value;

    let mut rows = mapping::outputs(mapping)?;
    let original = rows.len();
    let mut traced = BTreeMap::new();
    let mut index = Index::default();
    // Index::record starts inside these roots, while the full walk never
    // descends through symlinks. Keep that behavior for linked roots.
    let mut reindex =
        ["lib", "lib/lean", "ir"]
            .iter()
            .any(|dir| match build.join(dir).symlink_metadata() {
                Ok(meta) => !meta.is_dir(),
                Err(error) => error.kind() != io::ErrorKind::NotFound,
            });
    let apply = |rows: &mut BTreeMap<String, String>, trace: Trace| {
        let input = trace.input;
        if let Some(name) = trace.name {
            // Ambiguous names need the indexer's original traversal order.
            reindex |= index.modules.insert(name, input.clone()).is_some();
        }
        match trace.output {
            Some(Output::Artifact(name))
                if !rows.contains_key(&input) && artifacts.join(&name).is_file() =>
            {
                rows.insert(input, Value::String(name).to_string());
            }
            Some(Output::Module(expected)) => {
                traced.insert(input, expected);
            }
            _ => {}
        }
    };
    scan_traces(build, &mut rows, apply)?;
    let added = original != rows.len();
    let repaired = check_archive_rows(&mut rows, traced, artifacts)?;
    if added || repaired {
        mapping::write(mapping, &rows)?;
    }
    if reindex {
        return Index::record(build, mapping);
    }
    index.modules.retain(|_, input| rows.contains_key(input));
    Ok(index)
}

/// Hold every archive Lake recorded to the outputs its module's trace names.
/// Lake records the archive it finds in a module's build folder, even after
/// restoring that module's files for a new input, so a recording can pair
/// an input with an archive of another build. A host that later restores the
/// input unpacks that archive under it and builds against its files. A row
/// whose archive holds other outputs than the trace for its input takes the
/// trace's outputs instead, or is left out when they are not all in Lake's
/// cache; a row without such a trace stays.
fn check_archive_rows(
    rows: &mut BTreeMap<String, String>,
    traced: BTreeMap<String, Expected>,
    artifacts: &Path,
) -> Result<bool> {
    // Checking one archive decodes the entire module, including all three
    // olean parts. Bound the number in memory independently of transfer I/O.
    const CHECK_WORKERS: usize = 4;
    struct Check {
        input: String,
        archive: String,
        expected: serde_json::Map<String, serde_json::Value>,
    }
    let mut checks = Vec::new();
    for (input, expected) in traced {
        if let Some(row) = rows.get(&input)
            && let Ok(archive) = serde_json::from_str::<String>(row)
            && archive.ends_with(".ltar")
        {
            checks.push(Check {
                input,
                archive,
                expected: expected.unpack()?,
            });
        }
    }
    let matches = |check: &Check| {
        fs::read(artifacts.join(&check.archive))
            .ok()
            .and_then(|bytes| crate::archives::outputs(&bytes, &check.archive).ok())
            .is_some_and(|held| held == check.expected)
    };
    // Small recordings do not amortize a pool per package on busy hosts.
    let verified = if checks.len() < 64 {
        checks.iter().map(matches).collect()
    } else {
        crate::storage::parallel_with(CHECK_WORKERS, &checks, |_, check| Ok(matches(check)))?
    };

    // Apply repairs in input order, including validation of substitutes.
    let (mut replaced, mut dropped) = (0, 0);
    for (check, valid) in checks.into_iter().zip(verified) {
        if valid {
            continue;
        }
        let input = check.input;
        let expected = serde_json::Value::Object(check.expected);
        if mapping::names(&expected)?
            .iter()
            .all(|name| artifacts.join(name).is_file())
        {
            rows.insert(input, expected.to_string());
            replaced += 1;
        } else {
            rows.remove(&input);
            dropped += 1;
        }
    }
    if replaced + dropped > 0 {
        println!(
            "Lake cache: {} recorded archives held other outputs than their module's trace: {replaced} take the trace's outputs, {dropped} are left out",
            replaced + dropped
        );
    }
    Ok(replaced + dropped > 0)
}

/// The files with `extension` under `directory`, if it exists.
pub(crate) fn files(directory: &Path, extension: &str) -> Result<Vec<PathBuf>> {
    Ok(files_with_kind(directory, extension)?.0)
}

/// Report whether every match is a regular file, without following links.
pub(crate) fn files_with_kind(directory: &Path, extension: &str) -> Result<(Vec<PathBuf>, bool)> {
    let mut regular = true;
    let mut found = Vec::new();
    let mut pending = vec![directory.to_owned()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(Error::Io {
                    operation: format!("read {}", directory.display()),
                    source,
                });
            }
        };
        for entry in entries {
            let entry = entry.operation("read build folder")?;
            let kind = entry.file_type().operation("read build entry type")?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if Path::new(&entry.file_name())
                .extension()
                .is_some_and(|found| found == extension)
            {
                regular &= kind.is_file();
                found.push(entry.path());
            }
        }
    }
    Ok((found, regular))
}

/// How many commits a restore searches for a published build.
const ANCESTORS: usize = 64;

/// The commit `build` records and `put` publishes under, instead of `HEAD`:
/// for a checkout whose `HEAD` holds that commit's tree but is another
/// commit, such as a remote build's synthetic commit of a client's tree.
const COMMIT: &str = "COVALENCE_LAKE_COMMIT";

/// The commits a restore searches instead of the checkout's history,
/// nearest first: for a checkout that has none of its own, such as a remote
/// build's copy of a client's tree.
const COMMITS: &str = "COVALENCE_LAKE_COMMITS";

/// The full Git revisions in `text`, separated by commas or newlines, at
/// most [`ANCESTORS`] of them.
fn named_commits(text: &str) -> Result<Vec<String>> {
    let commits = text
        .split([',', '\n'])
        .map(str::trim)
        .filter(|commit| !commit.is_empty())
        .take(ANCESTORS)
        .map(|commit| {
            if !mapping::hex(commit, 40) {
                return Err(invalid(format!(
                    "{COMMITS} names 40-digit lowercase Git revisions, not {commit:?}"
                )));
            }
            Ok(commit.to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    if commits.is_empty() {
        return Err(invalid(format!("{COMMITS} names no commits")));
    }
    Ok(commits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lake_inherits_no_aws_variable() {
        let mut command = Command::new("lake");
        let inherited = [
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_REGION",
            "LAKE_CI_BUCKET",
            "PATH",
        ];
        without_aws(&mut command, inherited.map(std::ffi::OsString::from));
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            removed,
            [
                "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                "AWS_REGION",
                "AWS_SECRET_ACCESS_KEY",
            ]
        );
    }

    #[test]
    fn a_recorded_archive_of_another_build_takes_its_traces_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let (build, artifacts) = (dir.path().join("build"), dir.path().join("artifacts"));
        fs::create_dir_all(build.join("lib/lean")).unwrap();
        fs::create_dir_all(&artifacts).unwrap();
        // A module archive Lake packed, its files named by their bytes.
        let archive = "cd9cef913c0321f4.ltar";
        let bytes = fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(archive),
        )
        .unwrap();
        fs::write(artifacts.join(archive), &bytes).unwrap();
        let held = serde_json::Value::Object(crate::archives::outputs(&bytes, archive).unwrap());
        // This build's olean for input `aa`, which the archive does not hold.
        let olean = format!("{:016x}.olean", crate::lake_hash::of(b"this build"));
        fs::write(artifacts.join(&olean), b"this build").unwrap();
        let traced = serde_json::json!({"o": [olean]});
        let trace = |name: &str, input: &str, outputs: &serde_json::Value| {
            fs::write(
                build.join("lib/lean").join(name),
                serde_json::json!({"depHash": input, "outputs": outputs}).to_string(),
            )
            .unwrap();
        };
        trace("A.trace", "00000000000000aa", &traced);
        trace("B.trace", "00000000000000bb", &held);
        // No valid substitute for C's stale archive; neither the mapping nor
        // the index may advertise it. An unrelated trace cannot add a row.
        trace(
            "C.trace",
            "00000000000000cc",
            &serde_json::json!({"o": ["00000000000000c1.olean"]}),
        );
        trace("D.trace", "00000000000000dd", &held);
        let mapping = dir.path().join("p.jsonl");
        fs::write(
            &mapping,
            format!(
                "\"2026-03-17\"\n[\"00000000000000aa\",\"{archive}\"]\n[\"00000000000000bb\",\"{archive}\"]\n[\"00000000000000cc\",\"{archive}\"]\n"
            ),
        )
        .unwrap();
        let index = record_outputs(&mapping, &build, &artifacts).unwrap();
        assert_eq!(
            index.modules,
            Index::record(&build, &mapping).unwrap().modules
        );
        let rows = mapping::rows(&mapping).unwrap();
        let output = |input: &str| -> serde_json::Value {
            serde_json::from_str(rows[input].output()).unwrap()
        };
        assert_eq!(output("00000000000000aa"), traced);
        // An archive that holds what its trace names stays.
        assert_eq!(output("00000000000000bb"), serde_json::json!(archive));
        assert_eq!(rows.len(), 2);
        assert_eq!(index.modules.len(), 2);
        assert!(!index.modules.contains_key("C"));
        assert!(!index.modules.contains_key("D"));
    }

    #[test]
    fn checking_archives_in_parallel_rejects_corruption_after_a_matching_trace() {
        let dir = tempfile::tempdir().unwrap();
        let archive = "cd9cef913c0321f4.ltar";
        let bytes = include_bytes!("../tests/fixtures/cd9cef913c0321f4.ltar");
        let expected = crate::archives::outputs(bytes, archive).unwrap();
        fs::write(dir.path().join(archive), bytes).unwrap();
        let damaged = "0000000000000001.ltar";
        fs::write(dir.path().join(damaged), &bytes[..bytes.len() - 1]).unwrap();

        // Both files name the same outputs. None of the substitutes exist,
        // so only rows pointing at a fully decodable archive may survive.
        let mut rows = BTreeMap::new();
        let mut traced = BTreeMap::new();
        for i in 0..67 {
            let input = format!("{i:016x}");
            let name = if i % 3 == 0 { damaged } else { archive };
            rows.insert(input.clone(), format!(r#""{name}""#));
            traced.insert(input, Expected::Parsed(expected.clone()));
        }
        assert!(check_archive_rows(&mut rows, traced, dir.path()).unwrap());
        for i in 0..67 {
            assert_eq!(rows.contains_key(&format!("{i:016x}")), i % 3 != 0);
        }
    }

    #[test]
    fn recording_checks_late_archives_against_the_last_object_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        let modules = build.join("lib/lean");
        let later = modules.join("next");
        fs::create_dir_all(&later).unwrap();
        let mapping = dir.path().join("m.jsonl");
        fs::write(&mapping, "\"2026-03-17\"\n").unwrap();
        // Files in a directory precede its children. Force both the
        // replacement and the added archive into later windows.
        for folder in [&build, &modules] {
            for i in 0..1024 {
                fs::write(folder.join(format!("stub{i}.trace")), "{}").unwrap();
            }
        }
        fs::write(
            build.join("old.trace"),
            r#"{"depHash":"000000000000000a","outputs":{"o":"../escape"}}"#,
        )
        .unwrap();
        let module = modules.join("A.trace");
        fs::write(&module, r#"{"depHash":"000000000000000a","outputs":{"o":["000000000000000b.olean"],"m":true,"l":"ignored"}}"#).unwrap();
        fs::write(
            later.join("archive.trace"),
            r#"{"depHash":"000000000000000a","outputs":"000000000000000c.ltar"}"#,
        )
        .unwrap();
        fs::write(dir.path().join("000000000000000c.ltar"), "bad").unwrap();
        fs::write(dir.path().join("000000000000000b.olean"), "present").unwrap();
        let index = record_outputs(&mapping, &build, dir.path()).unwrap();
        assert_eq!(
            index.modules,
            Index::record(&build, &mapping).unwrap().modules
        );
        assert_eq!(index.modules["A"], "000000000000000a");
        assert_eq!(
            mapping::outputs(&mapping).unwrap()["000000000000000a"],
            serde_json::json!({"o": ["000000000000000b.olean"], "m": true}).to_string()
        );
        fs::write(&mapping, "\"2026-03-17\"\n").unwrap();
        fs::write(
            module,
            r#"{"depHash":"000000000000000a","outputs":{"o":["../escape"]}}"#,
        )
        .unwrap();
        assert!(record_outputs(&mapping, &build, dir.path()).is_err());
        assert!(mapping::outputs(&mapping).unwrap().is_empty());
    }

    #[test]
    fn pending_outputs_preserve_nonstandard_values_until_validation() {
        let value = serde_json::json!({"o":[1, u64::MAX], "extra":{"n":-1.25}});
        let outputs = value.as_object().unwrap().clone();
        let pending = Expected::pending(outputs.clone()).unwrap();
        assert_eq!(pending.unpack().unwrap(), outputs);
    }

    #[test]
    fn newly_added_archives_are_checked_even_outside_the_module_tree() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        let artifacts = dir.path().join("artifacts");
        fs::create_dir_all(build.join("lib/lean")).unwrap();
        fs::create_dir_all(&artifacts).unwrap();
        let mapping = dir.path().join("p.jsonl");
        fs::write(&mapping, "\"2026-03-17\"\n").unwrap();
        fs::write(artifacts.join("0000000000000001.ltar"), "bad").unwrap();
        fs::write(
            build.join("outside.trace"),
            r#"{"depHash":"00000000000000aa","outputs":"0000000000000001.ltar"}"#,
        )
        .unwrap();
        let trace = build.join("lib/lean/A.trace");
        fs::write(
            &trace,
            r#"{"depHash":"00000000000000aa","outputs":{"o":["../escape"]}}"#,
        )
        .unwrap();
        assert!(record_outputs(&mapping, &build, &artifacts).is_err());
        fs::write(
            &trace,
            r#"{"depHash":"00000000000000aa","outputs":{"o":["0000000000000002.olean"]}}"#,
        )
        .unwrap();
        let index = record_outputs(&mapping, &build, &artifacts).unwrap();
        assert!(index.modules.is_empty());
        assert!(mapping::rows(&mapping).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_module_and_facet_sharing_an_index_key_keep_recorded_inputs_only() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        fs::create_dir_all(build.join("lib/lean")).unwrap();
        fs::create_dir_all(build.join("ir")).unwrap();
        fs::write(
            build.join("lib/lean/A:c.trace"),
            r#"{"depHash":"00000000000000aa"}"#,
        )
        .unwrap();
        fs::write(
            build.join("ir/A.c.trace"),
            r#"{"depHash":"00000000000000bb"}"#,
        )
        .unwrap();
        let mapping = dir.path().join("p.jsonl");
        for (rows, expected) in [
            ("[\"00000000000000aa\",null]\n", "00000000000000aa"),
            (
                "[\"00000000000000aa\",null]\n[\"00000000000000bb\",null]\n",
                "00000000000000bb",
            ),
        ] {
            fs::write(&mapping, format!("\"2026-03-17\"\n{rows}")).unwrap();
            let index = record_outputs(&mapping, &build, dir.path()).unwrap();
            assert_eq!(index.modules["A:c"], expected);
            assert_eq!(
                index.modules,
                Index::record(&build, &mapping).unwrap().modules
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_trace_root_only_contributes_to_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        let linked = dir.path().join("linked");
        fs::create_dir_all(build.join("lib")).unwrap();
        fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&linked, build.join("lib/lean")).unwrap();
        let mapping = dir.path().join("p.jsonl");
        let rows = "\"2026-03-17\"\n[\"00000000000000aa\",null]\n";
        fs::write(&mapping, rows).unwrap();
        fs::write(linked.join("A.trace"), r#"{"depHash":"00000000000000aa"}"#).unwrap();
        fs::write(
            linked.join("B.trace"),
            r#"{"depHash":"00000000000000bb","outputs":"0000000000000001.o"}"#,
        )
        .unwrap();
        fs::write(dir.path().join("0000000000000001.o"), "native").unwrap();
        let index = record_outputs(&mapping, &build, dir.path()).unwrap();
        assert_eq!(
            index.modules,
            BTreeMap::from([("A".into(), "00000000000000aa".into())])
        );
        assert_eq!(fs::read_to_string(mapping).unwrap(), rows);
    }

    #[test]
    fn named_commits_are_full_revisions_nearest_first() {
        let (a, b) = ("a".repeat(40), "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(
            named_commits(&format!("{a},\n {b}\n")).unwrap(),
            [a.clone(), b.to_owned()]
        );
        assert_eq!(
            named_commits(&vec![a; 70].join(",")).unwrap().len(),
            ANCESTORS
        );
        for bad in ["", " ,\n", "HEAD", &"A".repeat(40), &"a".repeat(39)] {
            assert!(named_commits(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_named_commit_must_hold_heads_tree_where_the_checkout_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(root)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        fs::write(root.join("a"), "1").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-q", "-m", "one"]);
        let other = git(&["rev-parse", "HEAD"]);
        fs::write(root.join("a"), "2").unwrap();
        git(&["commit", "-q", "-am", "two"]);
        let head = git(&["rev-parse", "HEAD"]);
        // Main's commit of HEAD's tree, as a remote build names it.
        let same = git(&["commit-tree", "HEAD^{tree}", "-m", "main"]);
        let project = Project {
            root: root.to_owned(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: root.join("record"),
            lean: crate::toolchain::Lean::default(),
        };
        assert_eq!(project.commit_named(None).unwrap(), head);
        assert_eq!(project.commit_named(Some(&same)).unwrap(), same);
        assert!(project.commit_named(Some(&other)).is_err());
        let absent = "a".repeat(40);
        assert_eq!(project.commit_named(Some(&absent)).unwrap(), absent);
        assert!(project.commit_named(Some("HEAD")).is_err());
    }

    #[test]
    fn a_branch_that_merged_main_searches_mains_newest_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |date: &str, args: &[&str]| {
            let out = Command::new("git")
                .current_dir(root)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let commit = |date: &str, message: &str| {
            git(date, &["commit", "-q", "--allow-empty", "-m", message]);
            git(date, &["rev-parse", "HEAD"])
        };
        git("2026-11-01T00:00:00Z", &["init", "-q"]);
        let old_main = commit("2026-11-01T00:00:00Z", "main");
        git("2026-11-01T00:00:00Z", &["checkout", "-q", "-b", "pr"]);
        commit("2026-11-02T00:00:00Z", "pr");
        git("2026-11-02T00:00:00Z", &["checkout", "-q", "main"]);
        let new_main = commit("2026-11-03T00:00:00Z", "main again");
        git("2026-11-03T00:00:00Z", &["checkout", "-q", "pr"]);
        git(
            "2026-11-04T00:00:00Z",
            &["merge", "-q", "--no-ff", "-m", "merge main", "main"],
        );
        let project = Project {
            root: root.to_owned(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: root.join("record"),
            lean: crate::toolchain::Lean::default(),
        };
        let ancestors = project.ancestors().unwrap();
        let at = |commit: &String| ancestors.iter().position(|c| c == commit).unwrap();
        assert_eq!(ancestors.len(), 4);
        assert!(at(&new_main) < at(&old_main));
    }

    #[test]
    fn traced_single_artifact_outputs_the_mapping_lacks_are_added() {
        let dir = tempfile::tempdir().unwrap();
        let (build, artifacts) = (dir.path().join("build"), dir.path().join("artifacts"));
        fs::create_dir_all(build.join("ir/M")).unwrap();
        fs::create_dir_all(build.join("lib/lean/M")).unwrap();
        fs::create_dir_all(&artifacts).unwrap();
        for name in ["00000000000000a1.ltar", "00000000000000c1.o"] {
            fs::write(artifacts.join(name), name).unwrap();
        }
        let mapping = dir.path().join("p.jsonl");
        fs::write(
            &mapping,
            "\"2026-03-17\"\n[\"000000000000000a\",\"00000000000000a1.ltar\"]\n",
        )
        .unwrap();
        let trace = |path: &str, input: &str, outputs: &str| {
            fs::write(
                build.join(path),
                format!(r#"{{"schemaVersion": "2025-09-10", "depHash": "{input}", "inputs": [], "outputs": {outputs}, "log": [], "synthetic": false}}"#),
            )
            .unwrap();
        };
        // A native object of a platform-independent package: added.
        trace(
            "ir/M/A.c.o.export.trace",
            "000000000000000c",
            r#""00000000000000c1.o""#,
        );
        // The existing row names a corrupt archive and its replacement is
        // missing. Drop it even though adding the native row offsets the count.
        trace(
            "lib/lean/M/A.trace",
            "000000000000000a",
            r#"{"o": "00000000000000a2.olean"}"#,
        );
        // Not in Lake's cache, so not published: skipped.
        trace(
            "ir/M/B.c.o.export.trace",
            "000000000000000d",
            r#""00000000000000d1.o""#,
        );
        // An available artifact cannot rescue a trace with a malformed tail.
        fs::write(
            build.join("ir/M/Bad.c.o.export.trace"),
            r#"{"depHash":"000000000000000e","outputs":"00000000000000c1.o","log":[1e999]}"#,
        )
        .unwrap();
        fs::write(build.join("ir/M/C.c.o.export.trace"), "12345").unwrap();
        let index = record_outputs(&mapping, &build, &artifacts).unwrap();
        assert_eq!(
            index.modules,
            Index::record(&build, &mapping).unwrap().modules
        );
        let rows = mapping::rows(&mapping).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows.contains_key("000000000000000a"));
        assert_eq!(index.modules["M.A:c.o.export"], "000000000000000c");
        let row = &rows["000000000000000c"];
        assert_eq!(row.output(), r#""00000000000000c1.o""#);
        assert_eq!(row.files().collect::<Vec<_>>(), ["00000000000000c1.o"]);
        let again = record_outputs(&mapping, &build, &artifacts).unwrap();
        assert_eq!(again.modules, index.modules);
        assert!(
            record_outputs(&mapping, &dir.path().join("absent"), &artifacts)
                .unwrap()
                .modules
                .is_empty()
        );
        assert_eq!(mapping::rows(&mapping).unwrap(), rows);
    }

    #[test]
    fn a_workspace_below_the_repository_root_has_its_own_namespace() {
        let root = tempfile::tempdir().unwrap();
        output(
            "git",
            Command::new("git")
                .current_dir(root.path())
                .args(["init", "-q"]),
        )
        .unwrap();
        let nested = root.path().join("projects/smt-axioms");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(Project::workspace_of(root.path()).unwrap(), "");
        assert_eq!(
            Project::workspace_of(&nested).unwrap(),
            "projects/smt-axioms"
        );
        let project = |workspace: &str| Project {
            root: root.path().to_owned(),
            workspace: workspace.into(),
            repository: "o/r".into(),
            record: root.path().join("record"),
            lean: Lean::default(),
        };
        assert_eq!(project("").namespace(), "o/r");
        let nested = project("projects/smt-axioms");
        assert_eq!(nested.namespace(), "o/r/projects/smt-axioms");
        let path = Package {
            name: "silmaril".into(),
            source: Source::Repository,
            dir: "../..".into(),
        };
        let commit = "a".repeat(40);
        assert_eq!(
            nested.revision_key("s/t", &path, &commit).unwrap(),
            format!("lake/s/t/rev/o/r/projects/smt-axioms/{commit}/silmaril")
        );
        let pin = Package {
            name: "mathlib".into(),
            source: Source::Git {
                repository: "o/m".into(),
                commit: commit.clone(),
            },
            dir: ".lake/packages/mathlib".into(),
        };
        // Dependency pins stay shared.
        assert_eq!(
            nested.revision_key("s/t", &pin, &commit).unwrap(),
            project("").revision_key("s/t", &pin, &commit).unwrap()
        );
    }

    #[test]
    fn quoted_manifest_names_match_lake_package_names() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("lake-manifest.json"),
            r#"{"version": "1.1.0", "name": "«moria-lean»", "packagesDir": ".lake/packages",
            "packages": [
              {"type": "path", "scope": "", "name": "«riscv-zkvm»", "manifestFile": "lake-manifest.json",
               "inherited": false, "dir": "vendor/riscv-zkvm", "configFile": "lakefile.toml"},
              {"type": "git", "scope": "", "name": "«lean-ctrees»", "url": "https://github.com/o/lean-ctrees.git",
               "rev": "0123456789abcdef0123456789abcdef01234567", "inputRev": "main",
               "inherited": true, "manifestFile": "lake-manifest.json", "configFile": "lakefile.lean"},
              {"type": "git", "scope": "", "name": "mathlib", "url": "https://github.com/o/m",
               "rev": "89abcdef0123456789abcdef0123456789abcdef", "inputRev": "main", "subDir": "mathlib4",
               "inherited": false, "manifestFile": "lake-manifest.json", "configFile": "lakefile.lean"}
            ]}"#,
        )
        .unwrap();
        let project = Project {
            root: root.path().to_owned(),
            workspace: String::new(),
            repository: "o/moria-lean".into(),
            record: root.path().join("record"),
            lean: Lean::default(),
        };
        let names = project
            .packages()
            .unwrap()
            .into_iter()
            .map(|package| package.name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["moria-lean", "riscv-zkvm", "lean-ctrees", "mathlib"]
        );
        let dirs = project
            .packages()
            .unwrap()
            .into_iter()
            .map(|package| package.dir)
            .collect::<Vec<_>>();
        assert_eq!(
            dirs,
            [
                "",
                "vendor/riscv-zkvm",
                ".lake/packages/lean-ctrees",
                ".lake/packages/mathlib/mathlib4"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(package_name("«a»"), "a");
        assert_eq!(package_name("«a"), "«a");
    }
}
