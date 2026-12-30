//! Install published maps through Lake, and serve Lake's artifact downloads
//! from the pool.
//!
//! Lake, not this adapter, installs mappings and checks artifact hashes; the
//! pool store checks each artifact's CID first. Requests for other cache
//! services go to `curl` unchanged, except beside a local pool, which is
//! offline: there they miss, and upstream's snapshots are not fetched.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{Arc, Mutex, RwLock, Weak},
    thread,
    time::Instant,
};

use covalence_cas_kv::KvCas;
use covalence_cas_prolly::LexiconTree;
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Bdasl, Cid, Sha256};
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Serializer, ser::SerializeMap},
};
use serde_json::json;

use crate::{
    archives,
    blobs::Blobs,
    builds, dependencies,
    error::{IoResult, Result, encode, invalid, json},
    local::{Installed, Local},
    mapping, modules, pool,
    project::{Package, Project, Source, run},
    seed::{self, Seeded},
    snapshot, sources, storage,
};

pub(crate) const BASE: &str = "https://covalence-lake.invalid";
const SERVICE: &str = "covalence";
const FORMAT: &str = "%{stderr}%{json}\n";

// Lake asks for a hash, not a full name. Later validated links win,
// including links with different suffixes and links in later packages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionIndex(BTreeMap<u64, Sha256>);

impl SessionIndex {
    fn insert(&mut self, name: &str, cid: Sha256) {
        self.0.insert(crate::names::LakeName::split(name).hash, cid);
    }

    fn get(&self, hash: &str) -> Option<&Sha256> {
        self.0.get(&mapping::hash_value(hash))
    }

    fn merge(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    // The offline stand-in is a separate process and opens no socket.
    fn write_json(&self, writer: impl Write) -> io::Result<()> {
        let mut out = io::BufWriter::new(writer);
        serde_json::to_writer(&mut out, self)?;
        out.flush()
    }

    fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).operation("read artifact index")?;
        let entries: BTreeMap<String, String> = json(&bytes)?;
        let mut index = Self::default();
        for (hash, cid) in entries {
            let cid = cid
                .parse()
                .map_err(|_| invalid("invalid artifact index CID"))?;
            if mapping::hex(&hash, 16) {
                index.insert(&hash, cid);
            }
        }
        Ok(index)
    }
}

impl Serialize for SessionIndex {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (hash, cid) in &self.0 {
            map.serialize_entry(&format_args!("{hash:016x}"), &format_args!("{cid}"))?;
        }
        map.end()
    }
}

// A bucket request may only select the live session, never supply a file
// to read. The directory token and scope identify it; dropping the session
// or beginning the next update revokes its weak reference.
#[derive(Default)]
pub(crate) struct PublishedIndex(RwLock<Option<(String, PathBuf, Weak<SessionIndex>)>>);

impl PublishedIndex {
    pub fn publish(&self, scope: &str, token: &Path, index: &Arc<SessionIndex>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) =
            Some((scope.into(), token.into(), Arc::downgrade(index)));
    }

    fn resolve(&self, scope: &str, token: &Path) -> Result<Arc<SessionIndex>> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(s, id, _)| s == scope && id == token)
            .and_then(|(_, _, index)| index.upgrade())
            .ok_or_else(|| invalid("unknown or expired artifact index"))
    }
}

// `lake cache add` reads a map and writes one file per input, serially.
// Amortize the extra workspace load over at least 4096 rows per process.
// Split only the root, and only in two: dependencies already run in
// parallel and each additional Lake has its own copy of the workspace.
const SPLIT_AT: usize = 8192;

fn write_mappings(
    path: PathBuf,
    outputs: &BTreeMap<String, String>,
    parallel: bool,
) -> Result<Vec<PathBuf>> {
    // The keys are distinct, checked 16-digit hashes, so Lake writes
    // disjoint files provided each descriptor stays within its own row.
    // Keep unusual or malformed mappings together for Lake to diagnose.
    if parallel
        && outputs.len() >= SPLIT_AT
        && outputs.values().all(|output| {
            !output.contains(['\n', '\r', '\0'])
                && serde_json::from_str::<serde_json::Value>(output).is_ok()
        })
    {
        let second = path.with_file_name("root.jsonl.part");
        let mut rows = outputs.iter();
        mapping::write(&path, rows.by_ref().take(outputs.len() / 2))?;
        mapping::write(&second, rows)?;
        Ok(vec![path, second])
    } else {
        mapping::write(&path, outputs)?;
        Ok(vec![path])
    }
}

type Install = (Package, bool, Cid<Bdasl>);

// A deferred seed can leave many dependency artifacts to fetch before
// reaching the workspace. Overlap only its verified map transfer. Keep
// planning, placement and index updates in the original package order.
fn stage_maps<'a>(
    installs: &'a [Install],
    overlap: bool,
    download: impl Fn(Cid<Bdasl>) -> Result<usize> + Sync,
    mut stage: impl FnMut(&'a Install, usize) -> Result<()>,
) -> Result<()> {
    thread::scope(|scope| {
        let download = &download;
        let mut pending = installs
            .iter()
            .position(|(_, workspace, _)| *workspace)
            .filter(|&i| overlap && i != 0)
            .map(|i| scope.spawn(move || download(installs[i].2)));
        for install @ (_, workspace, root) in installs {
            let nodes = if *workspace && let Some(handle) = pending.take() {
                handle.join().map_err(|_| crate::error::Error::Worker)??
            } else {
                download(*root)?
            };
            stage(install, nodes)?;
        }
        Ok(())
    })
}

/// One run of Lake against the pool: its configuration, and the artifacts
/// this tool may serve to it.
pub(crate) struct Session {
    directory: tempfile::TempDir,
    scope: String,
    local: Local,
    remote: KvCas,
    blobs: Blobs,
    index: Arc<SessionIndex>,
    /// Whether a Lake run has loaded the workspace alone.
    configured: bool,
    /// Do not let a narrow prefetch suppress the next cold seed.
    deferred_seed: bool,
}

impl Session {
    pub fn new(project: &Project, kv: &Arc<dyn Kv>, scope: &str, local: Local) -> Result<Self> {
        let directory = tempfile::tempdir().operation("create Lake cache configuration")?;
        let mut settings = String::new();
        if dependencies::config(project).exists() {
            // Mappings fetched from Mathlib's services keep naming them, so
            // any build that may download those artifacts needs them.
            settings = fs::read_to_string(dependencies::config(project))
                .operation("read dependency cache configuration")?
                + "\n";
        }
        settings.push_str(&format!("[[cache.service]]\nname = \"{SERVICE}\"\nkind = \"s3\"\nartifactEndpoint = \"{BASE}/a\"\nrevisionEndpoint = \"{BASE}/r\"\n"));
        crate::atomic::write(
            &directory.path().join("config.toml"),
            settings,
            "write Lake cache configuration",
        )?;
        let session = Self {
            directory,
            scope: scope.to_owned(),
            local,
            remote: pool::store(kv.clone(), scope)?,
            blobs: pool::blobs(kv.clone(), scope)?,
            index: Arc::default(),
            configured: false,
            deferred_seed: false,
        };
        session.save_local_index()?;
        Ok(session)
    }

