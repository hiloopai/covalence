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
    io::{self, Read, Write},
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
    serde::{Serializer, de, ser::SerializeMap},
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

const INDEX_ROW: usize = 81;

// Partition by the first hex digit so only one part needs sort scratch
// at a time, and the sorted parts concatenate in byte order.
type IndexPart = Vec<([u8; 16], Sha256)>;

#[derive(Default)]
struct SessionIndex([IndexPart; 16]);

impl SessionIndex {
    fn insert(&mut self, name: &str, cid: Sha256) {
        let hash = name.as_bytes().first_chunk().expect("validated Lake hash");
        let prefix = (hash[0] as char).to_digit(16).expect("validated Lake hash");
        Self::push(&mut self.0[prefix as usize], (*hash, cid));
    }

    fn push(part: &mut IndexPart, row: ([u8; 16], Sha256)) {
        // Allow a small batch before sorting. At capacity, keep only the
        // distinct hashes and make room for at least that many new links.
        // This bounds both repeated links and the cost of sorting again.
        if part.len() == part.capacity() && part.len() >= 512 {
            Self::compact(part);
            part.reserve(part.len());
        }
        part.push(row);
    }

    fn compact(part: &mut IndexPart) {
        // Stable order makes the last CID for each hash win, even across
        // earlier compactions and package boundaries.
        part.sort_by_key(|&(hash, _)| u128::from_be_bytes(hash));
        part.dedup_by(|later, earlier| {
            if later.0 != earlier.0 {
                return false;
            }
            earlier.1 = later.1;
            true
        });
    }

    // Commit only a fully checked walk. Later packages win on collisions.
    fn merge(&mut self, other: Self) {
        for (part, incoming) in self.0.iter_mut().zip(other.0) {
            if part.is_empty() {
                *part = incoming;
            } else {
                for row in incoming {
                    Self::push(part, row);
                }
            }
        }
    }

    fn ordered(&mut self) -> OrderedIndex<'_> {
        for part in &mut self.0 {
            Self::compact(part);
        }
        OrderedIndex(&self.0)
    }
}

struct OrderedIndex<'a>(&'a [IndexPart]);

impl OrderedIndex<'_> {
    fn len(&self) -> usize {
        self.0.iter().map(Vec::len).sum()
    }

    // Compact JSON has 16 hash digits, a 59-byte raw SHA-256 CID, four
    // quotes, a colon and a separator per row. The last brace replaces
    // the final comma. This hint only selects the output buffer.
    fn encoded_size(&self) -> usize {
        self.len()
            .saturating_mul(INDEX_ROW)
            .saturating_add(1)
            .max(2)
    }

    fn write_json(&self, writer: impl Write) -> io::Result<()> {
        let capacity = self.encoded_size().min(128 << 10);
        let mut out = io::BufWriter::with_capacity(capacity, writer);
        serde_json::to_writer(&mut out, self)?;
        out.flush()
    }
}