    /// The host-wide local layer.
    pub fn local(&self) -> &Local {
        &self.local
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    fn save_local_index(&self) -> Result<()> {
        if storage::local_pool()?.is_some() {
            crate::atomic::write_with(
                &self.directory.path().join("index.json"),
                "save artifact index",
                |file| self.index.write_json(file),
            )?;
        }
        Ok(())
    }

    /// Lake, configured to fetch through this session.
    pub fn lake(&self, project: &Project) -> Result<Command> {
        let mut command = project.lake()?;
        let token = self.directory.path().join("index.json");
        command
            .env("LAKE_CONFIG", self.directory.path().join("config.toml"))
            .env("COVALENCE_LAKE_INDEX", &token);
        crate::outputs::lookups(
            &mut command,
            project,
            &self.scope,
            Some((&token, &self.index)),
        )?;
        Ok(command)
    }

    /// Install the map at each `root` for its package, transferring only
    /// what differs from the root this host last installed in full, except
    /// the inputs `seeded` maps by package. With `lazy`, install only
    /// mappings; Lake downloads artifacts when a build needs them. Lake
    /// installs large root maps in disjoint batches.
    pub fn install(
        &mut self,
        project: &Project,
        installs: &[Install],
        lazy: bool,
        seeded: &Seeded,
        prefetch: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<()> {
        let level = if lazy {
            Installed::Mappings
        } else {
            Installed::Artifacts
        };
        let mut files = Vec::new();
        let local = &self.local;
        let session_index = Arc::make_mut(&mut self.index);
        let overlap = self.deferred_seed && storage::pool_directory().is_none();
        let download = |root| pool::download_nodes(&self.remote, &*local.nodes(), root);
        stage_maps(installs, overlap, download, |install, nodes| {
            let (package, root_package, root) = install;
            let target = LexiconTree::open(local.nodes(), *root);
            let mut base = local
                .installed(level, &self.scope, &package.name)?
                .map(|root| target.at(root));
            let mut full = None;
            if let Some(installed) = &base {
                // Validate the entire map before checking local files, even if
                // the first file is missing. Keep only the inputs and, for an
                // unchanged lazy target, the links we must serve.
                let unchanged = installed.root() == *root;
                full = (lazy && unchanged).then(SessionIndex::default);
                // Equal roots need no leaves for the diff. Stream them rather
                // than retaining a decoded copy of the installed map. If the
                // files are missing, the full reinstall will read them again.
                let rows = if unchanged {
                    installed.scan()
                } else {
                    installed.range(..)
                };
                let mut inputs = Vec::new();
                pool::scan_rows(
                    rows,
                    |input| inputs.push(input),
                    |name, cid| {
                        if let Some(index) = &mut full {
                            index.insert(name, cid);
                        }
                    },
                )?;
                if !local.intact(level, &package.name, inputs.iter().map(String::as_str))? {
                    println!(
                        "Lake cache: {}: Lake's cache lacks what the last install recorded; installing the whole map",
                        package.name
                    );
                    base = None;
                }
            }
            let inputs = seeded.get(&package.name);
            let (mut entries, changed, new_artifacts) =
                if let (None, Some(inputs)) = (&base, inputs) {
                    // With no base, both eager and lazy installs serve the entire
                    // target. Index it before discarding covered rows. Keep the
                    // scratch index private until the last link passes validation.
                    let index = full.get_or_insert_default();
                    pool::seeded_plan(&target, inputs, |name, cid| index.insert(name, cid))?
                } else {
                    let (entries, count) = pool::install_plan(base.as_ref(), &target)?;
                    let changed = entries.len();
                    (entries, changed, count)
                };
            println!(
                "Lake cache: {}: {changed} changed entries naming {new_artifacts} new artifacts, {nodes} map nodes fetched",
                package.name,
            );
            // An unchanged lazy target is already indexed, even when local
            // files were missing. A delta must serve the whole target too.
            if lazy && base.is_some() && full.is_none() {
                let mut index = SessionIndex::default();
                pool::scan_rows(target.scan(), |_| {}, |name, cid| index.insert(name, cid))?;
                full = Some(index);
            }
            if let Some(index) = full {
                session_index.merge(index);
            } else {
                // Eager installs serve only the transfer. Without a base the
                // transfer already covers the whole target.
                for entry in entries.values() {
                    for (name, cid) in &entry.artifacts {
                        session_index.insert(name, *cid);
                    }
                }
            }
            // Only a delta still contains rows already placed by the seed.
            if base.is_some()
                && let Some(inputs) = inputs
            {
                entries.retain(|input, _| !inputs.contains(input));
            }
            if !entries.is_empty() {
                let file = self
                    .directory
                    .path()
                    .join(format!("{}.jsonl", package.name));
                let artifacts = self.local.directory().join("artifacts");
                let outputs = if lazy {
                    // A guess at what the build will need, placed as an
                    // eager restore places it; Lake fetches the rest.
                    let (placed, mapped): (BTreeMap<_, _>, BTreeMap<_, _>) =
                        entries.into_iter().partition(|(input, _)| {
                            prefetch
                                .get(&package.name)
                                .is_some_and(|inputs| inputs.contains(input))
                        });
                    let mut outputs = archives::install(&self.blobs, &artifacts, &placed)?;
                    outputs.extend(
                        mapped
                            .into_iter()
                            .map(|(input, entry)| (input, entry.output)),
                    );
                    outputs
                } else {
                    archives::install(&self.blobs, &artifacts, &entries)?
                };
                let parallel = *root_package && mapping::scan_workers(2) > 1;
                for part in write_mappings(file, &outputs, parallel)? {
                    files.push((package, *root_package, part));
                }
            }
            Ok(())
        })?;
        self.save_local_index()?;
        if files.len() > 1 {
            self.configure(project)?;
        }
        let restore = |(package, root_package, file): &(&Package, bool, PathBuf)| {
            let mut command = self.lake(project)?;
            // Every artifact of an eager restore is in place, so Lake only
            // records the mappings.
            command
                .args(["cache", "add"])
                .args(["--service", SERVICE, "--scope", &self.scope]);
            if !*root_package {
                command.args(["--package", &package.name]);
            }
            run("Lake restore", command.arg(file))
        };
        // One Lake run alone, or several once `configure` loaded the
        // workspace, so they only read it.
        storage::parallel(&files, |_, file| restore(file))?;
        let levels: &[Installed] = if lazy {
            &[Installed::Mappings]
        } else {
            &[Installed::Mappings, Installed::Artifacts]
        };
        for (package, root_package, root) in installs {
            // The installed root doubles as the host's seed guard. Still
            // install every mapping, but leave that guard cold until a
            // normal restore, including one by an older client.
            if self.deferred_seed && *root_package {
                continue;
            }
            for level in levels {
                self.local
                    .set_installed(*level, &self.scope, &package.name, *root)?;
            }
        }
        Ok(())
    }

    /// Load the workspace once, alone. Loading reconfigures any package whose
    /// configuration is stale, such as one just checked out, under an
    /// exclusive lock that a concurrent load fails on rather than waits for;
    /// after this, Lake runs at once only read it.
    pub fn configure(&mut self, project: &Project) -> Result<()> {
        if !self.configured {
            run(
                "Lake workspace load",
                self.lake(project)?.arg("env").stdout(Stdio::null()),
            )?;
            self.configured = true;
        }
        Ok(())
    }

    /// Build `targets` strictly. Lake takes each artifact from its local
    /// cache, else downloads it the first time the build needs it, else
    /// builds the module.
    pub fn build(self, project: &Project, targets: &[String]) -> Result<()> {
        let mut command = self.lake(project)?;
        run(
            "Lake target restore",
            command.args(["build", "--wfail"]).args(targets),
        )
    }
}

/// Restores this repository's packages from the nearest published commit.
/// With targets, installs only mappings, for dependencies too, then builds
/// what the targets need. With `seed`, a host that never installed this
/// repository's mappings takes a seed, that commit's or else the nearest
/// (see [`seed::find`]), while the Git dependencies check out and upstream
/// snapshots install. A targeted restore can seed even without a matching
/// revision map: Lake still checks the targets against this checkout.
pub(crate) fn restore(
    project: &Project,
    kv: &Arc<dyn Kv>,
    targets: &[String],
    seed: bool,
    defer_seed_up_to: Option<usize>,
    started: Instant,
) -> Result<snapshot::Report> {
    let packages = project.packages()?;
    let commits = project.ancestors()?;
    let lazy = !targets.is_empty();
    let local = Local::open(project)?;
    let cache = local.directory().to_owned();
    // A local pool is offline: its maps of the dependency pins and its seed
    // stand in for the snapshots upstream would send.
    let offline = storage::local_pool()?.is_some();
    let upstream = |local: &Local, covered: &BTreeSet<dependencies::Snapshot>| {
        if offline {
            return Ok(());
        }
        dependencies::upstream(project, local, true, covered)
    };
    thread::scope(|threads| {
        // The seed needs only the toolchain and the pool, so it downloads
        // while the dependencies check out.
        let mirrors = threads.spawn(|| sources::materialize(project, &**kv));
        let (identity, version) = project.identity_with_version()?;
        let scope = identity.scope.as_str();
        let identified = started.elapsed();
        // A clean tree some publisher built needs no Lake when this host
        // holds every artifact of that build.
        let manifest = builds::find(project, &**kv, scope, &version, targets)?;
        let artifacts = cache.join("artifacts");
        let present = match &manifest {
            Some(manifest) => manifest.present(&artifacts)?,
            None => false,
        };
        let mut mirrors = Some(mirrors);
        let mut checked_out = None;
        let mut checkout = || -> Result<()> {
            if let Some(checking) = mirrors.take() {
                checking
                    .join()
                    .unwrap_or(Err(crate::error::Error::Worker))?;
                checked_out = Some(started.elapsed());
            }
            Ok(())
        };
        if present {
            checkout()?;
        }
        if present
            && let Some(manifest) = &manifest
            && manifest.place(project, &packages, &artifacts)?
        {
            println!(
                "Lake cache: restored in {:.1} s without Lake",
                started.elapsed().as_secs_f64()
            );
            return Ok(snapshot::Report::Skipped);
        }
        let nearest = storage::nearest(&**kv, project, scope, &packages[0], &commits)?;
        let looked_up = started.elapsed();
        let mut installed = local.installed(Installed::Mappings, scope, &packages[0].name)?;
        // An installed root is shared by package name. A different root is
        // still a diff base, but may belong to another workspace. In that
        // case only our own warm hint should suppress a targeted seed.
        let namespace = project.namespace();
        let marker = cache
            .join("covalence/seeded")
            .join(scope)
            .join(seed_key(&namespace));
        let needs_seed = |installed: Option<_>| match nearest {
            Some((_, root)) => {
                installed.is_none() || (lazy && installed != Some(root) && !marker.is_file())
            }
            None => lazy && !marker.is_file(),
        };
        let seeding_lock = if seed && needs_seed(installed) {
            let lock = seed_lock(&cache, scope, &namespace, &project.repository)?;
            installed = local.installed(Installed::Mappings, scope, &packages[0].name)?;
            needs_seed(installed).then_some(lock)
        } else {
            None
        };
        let mut remote = if seeding_lock.is_some() {
            let commit = nearest.as_ref().map(|(commit, _)| commit.as_str());
            match seed::find(&**kv, scope, &namespace, commit, &commits) {
                // A pool that serves outputs alone need not serve seed metadata.
                Err(error) if commit.is_none() => {
                    eprintln!("Lake cache: restoring without the seed: {error}");
                    None
                }
                result => result?,
            }
        } else {
            None
        };
        // Only an opt-in cold candidate needs sources before starting the
        // download. Reuse the normal prefetch plan, even above the limit.
        let mut planned = None;
        let mut deferred_seed = false;
        if let (Some(limit), Some((commit, _)), Some(candidate)) =
            (defer_seed_up_to, &nearest, &remote)
            && candidate.upstream.is_empty()
            && lazy
            && targets.iter().all(|t| t.starts_with('+'))
        {
            checkout()?;
            let plan = modules::prefetch(project, &**kv, scope, &packages, Some(commit), targets)?;
            if plan.can_defer_seed(targets, limit) {
                println!(
                    "Lake cache: deferring seed for at most {limit} indexed workspace modules"
                );
                deferred_seed = true;
                remote = None;
            }
            planned = Some(plan);
        }
        let covered = remote
            .as_ref()
            .map(|remote| remote.upstream.clone())
            .unwrap_or_default();
        let seeding = remote.map(|remote| {
            let (cache, scope) = (&cache, scope.to_owned());
            threads.spawn(move || remote.fetch(&**kv, &scope, &namespace, cache, offline))
        });
        checkout()?;
        let checked_out = checked_out.expect("joined Git checkout");
        let mut session = Session::new(project, kv, scope, local)?;
        session.deferred_seed = deferred_seed;
        println!(
            "Lake cache: started in {:.1} s: toolchain at {:.1} s, published build at {:.1} s, Git dependencies at {:.1} s",
            started.elapsed().as_secs_f64(),
            identified.as_secs_f64(),
            looked_up.as_secs_f64(),
            checked_out.as_secs_f64(),
        );
        // While a seed downloads, loading the workspace costs nothing;
        // otherwise only Lake runs at once need it.
        if seeding.is_some() {
            session.configure(project)?;
        }
        // The import closure needs only the checked-out sources and the
        // pool, so it is read while the seed downloads. A host that installed
        // this base already holds what a prefetch would place: reading the
        // closure cost 1.3 s of a warm 2.6 s restore of silmaril-lean.
        let current = nearest
            .as_ref()
            .is_some_and(|(_, root)| installed == Some(*root));
        let prefetching = (lazy && !current && planned.is_none()).then(|| {
            let commit = nearest.as_ref().map(|(commit, _)| commit.clone());
            let (packages, scope) = (&packages, scope.to_owned());
            threads.spawn(move || {
                modules::prefetch(project, &**kv, &scope, packages, commit.as_deref(), targets)
            })
        });
        // A target-less `get` installs the dependencies' mappings too, so a
        // build after it takes their outputs instead of compiling them.
        let phase = Instant::now();
        if !covered.is_empty() {
            println!(
                "Lake cache: the seed holds {} upstream snapshots, which upstream need not send",
                covered.len()
            );
        }
        upstream(&session.local, &covered)?;
        let mut installs = dependencies::pins(project, kv, &session)?;
        println!(
            "Lake cache: {} in {:.1} s",
            if offline {
                "dependency pins, without upstream snapshots as a local pool is offline,"
            } else {
                "upstream snapshots and dependency pins"
            },
            phase.elapsed().as_secs_f64()
        );
        // Upstream installs rewrite their packages' mappings, so the seed's
        // go in after them.
        let seeded = seeded(seeding, &cache)?;
        let took_seed = seeded.is_some();
        let seeded = match seeded {
            Some(seeded) => {
                for snapshot in &covered {
                    session
                        .local
                        .set_upstream_installed(Installed::Mappings, &snapshot.request())?;
                }
                seeded
            }
            None => {
                // Without the seed, upstream sends the snapshots it held.
                if !covered.is_empty() {
                    upstream(&session.local, &BTreeSet::new())?;
                }
                Seeded::new()
            }
        };
        match &nearest {
            None => println!(
                "Lake cache: no published build for this toolchain and platform in {} commits",
                commits.len()
            ),
            Some((commit, _)) => {
                let behind = commits.iter().position(|c| c == commit).unwrap_or_default();
                println!("Lake cache: restoring {commit}, {behind} commits behind HEAD");
                for (index, package) in packages.iter().enumerate() {
                    if package.source != Source::Repository {
                        continue;
                    }
                    let key = project.revision_key(scope, package, commit)?;
                    if let Some(root) = storage::pointer(&**kv, &key)? {
                        installs.push((package.clone(), index == 0, root));
                    }
                }
            }
        }
        let phase = Instant::now();
        let prefetch = match prefetching {
            Some(prefetching) => prefetching
                .join()
                .unwrap_or(Err(crate::error::Error::Worker))?,
            None => planned.unwrap_or_default(),
        };
        session.install(project, &installs, lazy, &seeded, &prefetch.inputs)?;
        // A later shallow checkout of this workspace shouldn't take a
        // full seed again. The marker never serves as a diff base.
        let mapped_root = installs.iter().any(|(_, root_package, _)| *root_package);
        if !deferred_seed && (took_seed || mapped_root) && !marker.is_file() {
            mark_warm(&marker)?;
        }
        drop(seeding_lock);
        println!(
            "Lake cache: installed {} pool maps in {:.1} s",
            installs.len(),
            phase.elapsed().as_secs_f64()
        );
        // The seed and the maps may have brought every artifact of this
        // tree's build.
        if let Some(manifest) = &manifest
            && manifest.present(&artifacts)?
            && manifest.place(project, &packages, &artifacts)?
        {
            println!(
                "Lake cache: restored in {:.1} s without Lake",
                started.elapsed().as_secs_f64()
            );
            return Ok(snapshot::Report::Skipped);
        }
        // Recorded maps and explicit seeds retain precedence. Fill holes
        // before Lake would discover them one at a time through its overlay.
        let report = if !current && (lazy || nearest.is_none()) {
            if lazy && !offline {
                crate::demand::start();
            }
            snapshot::restore(
                project,
                kv,
                scope,
                &packages,
                lazy.then_some(&prefetch.closure),
                &cache,
            )?
        } else {
            snapshot::Report::Skipped
        };
        if lazy {
            let phase = Instant::now();
            builds::forget(project)?;
            crate::demand::during_build(!offline, || session.build(project, targets))?;
            println!(
                "Lake cache: built the targets in {:.1} s",
                phase.elapsed().as_secs_f64()
            );
            crate::demand::report();
        }
        Ok(report)
    })
}

fn seed_key(namespace: &str) -> String {
    use sha2::Digest;
    data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(namespace))
}

fn mark_warm(marker: &Path) -> Result<()> {
    let parent = marker
        .parent()
        .ok_or_else(|| invalid("seed marker has no parent"))?;
    fs::create_dir_all(parent).operation("create seed marker directory")?;
    fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(marker)
        .operation("record warm workspace")?;
    Ok(())
}

/// Hold this host's seeding of the workspace `namespace` in `scope` until the
/// lock drops: a `flock`, so a killed holder releases it. Says how long a run
/// waited.
fn seed_lock(cache: &Path, scope: &str, namespace: &str, repository: &str) -> Result<fs::File> {
    let folder = cache.join("covalence/locks");
    fs::create_dir_all(&folder).operation("create lock folder")?;
    let namespace = seed_key(namespace);
    let path = folder.join(format!(
        "seed-{}-{}.lock",
        scope.replace('/', "-"),
        &namespace[..16]
    ));
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .operation(format!("open {}", path.display()))?;
    if file.try_lock().is_err() {
        let started = Instant::now();
        file.lock().operation(format!("lock {}", path.display()))?;
        println!(
            "Lake cache: waited {:.1} s for this host's seed of {repository}",
            started.elapsed().as_secs_f64(),
        );
    }
    Ok(file)
}

/// Install a fetched seed into Lake's cache; `None` without one. A seed is
/// only a shortcut: one that fails to arrive is reported, and Lake fetches
/// from upstream and the pool instead.
fn seeded(
    seeding: Option<thread::ScopedJoinHandle<'_, Result<seed::Staged>>>,
    cache: &Path,
) -> Result<Option<Seeded>> {
    let Some(seeding) = seeding else {
        return Ok(None);
    };
    match seeding.join().unwrap_or(Err(crate::error::Error::Worker)) {
        Ok(staged) => staged.install(cache).map(Some),
        Err(error) => {
            eprintln!(
                "Lake cache: restoring without the seed: {:?}",
                covalence_lib_error::miette::Report::new(error)
            );
            Ok(None)
        }
    }
}

fn key(url: &str, scope: &str) -> Result<String> {
    let prefix = format!("{BASE}/a/{scope}/");
    let name = url
        .strip_prefix(&prefix)
        .ok_or_else(|| invalid("Lake requested a URL outside the configured scope"))?;
    match name.strip_suffix(".art") {
        Some(hash) if mapping::hex(hash, 16) => Ok(hash.to_owned()),
        _ => Err(invalid("Lake requested an invalid cache object")),
    }
}

fn report(log: &Mutex<Vec<u8>>, index: usize, found: Option<u64>) -> Result<()> {
    let mut row = encode(
        &json!({ "urlnum": index, "exitcode": 0, "http_code": if found.is_some() { 200 } else { 404 }, "response_code": if found.is_some() { 200 } else { 404 }, "size_download": found.unwrap_or(0), "content_type": "application/octet-stream" }),
    )?;
    row.push(b'\n');
    log.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .extend_from_slice(&row);
    Ok(())
}

/// Stream one artifact from the pool into a new file at `path`.
/// Downloads `cid` to `path` whole or not at all. Lake skips a download whose
/// path exists and reads the file at once, so a file written in place could
/// be read half-written by another build on the host: `leantar` then calls
/// the archive corrupted.
fn fetch(store: &Blobs, cid: &Sha256, path: &Path) -> Result<Option<u64>> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("artifact has no parent"))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| invalid("artifact has no name"))?;
    let mut size = None;
    let file = crate::outputs::stage_download(parent, name, 16 * 1024, false, |out| {
        size = crate::demand::body(|| store.get_to(cid, out))?;
        Ok(size)
    })?;
    if let Some(staged) = file {
        staged.commit().operation("place Lake artifact")?;
    } else {
        eprintln!("{cid} is missing from the pool");
    }
    Ok(size)
}

/// Serves one artifact a build finds missing; a miss makes Lake build it.
fn download_file(
    store: &Blobs,
    request: &Request,
    artifacts: &Path,
    path: &Path,
    log: &mut Vec<u8>,
    index: &SessionIndex,
) -> Result<u8> {
    let url = request.args.last().map(String::as_str).unwrap_or_default();
    let hash = key(url, &request.scope)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid("output has no parent"))?
        .canonicalize()
        .operation("locate download parent")?;
    if parent != artifacts
        || !path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(hash.as_str()))
            .is_some_and(|extension| extension.starts_with('.') && !extension.ends_with(".tmp"))
    {
        return Err(invalid("unsafe artifact destination"));
    }
    let Some(cid) = index.get(&hash) else {
        log.extend_from_slice(format!("{hash} is not in the installed maps\n").as_bytes());
        // curl's exit status for an HTTP error under `--fail`.
        return Ok(22);
    };
    match fetch(store, cid, path)? {
        Some(_) => Ok(0),
        None => Ok(22),
    }
}

/// The configuration file of a bulk download, if `args` are one.
///
/// Lake before nightly-2026-11-05 passed `--retry 3` after `-L`; later Lake
/// retries failed transfers itself and omits it.
fn bulk_config(args: &[String]) -> Option<&str> {
    let args = match args {
        [z, x, get, l, retry, count, rest @ ..] if retry == "--retry" && count == "3" => {
            let head = [z, x, get, l];
            return (head == ["-Z", "-X", "GET", "-L"])
                .then(|| bulk_tail(rest))
                .flatten();
        }
        [z, x, get, l, rest @ ..] if [z, x, get, l] == ["-Z", "-X", "GET", "-L"] => rest,
        _ => return None,
    };
    bulk_tail(args)
}