impl Serialize for OrderedIndex<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (hash, cid) in self.0.iter().flatten() {
            let hash = str::from_utf8(hash).expect("validated Lake hash");
            map.serialize_entry(hash, &format_args!("{cid}"))?;
        }
        map.end()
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
    index: SessionIndex,
    published: Option<Arc<LargeIndex>>,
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
        let mut session = Self {
            directory,
            scope: scope.to_owned(),
            local,
            remote: pool::store(kv.clone(), scope)?,
            blobs: pool::blobs(kv.clone(), scope)?,
            index: SessionIndex::default(),
            published: None,
            configured: false,
            deferred_seed: false,
        };
        session.save_index(false)?;
        Ok(session)
    }

    /// The host-wide local layer.
    pub fn local(&self) -> &Local {
        &self.local
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    fn save_index(&mut self, lazy: bool) -> Result<()> {
        const SAVE: &str = "save artifact index";
        let path = self.directory.path().join("index.json");
        let index = self.index.ordered();
        // Only materialize the JSON when the build can lend it to the service.
        // Check the actual bytes again before retaining them.
        self.published = if lazy
            && LargeIndex::lendable(index.encoded_size())
            && env::var_os("LAKE_CI_BUCKET").is_some()
        {
            let bytes = encode(&index)?;
            crate::atomic::write(&path, &bytes, SAVE)?;
            LargeIndex::published(bytes)
        } else {
            crate::atomic::write_with(&path, SAVE, |file| index.write_json(file))?;
            None
        };
        Ok(())
    }

    /// Lake, configured to fetch through this session.
    pub fn lake(&self, project: &Project) -> Result<Command> {
        let mut command = project.lake()?;
        command
            .env("LAKE_CONFIG", self.directory.path().join("config.toml"))
            .env(
                "CURL",
                env::current_exe().operation("locate cache executable")?,
            )
            .env("COVALENCE_LAKE_SCOPE", &self.scope)
            .env(
                "COVALENCE_LAKE_INDEX",
                self.directory.path().join("index.json"),
            );
        crate::outputs::lookups(&mut command, project, &self.scope)?;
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
        let overlap =
            self.deferred_seed && env::var_os(storage::POOL_DIR).is_none_or(|dir| dir.is_empty());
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
                self.index.merge(index);
            } else {
                // Eager installs serve only the transfer. Without a base the
                // transfer already covers the whole target.
                for entry in entries.values() {
                    for (name, cid) in &entry.artifacts {
                        self.index.insert(name, *cid);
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
                let parallel =
                    *root_package && thread::available_parallelism().is_ok_and(|n| n.get() > 1);
                for part in write_mappings(file, &outputs, parallel)? {
                    files.push((package, *root_package, part));
                }
            }
            Ok(())
        })?;
        self.save_index(lazy)?;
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
        // No more installs. Release the construction map before Lake can
        // ask for its first artifact. Keep the session directory alive.
        drop(self.index);
        if let Some(index) = &self.published {
            index.lend();
        }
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

/// The CIDs of the artifacts this session may serve, by Lake hash.
#[derive(Debug, PartialEq, Eq)]
enum Index {
    // Session writes unique 16-byte keys in ascending byte order. Keep that
    // run directly, without allocating a tree and a string per entry.
    Ordered(Box<[([u8; 16], Sha256)]>),
    General(BTreeMap<String, Sha256>),
}

impl Index {
    fn get(&self, key: &str) -> Option<&Sha256> {
        match self {
            Self::Ordered(rows) => {
                let hash: &[u8; 16] = key.as_bytes().try_into().ok()?;
                let pos = rows.binary_search_by_key(&hash, |(name, _)| name).ok()?;
                Some(&rows[pos].1)
            }
            Self::General(map) => map.get(key),
        }
    }
}

/// One retained index per socket service. The local stand-in serves just one
/// request and needs no cache. Never trust the caller's path or file times as
/// evidence that the set of permitted artifacts is unchanged.
#[derive(Default)]
pub(crate) struct IndexCache {
    saved: RwLock<Option<Arc<CachedIndex>>>,
    // Let cold readers compare against the input even while the writer
    // is parsing it. Only `saved` can supply a validated map.
    pending: Mutex<Weak<Vec<u8>>>,
    in_flight: Mutex<Weak<LargeIndex>>,
}

// The socket cache retains at most one input, up to about 200k entries.
const MAX_CACHED_BYTES: usize = 16 << 20;
// Bound the serialized copy kept by the producing build too (~400k entries).
const MAX_BUILD_BYTES: usize = 32 << 20;

// A build can lend the socket service its own serialized index across
// successive waves of downloads. The service owns neither it nor its map.
// Concurrent builds may displace the hint: every reader must still compare
// its own file through EOF. Never register bytes supplied by a request.
static BUILD_INDEX: Mutex<Weak<LargeIndex>> = Mutex::new(Weak::new());

struct LargeIndex {
    bytes: Vec<u8>,
    decoded: Mutex<Option<Arc<Index>>>,
}

impl LargeIndex {
    fn new(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            bytes,
            decoded: Mutex::new(None),
        })
    }

    fn lendable(size: usize) -> bool {
        // Smaller indexes already fit the service cache. Bound the extra
        // storage even for a very large workspace, and decode only on demand.
        size > MAX_CACHED_BYTES && size <= MAX_BUILD_BYTES
    }

    fn published(mut bytes: Vec<u8>) -> Option<Arc<Self>> {
        if !Self::lendable(bytes.len()) {
            return None;
        }
        bytes.shrink_to_fit();
        Some(Self::new(bytes))
    }

    fn lend(self: &Arc<Self>) {
        *BUILD_INDEX.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(self);
    }

    fn result(&self) -> Result<Arc<Index>> {
        let mut shared = self.decoded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(decoded) = &*shared {
            return Ok(decoded.clone());
        }
        let decoded = Arc::new(decode_index(&self.bytes)?);
        *shared = Some(decoded.clone());
        Ok(decoded)
    }
}