fn bulk_tail(args: &[String]) -> Option<&str> {
    match args {
        [s, w, format, config, path]
            if [s, w, format, config] == ["-s", "-w", FORMAT, "--config"] =>
        {
            Some(path)
        }
        _ => None,
    }
}

/// One `curl` of Lake's that the pool answers. For a bucket, its stand-in
/// hands it to the process that ran Lake: the stand-in holds no AWS
/// credentials, since Lake and the lakefiles it runs get none
/// ([`Project::lake`]).
#[derive(Debug, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Request {
    pub scope: String,
    /// The session's artifact index: what an artifact download may serve.
    pub index: Option<PathBuf>,
    pub args: Vec<String>,
}

impl Request {
    fn index(&self) -> Result<&Path> {
        self.index
            .as_deref()
            .ok_or_else(|| invalid("missing artifact index"))
    }

    /// The input path and outputs file of an outputs lookup, if this is one.
    pub fn outputs(&self) -> Option<(&str, &Path)> {
        match &self.args[..] {
            [s, big_s, f, o, path, l, url]
                if [s, big_s, f, o, l] == ["-s", "-S", "-f", "-o", "-L"] =>
            {
                url.strip_prefix(&format!("{BASE}/o/"))
                    .map(|rest| (rest, Path::new(path)))
            }
            _ => None,
        }
    }
}