impl IndexCache {
    fn pending_input(&self) -> Option<Arc<Vec<u8>>> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
    }

    // Compare against an overlapping reader or the build's published bytes.
    // File length is only a hint to avoid displacing the small-index fast
    // path. Only an exact comparison through EOF can reuse the result.
    fn large_input(&self, file: &fs::File) -> Option<Arc<LargeIndex>> {
        let active = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .or_else(|| {
                BUILD_INDEX
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .upgrade()
            })?;
        let meta = file.metadata().ok()?;
        (meta.is_file() && meta.len() == active.bytes.len() as u64).then_some(active)
    }

    fn decode_bounded(&self, bytes: Arc<Vec<u8>>) -> Result<Arc<Index>> {
        // Another reader may have installed these bytes since our snapshot.
        let mut saved = self.saved.write().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = &*saved
            && (Arc::ptr_eq(&previous.bytes, &bytes) || previous.bytes == bytes)
        {
            return Ok(previous.decoded.clone());
        }
        // Publish only the immutable input. If decoding fails, the last
        // reader drops it and the previous validated entry stays intact.
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&bytes);
        let decoded = Arc::new(decode_index(&bytes)?);
        *saved = Some(Arc::new(CachedIndex {
            bytes,
            decoded: decoded.clone(),
        }));
        Ok(decoded)
    }

    fn decode_large(&self, bytes: Vec<u8>) -> Result<Arc<Index>> {
        let mut slot = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.upgrade() {
            drop(slot);
            // Compare outside the service lock. Unrelated inputs never wait
            // for the active decode, even if the files have the same size.
            if active.bytes != bytes {
                drop(active);
                return decode_index(&bytes).map(Arc::new);
            }
            drop(bytes);
            return active.result();
        }
        let active = LargeIndex::new(bytes);
        *slot = Arc::downgrade(&active);
        drop(slot);
        active.result()
    }
}

struct CachedIndex {
    bytes: Arc<Vec<u8>>,
    decoded: Arc<Index>,
}

// Check the entire input, including EOF, without a copy per concurrent hit.
// On a mismatch keep the matching prefix and finish reading the same file.
fn changed_index(mut input: impl Read, previous: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let mut buffer = [0; 64 * 1024];
    let mut offset = 0;
    loop {
        let n = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n == 0 {
            return Ok((offset != previous.len()).then(|| previous[..offset].to_vec()));
        }
        if !previous[offset..].starts_with(&buffer[..n]) {
            let mut bytes = Vec::with_capacity(offset + n);
            bytes.extend_from_slice(&previous[..offset]);
            bytes.extend_from_slice(&buffer[..n]);
            input.read_to_end(&mut bytes)?;
            return Ok(Some(bytes));
        }
        offset += n;
    }
}

fn index(path: &Path, cache: Option<&IndexCache>) -> Result<Arc<Index>> {
    const READ: &str = "read artifact index";
    let Some(cache) = cache else {
        return decode_index(&fs::read(path).operation(READ)?).map(Arc::new);
    };
    // Compare hits outside the lock. If another request is decoding, keep
    // reading independently rather than queuing unrelated files behind it.
    let file = fs::File::open(path).operation(READ)?;
    let mut bytes = if let Some(active) = cache.large_input(&file) {
        let Some(bytes) = changed_index(file, &active.bytes).operation(READ)? else {
            return active.result();
        };
        bytes
    } else if let Some(previous) = cache.saved.try_read().ok().and_then(|slot| slot.clone()) {
        let Some(bytes) = changed_index(file, &previous.bytes).operation(READ)? else {
            return Ok(previous.decoded.clone());
        };
        bytes
    } else if let Some(input) = cache.pending_input() {
        let Some(bytes) = changed_index(file, &input).operation(READ)? else {
            return cache.decode_bounded(input);
        };
        bytes
    } else {
        let mut bytes = Vec::new();
        let mut file = file;
        file.read_to_end(&mut bytes).operation(READ)?;
        bytes
    };
    if bytes.len() > MAX_CACHED_BYTES {
        return cache.decode_large(bytes);
    }
    bytes.shrink_to_fit();
    cache.decode_bounded(Arc::new(bytes))
}

// Session writes ordered, unescaped keys and CIDs. Borrow both strings and
// check every CID, even after a match. Discard partial results on any error,
// including trailing data: only the general decoder can resolve duplicates.
fn visit_ordered(
    bytes: &[u8],
    visit: impl FnMut(&str, Sha256) -> std::result::Result<(), &'static str>,
) -> serde_json::Result<()> {
    struct Entries<F>(F);

    impl<'de, F: FnMut(&str, Sha256) -> std::result::Result<(), &'static str>> de::Visitor<'de>
        for Entries<F>
    {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map")
        }

        fn visit_map<M: de::MapAccess<'de>>(
            mut self,
            mut map: M,
        ) -> std::result::Result<(), M::Error> {
            let mut previous = None;
            while let Some((hash, text)) = map.next_entry::<&str, &str>()? {
                if previous.is_some_and(|prev| prev >= hash) {
                    return Err(de::Error::custom("unordered artifact index"));
                }
                previous = Some(hash);
                (self.0)(hash, text.parse().map_err(de::Error::custom)?)
                    .map_err(de::Error::custom)?;
            }
            Ok(())
        }
    }

    let mut reader = serde_json::Deserializer::from_slice(bytes);
    de::Deserializer::deserialize_map(&mut reader, Entries(visit))?;
    reader.end()
}

// Only recognize the exact fixed-width JSON emitted by SessionIndex. The
// two alphabets exclude quotes, escapes and control bytes. Everything else
// goes through the normal JSON reader, including duplicate resolution.
fn session_row(row: &[u8; INDEX_ROW], last: bool) -> Option<([u8; 16], Sha256)> {
    let separator = if last { b'}' } else { b',' };
    let (hash, rest) = row.strip_prefix(b"\"")?.split_first_chunk()?;
    if !mapping::hex(str::from_utf8(hash).ok()?, 16) {
        return None;
    }
    let text = rest
        .strip_prefix(b"\":\"")?
        .strip_suffix(&[b'"', separator])?;
    Some((*hash, str::from_utf8(text).ok()?.parse().ok()?))
}

// Split large sessions directly into the final array. A one-shot lookup
// maps to (), so it allocates no per-row storage. Never use even a single
// result unless every worker checked its full slice, including the split keys.
fn session_rows<T: Copy + Send>(
    bytes: &[u8],
    map: impl Fn(([u8; 16], Sha256)) -> T + Sync,
) -> Option<Vec<T>> {
    const MIN_ROWS: usize = 4096;
    let (rows, extra) = bytes.strip_prefix(b"{")?.as_chunks::<INDEX_ROW>();
    if !extra.is_empty() || rows.len() < MIN_ROWS {
        return None;
    }
    let first = session_row(&rows[0], false)?;
    // Don't multiply the thread budget across concurrent service requests.
    // A busy or single-core host can still check the same rows inline.
    static PARALLEL: Mutex<()> = Mutex::new(());
    let permit = PARALLEL.try_lock().ok();
    let workers = if permit.is_some() {
        thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4)
            .min(rows.len() / MIN_ROWS)
    } else {
        1
    };
    let mut output = vec![map(first); rows.len()];
    let check = |start: usize, slice: &mut [T]| {
        for (offset, slot) in slice.iter_mut().enumerate() {
            let i = start + offset;
            let row = session_row(&rows[i], i + 1 == rows.len())?;
            // Compare with the original preceding key even at a split.
            if rows[i - 1][1..17] >= row.0[..] {
                return None;
            }
            *slot = map(row);
        }
        Some(())
    };
    thread::scope(|scope| {
        let width = (rows.len() - 1).div_ceil(workers);
        let mut chunks = output[1..].chunks_mut(width);
        let local = chunks.next()?;
        let mut tasks = Vec::new();
        for (i, chunk) in chunks.enumerate() {
            let start = 1 + (i + 1) * width;
            tasks.push(
                thread::Builder::new()
                    .spawn_scoped(scope, move || check(start, chunk))
                    .ok()?,
            );
        }
        let mut checked = check(1, local);
        for task in tasks {
            checked = checked.and(task.join().ok().flatten());
        }
        checked
    })?;
    Some(output)
}

fn ordered_index(bytes: &[u8]) -> serde_json::Result<Index> {
    if let Some(rows) = session_rows(bytes, std::convert::identity) {
        return Ok(Index::Ordered(rows.into_boxed_slice()));
    }
    let mut rows = Vec::new();
    visit_ordered(bytes, |hash, cid| {
        // Nonstandard keys remain legal in the general reader. Never
        // truncate a longer key to a hash prefix.
        let name = hash
            .as_bytes()
            .try_into()
            .map_err(|_| "nonstandard artifact key width")?;
        rows.push((name, cid));
        Ok(())
    })?;
    Ok(Index::Ordered(rows.into_boxed_slice()))
}

fn decode_index(bytes: &[u8]) -> Result<Index> {
    ordered_index(bytes).or_else(|_| general_index(bytes).map(Index::General))
}

fn general_index(bytes: &[u8]) -> Result<BTreeMap<String, Sha256>> {
    // Preserve arbitrary order, escaping, diagnostics and last-key wins:
    // a later duplicate can replace even an invalid CID string.
    let index: BTreeMap<String, String> = json(bytes)?;
    index
        .into_iter()
        .map(|(hash, cid)| {
            Ok((
                hash,
                cid.parse()
                    .map_err(|_| invalid("invalid artifact index CID"))?,
            ))
        })
        .collect()
}