/// Lake's `curl`, run as its `CURL`: a request for another service goes to
/// `curl`, and one the pool answers is answered from a local pool here, else
/// by the process that ran Lake ([`crate::outputs::respond`]). Beside a
/// local pool, which is offline, another service's request is a miss.
pub(crate) fn download(args: &[String]) -> Result<ExitCode> {
    let scope =
        env::var("COVALENCE_LAKE_SCOPE").map_err(|_| invalid("missing Lake transfer scope"))?;
    mapping::segment_path(&scope)?;
    let url = args.last().map(String::as_str).unwrap_or_default();
    if !(bulk_config(args).is_some() || url.starts_with(&format!("{BASE}/"))) {
        if storage::local_pool()?.is_some() {
            eprintln!("Lake cache: the local pool is offline; not fetching {url}");
            // curl's exit status for an HTTP error under `--fail`: Lake
            // builds what it cannot fetch.
            return Ok(ExitCode::from(22));
        }
        // Another service's request, such as a dependency artifact.
        let mut curl = Command::new("curl");
        crate::project::without_aws(curl.args(args), env::vars_os().map(|(name, _)| name));
        let status = curl.status().operation("start curl")?;
        return Ok(status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .map_or(ExitCode::FAILURE, ExitCode::from));
    }
    let request = Request {
        scope,
        index: env::var_os("COVALENCE_LAKE_INDEX").map(PathBuf::from),
        args: args.to_vec(),
    };
    crate::outputs::respond(&request)
}