// A local stand-in exits after this one request. Unlike the socket service
// or a bulk transfer it has no use for the other rows after validation.
fn lookup(path: &Path, cache: Option<&IndexCache>, key: &str) -> Result<Option<Sha256>> {
    if cache.is_some() {
        return Ok(index(path, cache)?.get(key).copied());
    }
    let bytes = fs::read(path).operation("read artifact index")?;
    let matched = std::sync::OnceLock::new();
    if session_rows(&bytes, |(hash, cid)| {
        if hash == key.as_bytes() {
            matched.get_or_init(|| cid);
        }
    })
    .is_some()
    {
        return Ok(matched.into_inner());
    }
    let mut found = None;
    let checked = visit_ordered(&bytes, |hash, cid| {
        if hash == key {
            found = Some(cid);
        }
        Ok(())
    });
    if checked.is_ok() {
        Ok(found)
    } else {
        Ok(general_index(&bytes)?.get(key).copied())
    }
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
    let mut pending = tempfile::NamedTempFile::new_in(parent).operation("stage Lake artifact")?;
    let Some(bytes) = crate::demand::body(|| store.get_to(cid, &mut pending))? else {
        eprintln!("{cid} is missing from the pool");
        return Ok(None);
    };
    pending.flush().operation("flush Lake artifact")?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("artifact has no name"))?;
    crate::lake_hash::check_file(name, pending.path())?;
    match pending.persist_noclobber(path) {
        Ok(_) => Ok(Some(bytes)),
        // Another download placed the same content first.
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(Some(bytes)),
        Err(error) => Err(error.error).operation("place Lake artifact"),
    }
}

/// Serves one artifact a build finds missing; a miss makes Lake build it.
fn download_file(
    store: &Blobs,
    request: &Request,
    artifacts: &Path,
    path: &Path,
    log: &mut Vec<u8>,
    cache: Option<&IndexCache>,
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
    let Some(cid) = lookup(request.index()?, cache, &hash)? else {
        log.extend_from_slice(format!("{hash} is not in the installed maps\n").as_bytes());
        // curl's exit status for an HTTP error under `--fail`.
        return Ok(22);
    };
    match fetch(store, &cid, path)? {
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
    cache: Option<&IndexCache>,
) -> Result<u8> {
    let args = &request.args;
    let store = pool::blobs(kv.clone(), &request.scope)?;
    let file = ["-s", "-S", "-f", "-o"];
    if args.len() == file.len() + 3 && args[..file.len()] == file && args[file.len() + 1] == "-L" {
        return download_file(
            &store,
            request,
            artifacts,
            Path::new(&args[file.len()]),
            log,
            cache,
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
    let index = index(request.index()?, cache)?;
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

    fn bindings(index: &Index) -> BTreeMap<String, Sha256> {
        match index {
            Index::Ordered(rows) => rows
                .iter()
                .map(|(hash, cid)| (str::from_utf8(hash).unwrap().to_owned(), *cid))
                .collect(),
            Index::General(map) => map.clone(),
        }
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
            index(&session.directory.path().join("index.json"), None).unwrap()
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
        session
            .index
            .insert("0123456789abcdef.c", Sha256::of(b"previous"));
        let previous = encode(&session.index.ordered()).unwrap();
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
            assert_eq!(encode(&session.index.ordered()).unwrap(), previous);
            assert_eq!(
                fs::read(session.directory.path().join("index.json")).unwrap(),
                b"{}"
            );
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
            assert_eq!(encode(&session.index.ordered()).unwrap(), previous);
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
        assert_eq!(encode(&index.ordered()).unwrap(), b"{}");
        assert_eq!(index.ordered().encoded_size(), 2);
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
            let actual = encode(&index.ordered()).unwrap();
            assert_eq!(actual, encode(&expected).unwrap());
            assert_eq!(ordered_index(&actual).unwrap().get(&name[..16]), Some(&cid));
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
            let ordered = index.ordered();
            ordered.write_json(&mut bytes).unwrap();
            assert_eq!(bytes.len(), ordered.encoded_size());
            assert_eq!(bytes, encode(&expected).unwrap());
            assert!(ordered_index(&bytes).is_ok());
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
            let ordered = index.ordered();
            let mut actual = Vec::new();
            ordered.write_json(&mut actual).unwrap();
            assert_eq!(actual.len(), ordered.encoded_size());
            assert_eq!(actual, encode(&expected).unwrap());
            assert_eq!(actual, encode(&index.ordered()).unwrap());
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
        assert!(index.0.iter().map(Vec::len).sum::<usize>() <= 512);
        assert_eq!(
            encode(&index.ordered()).unwrap(),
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
        let error = SessionIndex::default()
            .ordered()
            .write_json(Fails)
            .unwrap_err();
        assert_eq!(error.to_string(), "flush failed");
    }

    #[test]
    fn ordered_index_matches_escaped_unordered_and_repeated_entries() {
        let a = "0000000000000001";
        let b = "0000000000000002";
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let expected = BTreeMap::from([(a.to_owned(), first), (b.to_owned(), second)]);
        let bytes = encode(&BTreeMap::from([
            (a, first.to_string()),
            (b, second.to_string()),
        ]))
        .unwrap();
        assert_eq!(bindings(&ordered_index(&bytes).unwrap()), expected);
        for text in [
            format!(r#"{{"{b}":"{second}","{a}":"{first}"}}"#),
            format!(r#"{{"{a}":"{second}","{a}":"{first}","{b}":"{second}"}}"#),
            format!(r#"{{"{a}":"bad","000000000000000\u0031":"{first}","{b}":"{second}"}}"#),
            String::from_utf8(bytes)
                .unwrap()
                .replace("\":\"b", r#"":"\u0062"#),
        ] {
            assert_eq!(bindings(&decode_index(text.as_bytes()).unwrap()), expected);
        }
        let bad = format!(r#"{{"{a}":"{first}","{a}":"bad"}}"#);
        assert_eq!(
            decode_index(bad.as_bytes()).unwrap_err().to_string(),
            "invalid artifact index CID"
        );
    }

    #[test]
    fn flat_index_matches_the_general_reader_at_boundaries_and_gaps() {
        let entries: BTreeMap<_, _> = (1_u64..=513)
            .step_by(2)
            .map(|n| {
                (
                    format!("{n:016x}"),
                    Sha256::of(&n.to_le_bytes()).to_string(),
                )
            })
            .collect();
        let bytes = encode(&entries).unwrap();
        let index = decode_index(&bytes).unwrap();
        assert!(matches!(index, Index::Ordered(_)));
        let reference = general_index(&bytes).unwrap();
        for n in 0..=514 {
            let key = format!("{n:016x}");
            assert_eq!(index.get(&key), reference.get(&key));
        }
        assert_eq!(index.get("0000000000000001.extra"), None);
        assert_eq!(index.get("1"), None);
    }

    #[test]
    fn nonstandard_keys_do_not_alias_hashes_or_hide_invalid_cids() {
        let hash = "0000000000000001";
        let longer = format!("{hash}.extra");
        let cid = Sha256::of(b"first");
        let text = format!(r#"{{"{longer}":"{cid}","x":"{cid}"}}"#);
        let index = decode_index(text.as_bytes()).unwrap();
        assert_eq!(index.get(hash), None);
        assert_eq!(index.get(&longer), Some(&cid));
        assert_eq!(index.get("x"), Some(&cid));
        let bad = format!(r#"{{"{hash}":"{cid}","{longer}":"bad"}}"#);
        assert!(decode_index(bad.as_bytes()).is_err());
    }

    #[test]
    fn one_shot_lookups_require_the_complete_index_and_use_the_last_binding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.json");
        let a = "0000000000000001";
        let b = "0000000000000002";
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let ordered = format!(r#"{{"{a}":"{first}","{b}":"{second}"}}"#);
        for text in [
            ordered.clone(),
            format!(r#"{{"{b}":"{second}","{a}":"{first}"}}"#),
            format!(r#"{{"{a}":"{second}","{b}":"{second}","{a}":"{first}"}}"#),
            format!(r#"{{"{a}":"bad","000000000000000\u0031":"{first}","{b}":"{second}"}}"#),
        ] {
            fs::write(&path, text).unwrap();
            assert_eq!(lookup(&path, None, a).unwrap(), Some(first));
            assert_eq!(lookup(&path, None, b).unwrap(), Some(second));
            assert_eq!(lookup(&path, None, "0000000000000003").unwrap(), None);
        }
        for text in [
            format!(r#"{{"{a}":"{first}","{a}":"bad"}}"#),
            format!(r#"{{"{a}":"{first}","{b}":"bad"}}"#),
            format!("{ordered} {{}}"),
            ordered[..ordered.len() - 1].to_owned(),
        ] {
            fs::write(&path, text).unwrap();
            let error = index(&path, None).unwrap_err().to_string();
            for key in [a, "0000000000000003"] {
                assert_eq!(lookup(&path, None, key).unwrap_err().to_string(), error);
            }
        }
    }

    #[test]
    fn session_slices_validate_every_row_before_returning_a_match() {
        let mut source = SessionIndex::default();
        // After the first row, two equal slices meet at key 4097.
        for i in 0..8193u64 {
            source.insert(&format!("{i:016x}"), Sha256::of(&i.to_le_bytes()));
        }
        let bytes = encode(&source.ordered()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let first = "0000000000000000";
        let last = "0000000000002000";
        let reference = general_index(&bytes).unwrap();
        let rows = session_rows(&bytes, std::convert::identity).unwrap();
        assert_eq!(
            bindings(&Index::Ordered(rows.into_boxed_slice())),
            reference
        );
        fs::write(&path, &bytes).unwrap();
        for key in [first, last, "0000000000002001"] {
            assert_eq!(
                lookup(&path, None, key).unwrap(),
                reference.get(key).copied()
            );
        }

        let seam = 1 + 4097 * INDEX_ROW;
        for offset in [
            0,
            seam - 1,
            seam,
            seam + 17,
            seam + 18,
            seam + 19,
            seam + 79,
            bytes.len() - 1,
        ] {
            let mut bad = bytes.clone();
            bad[offset] = b'!';
            assert!(session_rows(&bad, |_| ()).is_none());
            assert!(decode_index(&bad).is_err());
        }
        let mut wrong = bytes.clone();
        let cid = covalence_lib_cid::Blake3::of(b"other algorithm").to_string();
        let tail = bytes.len() - INDEX_ROW + 20;
        wrong[tail..tail + cid.len()].copy_from_slice(cid.as_bytes());
        fs::write(&path, &wrong).unwrap();
        let error = general_index(&wrong).unwrap_err().to_string();
        assert_eq!(decode_index(&wrong).unwrap_err().to_string(), error);
        assert_eq!(lookup(&path, None, first).unwrap_err().to_string(), error);

        // A duplicate straddling the split must still take its last value,
        // even if the first occurrence isn't a valid CID.
        let mut duplicate = bytes;
        duplicate.copy_within(seam + 1..seam + 17, seam + 1 - INDEX_ROW);
        for corrupt in [false, true] {
            if corrupt {
                duplicate[seam - INDEX_ROW + 20] = b'!';
            }
            assert!(session_rows(&duplicate, |_| ()).is_none());
            let expected = general_index(&duplicate).unwrap();
            assert_eq!(bindings(&decode_index(&duplicate).unwrap()), expected);
            fs::write(&path, &duplicate).unwrap();
            for key in ["0000000000001000", "0000000000001001"] {
                assert_eq!(
                    lookup(&path, None, key).unwrap(),
                    expected.get(key).copied()
                );
            }
        }
    }

    #[test]
    fn only_identical_valid_index_bytes_can_reuse_a_decoding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.json");
        let cache = IndexCache::default();
        let load = || index(&path, Some(&cache));
        let hash = "0123456789abcdef";
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let write = |cid: Sha256| {
            fs::write(&path, encode(&json!({hash: cid.to_string()})).unwrap()).unwrap();
        };
        write(first);
        let original = load().unwrap();
        assert!(Arc::ptr_eq(&original, &load().unwrap()));
        // Same path and size, but a different CID. A reader already in flight
        // keeps the snapshot it checked.
        write(second);
        assert_eq!(load().unwrap().get(hash), Some(&second));
        assert_eq!(original.get(hash), Some(&first));
        fs::write(
            &path,
            encode(&json!({hash: second.to_string(), "other": "bad"})).unwrap(),
        )
        .unwrap();
        assert!(load().is_err());
        fs::write(&path, "{").unwrap();
        assert!(load().is_err());
        fs::remove_file(&path).unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn index_reuse_requires_exact_bytes_through_eof() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.json");
        let cache = IndexCache::default();
        let load = || index(&path, Some(&cache));
        let prefix = " ".repeat(512 * 1024);
        let write = |tail: &str| fs::write(&path, format!("{prefix}{tail}")).unwrap();
        write("{}");
        let original = load().unwrap();
        assert!(Arc::ptr_eq(&original, &load().unwrap()));
        for invalid in ["{", "{!", "{}!", r#"{"other":"bad"}"#] {
            write(invalid);
            assert!(load().is_err());
        }
        write("{} ");
        let longer = load().unwrap();
        assert!(!Arc::ptr_eq(&original, &longer));
        write("{}");
        assert!(!Arc::ptr_eq(&longer, &load().unwrap()));
    }

    #[test]
    fn pending_index_shares_input_but_never_authorizes_a_download() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.json");
        let cache = IndexCache::default();
        let load = || index(&path, Some(&cache));
        // Model a reader that published its input but has not installed a map.
        let publish = |bytes| {
            let input = Arc::new(bytes);
            *cache.pending.lock().unwrap() = Arc::downgrade(&input);
            input
        };
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let bad = publish(encode(&json!({"a":first.to_string(), "b":"bad"})).unwrap());
        fs::write(&path, &*bad).unwrap();
        assert!(load().is_err());
        assert!(cache.saved.read().unwrap().is_none());
        drop(bad);
        assert!(cache.pending_input().is_none());

        let row = |cid: Sha256| encode(&json!({"a":cid.to_string()})).unwrap();
        let input = publish(row(first));
        fs::write(&path, &*input).unwrap();
        assert_eq!(load().unwrap().get("a"), Some(&first));
        let saved = cache.saved.write().unwrap().take().unwrap();
        assert!(Arc::ptr_eq(&input, &saved.bytes));

        // Same length, different bytes: do not return the pending mapping.
        fs::write(&path, row(second)).unwrap();
        assert_eq!(load().unwrap().get("a"), Some(&second));
    }

    #[test]
    fn short_index_reads_are_not_eof() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("failed read"))
            }
        }
        let split = || b"{".as_slice().chain(b"}".as_slice());
        assert!(changed_index(split(), b"{}").unwrap().is_none());
        assert!(changed_index(split().chain(Broken), b"{}").is_err());
        assert!(changed_index(split().chain(Broken), b"[]").is_err());
    }

    #[test]
    fn large_indexes_share_only_identical_in_flight_work() {
        let cache = IndexCache::default();
        let hash = "0123456789abcdef";
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let bytes = |cid: Sha256| encode(&json!({hash: cid.to_string()})).unwrap();
        let decoded = Arc::new(decode_index(&bytes(first)).unwrap());
        // Hold the first request open without relying on thread timing.
        let active = Arc::new(LargeIndex {
            bytes: bytes(first),
            decoded: Mutex::new(Some(decoded.clone())),
        });
        *cache.in_flight.lock().unwrap() = Arc::downgrade(&active);
        let load = |cid| cache.decode_large(bytes(cid)).unwrap();
        assert!(Arc::ptr_eq(&decoded, &load(first)));
        assert_eq!(load(second).get(hash), Some(&second));
        assert!(cache.decode_large(b"{\"other\":\"bad\"}".to_vec()).is_err());
        drop(active);
        // Keeping the result alive must not retain the input for reuse.
        assert!(!Arc::ptr_eq(&decoded, &load(first)));
        assert!(cache.in_flight.lock().unwrap().upgrade().is_none());
    }

    #[test]
    fn an_oversized_read_checks_the_tail_and_preserves_the_saved_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let cache = IndexCache::default();
        let load = || index(&path, Some(&cache)).unwrap();
        fs::write(&path, "{}").unwrap();
        let saved = load();

        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        // Model a concurrent decode. Only the final block differs.
        let padded = |cid: Sha256| {
            let mut bytes = vec![b' '; 16 << 20];
            bytes.extend(encode(&json!({"key": cid.to_string()})).unwrap());
            bytes
        };
        let bytes = padded(first);
        let decoded = Arc::new(decode_index(&bytes).unwrap());
        let active = Arc::new(LargeIndex {
            bytes,
            decoded: Mutex::new(Some(decoded.clone())),
        });
        *cache.in_flight.lock().unwrap() = Arc::downgrade(&active);
        fs::write(&path, &active.bytes).unwrap();
        assert!(Arc::ptr_eq(&load(), &decoded));

        let mut changed = padded(second);
        assert_eq!(changed.len(), active.bytes.len());
        fs::write(&path, &changed).unwrap();
        assert_eq!(load().get("key"), Some(&second));
        *changed.last_mut().unwrap() = b'!';
        fs::write(&path, changed).unwrap();
        assert!(index(&path, Some(&cache)).is_err());
        fs::write(&path, "{}").unwrap();
        assert!(Arc::ptr_eq(&load(), &saved));
        drop(active);
        assert!(cache.in_flight.lock().unwrap().upgrade().is_none());
    }

    #[test]
    fn a_build_lends_only_its_exact_index_across_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let cache = IndexCache::default();
        let load = || index(&path, Some(&cache));
        let first = Sha256::of(b"first");
        let second = Sha256::of(b"second");
        let padded = |cid: Sha256| {
            let mut bytes = vec![b' '; MAX_CACHED_BYTES];
            bytes.extend(encode(&json!({"key": cid.to_string()})).unwrap());
            bytes
        };
        assert!(LargeIndex::published(vec![0; MAX_CACHED_BYTES]).is_none());
        assert!(LargeIndex::published(vec![0; MAX_BUILD_BYTES + 1]).is_none());
        let published = LargeIndex::published(padded(first)).unwrap();
        published.lend();
        assert!(published.decoded.lock().unwrap().is_none());
        fs::write(&path, &published.bytes).unwrap();
        let original = load().unwrap();
        assert_eq!(original.get("key"), Some(&first));
        assert!(Arc::ptr_eq(&original, &load().unwrap()));
        assert!(cache.saved.read().unwrap().is_none());

        let mut changed = padded(second);
        assert_eq!(changed.len(), published.bytes.len());
        fs::write(&path, &changed).unwrap();
        assert_eq!(load().unwrap().get("key"), Some(&second));
        *changed.last_mut().unwrap() = b'!';
        fs::write(&path, changed).unwrap();
        assert!(load().is_err());
        fs::remove_file(&path).unwrap();
        assert!(load().is_err());
        fs::write(&path, &published.bytes).unwrap();
        assert!(Arc::ptr_eq(&original, &load().unwrap()));
        drop(published);
        assert!(!Arc::ptr_eq(&original, &load().unwrap()));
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
        let cache = IndexCache::default();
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
            assert!(cache.saved.read().unwrap().is_none());
        }
        fs::write(&index, valid).unwrap();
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
        fs::write(&index, "{}").unwrap();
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