/// Serve an artifact download of Lake's from the pool `kv`, in the process
/// that holds it: one file, or a bulk download whose status rows go to
/// `log`, as curl writes them to its stderr. Curl's exit status.
pub(crate) fn serve(
    kv: &Arc<dyn Kv>,
    request: &Request,
    artifacts: &Path,
    log: &mut Vec<u8>,
    published: Option<&PublishedIndex>,
) -> Result<u8> {
    let args = &request.args;
    let index = || match published {
        Some(active) => active.resolve(&request.scope, request.index()?),
        None => SessionIndex::read(request.index()?).map(Arc::new),
    };
    let store = pool::blobs(kv.clone(), &request.scope)?;
    let file = ["-s", "-S", "-f", "-o"];
    if args.len() == file.len() + 3 && args[..file.len()] == file && args[file.len() + 1] == "-L" {
        return download_file(
            &store,
            request,
            artifacts,
            Path::new(&args[file.len()]),
            log,
            &*index()?,
        );
    }
    let Some(config) = bulk_config(args) else {
        return Err(invalid("unsupported Lake download protocol"));
    };
    let config = fs::read_to_string(config).operation("read Lake transfer configuration")?;
    let lines = config.lines().collect::<Vec<_>>();
    if lines.is_empty() || !lines.len().is_multiple_of(2) {
        return Err(invalid("incomplete Lake transfer configuration"));
    }
    let index = index()?;
    let mut destinations = BTreeSet::new();
    // Validate every requested artifact before starting any downloads.
    let transfers = lines
        .as_chunks::<2>()
        .0
        .iter()
        .map(|lines| {
            let url: String = json(
                lines[0]
                    .strip_prefix("url = ")
                    .ok_or_else(|| invalid("expected Lake download URL"))?
                    .as_bytes(),
            )?;
            let path: PathBuf = json(
                lines[1]
                    .strip_prefix("-o ")
                    .ok_or_else(|| invalid("expected Lake output path"))?
                    .as_bytes(),
            )?;
            let hash = key(&url, &request.scope)?;
            let parent = path
                .parent()
                .ok_or_else(|| invalid("output has no parent"))?
                .canonicalize()
                .operation("locate download parent")?;
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| invalid("invalid download filename"))?;
            if parent != artifacts
                || !name.starts_with(&hash)
                || !name.ends_with(".tmp")
                || !destinations.insert(path.clone())
            {
                return Err(invalid("unsafe or duplicate artifact destination"));
            }
            let cid = index
                .get(&hash)
                .ok_or_else(|| invalid("requested artifact is absent from the installed maps"))?;
            Ok((*cid, path))
        })
        .collect::<Result<Vec<_>>>()?;
    let rows = Mutex::new(Vec::new());
    storage::parallel(&transfers, |index, (cid, path)| {
        report(&rows, index, fetch(&store, cid, path)?)
    })?;
    log.extend(
        rows.into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(index: &SessionIndex) -> BTreeMap<String, Sha256> {
        index
            .0
            .iter()
            .map(|(hash, cid)| (format!("{hash:016x}"), *cid))
            .collect()
    }

    #[test]
    fn one_run_per_host_seeds_a_workspace_and_a_dead_holder_frees_it() {
        let cache = tempfile::tempdir().unwrap();
        let held = seed_lock(cache.path(), "linux-x86_64/s", "t/p", "t/p").unwrap();
        // Another workspace seeds at once.
        drop(seed_lock(cache.path(), "linux-x86_64/s", "t/q", "t/q").unwrap());
        let (sent, waited) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let cache = cache.path().to_owned();
            move || {
                let lock = seed_lock(&cache, "linux-x86_64/s", "t/p", "t/p").unwrap();
                sent.send(()).unwrap();
                lock
            }
        });
        assert!(
            waited
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err()
        );
        // Closing the holder's descriptor, as its process's death does,
        // releases the lock.
        drop(held);
        waited
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        drop(waiter.join().unwrap());
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn a_download_appears_whole_or_not_at_all() {
        use covalence_kv_memory::MemoryKv;
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        let staging = tempfile::tempdir().unwrap();
        let source = staging.path().join("source");
        fs::write(&source, vec![7u8; 1 << 20]).unwrap();
        let (cid, _) = crate::blobs::hash_file(&source).unwrap();
        blobs.put_file(&cid, &source).unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let name = format!("{:016x}.ltar", crate::lake_hash::of(&vec![7u8; 1 << 20]));
        let path = artifacts.path().join(&name);
        assert_eq!(fetch(&blobs, &cid, &path).unwrap(), Some(1 << 20));
        assert_eq!(fs::read(&path).unwrap(), fs::read(&source).unwrap());
        // A second download of the same content finds it placed.
        assert_eq!(fetch(&blobs, &cid, &path).unwrap(), Some(1 << 20));
        // A miss leaves nothing behind, not even a staged file.
        let missing = artifacts.path().join("fedcba9876543210.ltar");
        let (other, _) = crate::blobs::hash_file(&staging.path().join("source")).unwrap();
        let empty = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        assert_eq!(fetch(&empty, &other, &missing).unwrap(), None);
        let names: Vec<_> = fs::read_dir(artifacts.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [name.as_str()]);
    }

    #[test]
    fn root_batches_are_disjoint_and_reproduce_the_whole_mapping_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.jsonl");
        let mut outputs = BTreeMap::new();
        for (size, parallel, count) in [
            (SPLIT_AT - 1, true, 1),
            (SPLIT_AT, true, 2),
            (SPLIT_AT + 1, false, 1),
            (SPLIT_AT + 1, true, 2),
        ] {
            for n in outputs.len()..size {
                outputs.insert(format!("{n:016x}"), format!(r#"["{n:016x}.ir",true]"#));
            }
            let files = write_mappings(path.clone(), &outputs, parallel).unwrap();
            assert_eq!(files.len(), count);
            let mut rows = Vec::new();
            for file in files {
                let batch = mapping::outputs(&file).unwrap();
                assert!(!batch.is_empty());
                rows.extend(batch);
            }
            assert!(rows.iter().map(|(k, v)| (k, v)).eq(&outputs));
        }
    }

    #[test]
    fn a_late_bad_or_multiline_descriptor_keeps_lakes_single_input_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.jsonl");
        let mut outputs: BTreeMap<_, _> = (0..SPLIT_AT)
            .map(|n| (format!("{n:016x}"), "null".to_owned()))
            .collect();
        for bad in ["[", "null\n", "null]\n[\"0000000000000000\",true"] {
            *outputs.last_entry().unwrap().get_mut() = bad.into();
            let files = write_mappings(path.clone(), &outputs, true).unwrap();
            assert_eq!(files, std::slice::from_ref(&path));
            assert!(
                fs::read_to_string(&path)
                    .unwrap()
                    .ends_with(&format!(",{bad}]\n"))
            );
        }
    }

    #[test]
    fn overlap_downloads_only_the_workspace_and_stages_every_map_in_order() {
        use covalence_lib_cid::Format;
        let map = |name: &str, workspace, byte| {
            let package = Package {
                name: name.into(),
                dir: PathBuf::new(),
                source: Source::Repository,
            };
            (
                package,
                workspace,
                Cid::new(Format::DRISL_BLAKE3, &[byte; 32]).unwrap(),
            )
        };
        let maps = [
            map("dep", false, 1),
            map("root", true, 2),
            map("path", false, 3),
        ];
        let caller = thread::current().id();
        for (batch, overlap, ahead) in [
            (&maps[..], true, true),
            (&maps[..], false, false),
            (&maps[1..], true, false),
            (&maps[..1], true, false),
        ] {
            let mut staged = Vec::new();
            stage_maps(
                batch,
                overlap,
                |root| {
                    assert_eq!(thread::current().id() != caller, ahead && root == maps[1].2);
                    Ok(root.digest()[0] as usize)
                },
                |(_, _, root), count| {
                    assert_eq!(thread::current().id(), caller);
                    assert_eq!(count, root.digest()[0] as usize);
                    staged.push(*root);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(staged, batch.iter().map(|m| m.2).collect::<Vec<_>>());
        }
        let mut staged = Vec::new();
        let error = stage_maps(
            &maps,
            true,
            |root| {
                if root == maps[1].2 {
                    return Err(invalid("bad root map"));
                }
                Ok(1)
            },
            |(package, _, _), _| {
                staged.push(package.name.as_str());
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "bad root map");
        assert_eq!(staged, ["dep"]);
    }

    #[test]
    fn install_indexes_the_lazy_target_but_only_the_eager_transfer() {
        use covalence_kv_memory::MemoryKv;

        let dir = tempfile::tempdir().unwrap();
        let project = Project {
            root: dir.path().to_owned(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: dir.path().join("record"),
            lean: crate::toolchain::Lean::default(),
        };
        let package = Package {
            name: "demo".into(),
            dir: PathBuf::new(),
            source: Source::Repository,
        };
        let cache = dir.path().join("cache");
        let outputs = cache.join("outputs/demo");
        let artifacts = cache.join("artifacts");
        fs::create_dir_all(&outputs).unwrap();
        fs::create_dir_all(&artifacts).unwrap();
        let hash = |i| format!("{:016x}", crate::lake_hash::of(&[i]));
        let row = |i| {
            let input = format!("{i:016x}");
            let name = format!("{}.art", hash(i));
            let record = json!({"data": name}).to_string();
            fs::write(outputs.join(format!("{input}.json")), record).unwrap();
            fs::write(artifacts.join(&name), [i]).unwrap();
            let entry = pool::Entry {
                output: json!(name).to_string(),
                artifacts: BTreeMap::from([(name, Sha256::of(&[i]))]),
            };
            (input, entry)
        };
        let shared = row(2);
        let old = BTreeMap::from([row(1), shared.clone()]);
        let new = BTreeMap::from([shared, row(3)]);
        // Seeded outputs need no Lake process, but must still be indexed.
        let install = |rows: &BTreeMap<_, _>, lazy| {
            let local = Local::at(cache.clone()).unwrap();
            let root = pool::build(local.nodes(), rows).unwrap().root();
            let installs = [(package.clone(), true, root)];
            let seeded = Seeded::from([(package.name.clone(), rows.keys().cloned().collect())]);
            let kv = MemoryKv::default().into_dyn();
            let mut session = Session::new(&project, &kv, "test", local).unwrap();
            session
                .install(&project, &installs, lazy, &seeded, &BTreeMap::new())
                .unwrap();
            session.index
        };
        let expected = |ids: &[u8]| -> BTreeMap<_, _> {
            ids.iter().map(|&i| (hash(i), Sha256::of(&[i]))).collect()
        };
        assert_eq!(bindings(&install(&old, true)), expected(&[1, 2]));
        assert_eq!(bindings(&install(&old, false)), expected(&[1, 2]));
        // The lazy index keeps the unchanged row, never the removed one.
        let delta = install(&new, true);
        assert_eq!(bindings(&delta), expected(&[2, 3]));
        assert_eq!(install(&new, true), delta);
        assert_eq!(bindings(&install(&new, false)), expected(&[3]));
        assert!(bindings(&install(&new, false)).is_empty());
        // An installed root with a missing artifact is not a usable base.
        fs::remove_file(artifacts.join(format!("{}.art", hash(2)))).unwrap();
        assert_eq!(bindings(&install(&new, false)), expected(&[2, 3]));
    }

    #[test]
    fn a_missing_local_input_does_not_hide_a_bad_installed_link_or_leak_a_partial_index() {
        use covalence_kv_memory::MemoryKv;

        let dir = tempfile::tempdir().unwrap();
        let project = Project {
            root: dir.path().to_owned(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: dir.path().join("record"),
            lean: crate::toolchain::Lean::default(),
        };
        let package = Package {
            name: "demo".into(),
            dir: PathBuf::new(),
            source: Source::Repository,
        };
        let local = Local::at(dir.path().join("cache")).unwrap();
        let row = |i, name: &str| {
            (
                format!("{i:016x}"),
                pool::Entry {
                    output: json!(name).to_string(),
                    artifacts: BTreeMap::from([(name.to_owned(), Sha256::of(&[i]))]),
                },
            )
        };
        let rows = BTreeMap::from([
            row(1, "0123456789abcdef.ir"),
            row(2, "0123456789abcdef.bad/name"),
        ]);
        let bad = pool::build(local.nodes(), &rows).unwrap().root();
        let empty = pool::build(local.nodes(), &BTreeMap::new()).unwrap().root();
        let kv = MemoryKv::default().into_dyn();
        let mut session = Session::new(&project, &kv, "test", local).unwrap();
        Arc::make_mut(&mut session.index).insert("0123456789abcdef.c", Sha256::of(b"previous"));
        let previous = encode(&*session.index).unwrap();
        // A seed covering even the bad row cannot hide a malformed target
        // or publish the first row's CID before the walk finishes.
        let seeded = Seeded::from([(package.name.clone(), rows.keys().cloned().collect())]);
        for lazy in [true, false] {
            let error = session
                .install(
                    &project,
                    &[(package.clone(), true, bad)],
                    lazy,
                    &seeded,
                    &BTreeMap::new(),
                )
                .unwrap_err();
            assert_eq!(error.to_string(), "malformed revision map entry");
            assert_eq!(encode(&*session.index).unwrap(), previous);
            for level in [Installed::Mappings, Installed::Artifacts] {
                assert_eq!(
                    session.local.installed(level, "test", "demo").unwrap(),
                    None
                );
            }
        }
        session
            .local
            .set_installed(Installed::Mappings, "test", "demo", bad)
            .unwrap();
        // Check both a staged index and a base whose links are discarded.
        for target in [bad, empty] {
            let error = session
                .install(
                    &project,
                    &[(package.clone(), true, target)],
                    true,
                    &Seeded::new(),
                    &BTreeMap::new(),
                )
                .unwrap_err();
            assert_eq!(error.to_string(), "malformed revision map entry");
            assert_eq!(encode(&*session.index).unwrap(), previous);
            assert_eq!(
                session
                    .local
                    .installed(Installed::Mappings, "test", "demo")
                    .unwrap(),
                Some(bad)
            );
        }
    }

    #[test]
    fn session_index_keeps_the_last_cid_per_hash_in_order() {
        let mut index = SessionIndex::default();
        let mut expected = BTreeMap::new();
        assert_eq!(encode(&index).unwrap(), b"{}");
        for (name, byte) in [
            ("ffffffffffffffff.olean.private", b'a'),
            ("0000000000000001", b'b'),
            ("ffffffffffffffff.ir", b'c'),
            ("0000000000000000.art", b'd'),
            ("0000000000000000.art", b'e'),
        ] {
            let cid = Sha256::of(&[byte]);
            index.insert(name, cid);
            expected.insert(&name[..16], cid.to_string());
            let actual = encode(&index).unwrap();
            assert_eq!(actual, encode(&expected).unwrap());
            assert_eq!(index.get(&name[..16]), Some(&cid));
        }
    }

    #[test]
    fn streamed_session_index_matches_sorted_json_across_buffers_and_packages() {
        let mut index = SessionIndex::default();
        let mut expected = BTreeMap::new();
        for package in [0, 1] {
            let mut incoming = SessionIndex::default();
            for i in 0..2048u64 {
                let key = format!("{:016x}", (i + package * 1024).reverse_bits());
                let cid = Sha256::of(&i.to_le_bytes());
                incoming.insert(&format!("{key}.olean"), cid);
                expected.insert(key, cid.to_string());
            }
            index.merge(incoming);
            let mut bytes = Vec::new();
            index.write_json(&mut bytes).unwrap();
            assert_eq!(bytes, encode(&expected).unwrap());
        }
    }

    #[test]
    fn compacted_links_keep_install_order_across_overlapping_packages() {
        let mut index = SessionIndex::default();
        let mut expected = BTreeMap::new();
        for package in 0..3u64 {
            let mut incoming = SessionIndex::default();
            // Force several growths within one prefix, with both repeated
            // and new keys. Many suffixes can name the same download hash.
            for i in 0..12_000u64 {
                let key = format!("{:016x}", (i * 733) % 3001 + package * 1000);
                let cid = Sha256::of(&(package * 12_000 + i).to_le_bytes());
                incoming.insert(&format!("{key}.part{i}"), cid);
                expected.insert(key, cid.to_string());
            }
            index.merge(incoming);
            // A later direct insert must also win over a compacted run.
            let cid = Sha256::of(&package.to_le_bytes());
            index.insert("0000000000000abc", cid);
            expected.insert("0000000000000abc".to_owned(), cid.to_string());
            let mut actual = Vec::new();
            index.write_json(&mut actual).unwrap();
            assert_eq!(actual, encode(&expected).unwrap());
            assert_eq!(actual, encode(&index).unwrap());
        }
    }

    #[test]
    fn repeated_links_do_not_accumulate_one_row_per_occurrence() {
        let mut index = SessionIndex::default();
        let first = Sha256::of(b"first");
        let last = Sha256::of(b"last");
        for _ in 0..100_000 {
            index.insert("ffffffffffffffff.ir", first);
        }
        index.insert("ffffffffffffffff.olean", last);
        assert!(index.0.len() == 1);
        assert_eq!(
            encode(&index).unwrap(),
            encode(&BTreeMap::from([("ffffffffffffffff", last.to_string())])).unwrap()
        );
    }

    #[test]
    fn session_index_propagates_a_failed_final_flush() {
        struct Fails;
        impl Write for Fails {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }
        let error = SessionIndex::default().write_json(Fails).unwrap_err();
        assert_eq!(error.to_string(), "flush failed");
    }

    #[test]
    fn one_shot_lookups_require_the_complete_index_and_use_the_last_binding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.json");
        let a = "0000000000000001";
        let b = "0000000000000002";
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let lookup = |key: &str| SessionIndex::read(&path).map(|idx| idx.get(key).copied());
        let ordered = format!(r#"{{"{a}":"{first}","{b}":"{second}"}}"#);
        for text in [
            ordered.clone(),
            format!(r#"{{"{b}":"{second}","{a}":"{first}"}}"#),
            format!(r#"{{"{a}":"{second}","{b}":"{second}","{a}":"{first}"}}"#),
            format!(r#"{{"{a}":"bad","000000000000000\u0031":"{first}","{b}":"{second}"}}"#),
        ] {
            fs::write(&path, text).unwrap();
            assert_eq!(lookup(a).unwrap(), Some(first));
            assert_eq!(lookup(b).unwrap(), Some(second));
            assert_eq!(lookup("0000000000000003").unwrap(), None);
        }
        for text in [
            format!(r#"{{"{a}":"{first}","{a}":"bad"}}"#),
            format!(r#"{{"{a}":"{first}","{b}":"bad"}}"#),
            format!("{ordered} {{}}"),
            ordered[..ordered.len() - 1].to_owned(),
        ] {
            fs::write(&path, text).unwrap();
            let error = SessionIndex::read(&path).unwrap_err().to_string();
            for key in [a, "0000000000000003"] {
                assert_eq!(lookup(key).unwrap_err().to_string(), error);
            }
        }
    }

    #[test]
    fn socket_index_is_bound_to_scope_and_session_not_caller_bytes() {
        let cache = PublishedIndex::default();
        let path = Path::new("session");
        let mut index = Arc::new(SessionIndex::default());
        cache.publish("s", path, &index);
        assert!(Arc::ptr_eq(&index, &cache.resolve("s", path).unwrap()));
        assert!(cache.resolve("other", path).is_err());
        assert!(cache.resolve("s", Path::new("other")).is_err());
        Arc::make_mut(&mut index);
        assert!(cache.resolve("s", path).is_err());
        cache.publish("s", path, &index);
        drop(index);
        assert!(cache.resolve("s", path).is_err());
    }

    #[test]
    fn this_process_serves_an_artifact_its_lake_asks_for() {
        use covalence_kv_memory::MemoryKv;
        let kv = MemoryKv::default().into_dyn();
        let scope = "linux-x86_64/s";
        let bytes = vec![7u8; 1 << 16];
        let staging = tempfile::tempdir().unwrap();
        let source = staging.path().join("source");
        fs::write(&source, &bytes).unwrap();
        let (cid, _) = crate::blobs::hash_file(&source).unwrap();
        pool::blobs(kv.clone(), scope)
            .unwrap()
            .put_file(&cid, &source)
            .unwrap();
        let hash = format!("{:016x}", crate::lake_hash::of(&bytes));
        let index = staging.path().join("index.json");
        fs::write(
            &index,
            encode(&BTreeMap::from([(hash.clone(), cid.to_string())])).unwrap(),
        )
        .unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let artifacts = artifacts.path().canonicalize().unwrap();
        let ask = |hash: &str| Request {
            scope: scope.to_owned(),
            index: Some(index.clone()),
            args: argv(&[
                "-s",
                "-S",
                "-f",
                "-o",
                artifacts.join(format!("{hash}.ltar")).to_str().unwrap(),
                "-L",
                &format!("{BASE}/a/{scope}/{hash}.art"),
            ]),
        };
        let mut log = Vec::new();
        let cache = PublishedIndex::default();
        // A valid requested entry does not excuse a bad later CID or trailing
        // data. Neither may authorize a download or populate the cache.
        let valid = fs::read_to_string(&index).unwrap();
        for bad in [
            format!(r#"{{"{hash}":"{cid}","other":"invalid"}}"#),
            format!("{valid}!"),
        ] {
            fs::write(&index, bad).unwrap();
            assert!(serve(&kv, &ask(&hash), &artifacts, &mut log, None).is_err());
            assert!(serve(&kv, &ask(&hash), &artifacts, &mut log, Some(&cache)).is_err());
            assert!(fs::read_dir(&artifacts).unwrap().next().is_none());
        }
        fs::write(&index, valid).unwrap();
        let active = Arc::new(SessionIndex::read(&index).unwrap());
        cache.publish(scope, &index, &active);
        fs::remove_file(&index).unwrap();
        assert_eq!(
            serve(&kv, &ask(&hash), &artifacts, &mut log, Some(&cache)).unwrap(),
            0
        );
        assert_eq!(
            fs::read(artifacts.join(format!("{hash}.ltar"))).unwrap(),
            bytes
        );
        // One the installed maps do not name is a miss, as curl's 404.
        let other = "fedcba9876543210";
        assert_eq!(
            serve(&kv, &ask(other), &artifacts, &mut log, Some(&cache)).unwrap(),
            22
        );
        assert_eq!(
            str::from_utf8(&log).unwrap(),
            format!("{other} is not in the installed maps\n")
        );
        // Removing permission from a warm index must prevent another download.
        let destination = artifacts.join(format!("{hash}.ltar"));
        fs::remove_file(&destination).unwrap();
        let empty = Arc::new(SessionIndex::default());
        cache.publish(scope, &index, &empty);
        assert_eq!(
            serve(&kv, &ask(&hash), &artifacts, &mut log, Some(&cache)).unwrap(),
            22
        );
        assert!(!destination.exists());
        // An outputs lookup is the service's own.
        let lookup = Request {
            args: argv(&[
                "-s",
                "-S",
                "-f",
                "-o",
                "/c/outputs/p/i.json",
                "-L",
                &format!("{BASE}/o/{scope}/p/i.json"),
            ]),
            ..ask(&hash)
        };
        assert_eq!(
            lookup.outputs(),
            Some((
                &*format!("{scope}/p/i.json"),
                Path::new("/c/outputs/p/i.json")
            ))
        );
        assert_eq!(ask(&hash).outputs(), None);
    }

    #[test]
    fn bulk_downloads_match_lake_before_and_after_nightly_2026_11_05() {
        // Lake at nightly-2026-11-05 (lean4#14725) and later.
        let current = argv(&[
            "-Z", "-X", "GET", "-L", "-s", "-w", FORMAT, "--config", "/t/c",
        ]);
        assert_eq!(bulk_config(&current), Some("/t/c"));
        // Lake at nightly-2026-10-30 and earlier.
        let earlier = argv(&[
            "-Z", "-X", "GET", "-L", "--retry", "3", "-s", "-w", FORMAT, "--config", "/t/c",
        ]);
        assert_eq!(bulk_config(&earlier), Some("/t/c"));
        for other in [
            argv(&[
                "-Z", "-X", "PUT", "-L", "-s", "-w", FORMAT, "--config", "/t/c",
            ]),
            argv(&["-Z", "-X", "GET", "-L", "-s", "-w", FORMAT, "--config"]),
            argv(&[
                "-Z", "-X", "GET", "-L", "--retry", "9", "-s", "-w", FORMAT, "--config", "/t/c",
            ]),
            argv(&[
                "-s",
                "-S",
                "-f",
                "-o",
                "/t/a",
                "-L",
                "https://example.invalid/a",
            ]),
        ] {
            assert_eq!(bulk_config(&other), None, "{other:?}");
        }
    }
}
