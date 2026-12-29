use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use covalence_lib_serde::{Deserialize, Serialize};

use covalence_kv_trait::Kv;
use covalence_lib_cid::{Bdasl, Cid};

use crate::{
    archives,
    error::{IoResult, Result, invalid},
    local::{Installed, Local},
    mapping, pool,
    project::{Package, Project, Source, package_name, run},
    restore::Session,
    seed::Seeded,
    storage,
};

/// Mathlib's Lake configuration naming the cache services of its snapshot.
///
/// Mappings fetched with `--mappings-only` keep naming these services, so any
/// later build that may download those artifacts needs this configuration.
pub(crate) fn config(project: &Project) -> PathBuf {
    project
        .root
        .join(".lake/packages/mathlib/.meta/lake-config.toml")
}

/// Restores each Git dependency's published build of its pin; with targets,
/// only mappings, then a build of what the targets need.
pub(crate) fn fetch(project: &Project, kv: &Arc<dyn Kv>, targets: &[String]) -> Result<()> {
    run("Lake", project.lake()?.args(["env", "true"]))?;
    let scope = project.identity()?.scope;
    let lazy = !targets.is_empty();
    let mut session = Session::new(project, kv, &scope, Local::open(project)?)?;
    upstream(project, session.local(), lazy, &BTreeSet::new())?;
    let installs = resolve_pins(project, kv, &session, None)?;
    session.install(
        project,
        &installs,
        lazy,
        &Seeded::new(),
        &Default::default(),
    )?;
    if lazy {
        session.build(project, targets)?;
    }
    Ok(())
}

/// [`fetch`] without the pool, as on a host with no pool credentials: the
/// upstream snapshots only, then a build of `targets`, in which the Git
/// dependency pins build from source.
pub(crate) fn upstream_only(project: &Project, targets: &[String]) -> Result<()> {
    println!(
        "Lake cache: LAKE_CI_BUCKET is unset: installing the upstream snapshots only; Git dependency pins build from source"
    );
    run("Lake", project.lake()?.args(["env", "true"]))?;
    let lazy = !targets.is_empty();
    upstream(project, &Local::open(project)?, lazy, &BTreeSet::new())?;
    if lazy {
        run(
            "Lake dependency build",
            project
                .lake()?
                .env("LAKE_CONFIG", config(project))
                .args(["build", "--wfail"])
                .args(targets),
        )?;
    }
    Ok(())
}

/// Install the Mathlib/CSLib snapshot from upstream, except the snapshots in
/// `seeded`, whose every mapping a seed holds. A pool map holds only the
/// closures its publishers built, so upstream's snapshot comes first and the
/// pool's maps of the [`pins`] go on top of it.
pub(crate) fn upstream(
    project: &Project,
    local: &Local,
    lazy: bool,
    seeded: &BTreeSet<Snapshot>,
) -> Result<()> {
    let level = if lazy {
        Installed::Mappings
    } else {
        Installed::Artifacts
    };
    for snapshot in snapshots(project)? {
        if seeded.contains(&snapshot) || installed(local, level, &snapshot)? {
            continue;
        }
        let mut command = project.lake()?;
        command.env("LAKE_CONFIG", config(project)).args([
            "cache",
            "get",
            &format!("--package={}", snapshot.package),
            &format!("--rev={}", snapshot.revision),
            &format!("--scope={}", snapshot.scope),
        ]);
        if lazy {
            command.arg("--mappings-only");
        }
        run("Lake dependency cache", &mut command)?;
        if !lazy {
            unpack_snapshot(project, local, &snapshot.package, &snapshot.revision)?;
        }
        local.set_upstream_installed(level, &snapshot.request())?;
    }
    Ok(())
}

/// Whether this host installed `level` of `snapshot` and Lake's cache still
/// holds it: the mappings Lake downloaded, and with artifacts, every
/// artifact they name.
fn installed(local: &Local, level: Installed, snapshot: &Snapshot) -> Result<bool> {
    if !local.upstream_installed(level, &snapshot.request()) {
        return Ok(false);
    }
    let revisions = snapshot.revisions(local.directory());
    let mut intact = revisions.is_file();
    if intact && matches!(level, Installed::Artifacts) {
        let artifacts = local.directory().join("artifacts");
        // A bad mapping is an error. Only file lookup failures mean a miss.
        intact = mapping::ArtifactFiles::read(&revisions)?
            .check(&artifacts)
            .is_ok();
    }
    if !intact {
        println!(
            "Lake cache: Lake's cache lacks the installed {} snapshot; installing it again",
            snapshot.package
        );
    }
    Ok(intact)
}

/// One upstream Mathlib/CSLib snapshot: a package's mappings at a revision
/// in a cache scope of the upstream service.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub package: String,
    pub revision: String,
    pub scope: String,
}

impl Snapshot {
    pub fn request(&self) -> [&str; 3] {
        [&self.package, &self.revision, &self.scope]
    }

    /// Where Lake keeps the mappings it downloaded for this snapshot
    /// (lean4 nightly-2026-11-05, `Lake/Config/Cache.lean`, `revisionPath`).
    pub fn revisions(&self, cache: &Path) -> PathBuf {
        cache
            .join("revisions")
            .join(package_name(&self.package))
            .join(format!("{}.jsonl", self.revision))
    }
}

/// Each Git dependency with a published build of its pin, and that build's
/// map root. On a fresh host, overlap slow map reads with seed download.
pub(crate) fn pins(
    project: &Project,
    kv: &Arc<dyn Kv>,
    session: &Session,
) -> Result<Vec<(Package, bool, Cid<Bdasl>)>> {
    // With fast reads, competing with seed extraction for disk time can
    // cost more than the round trips saved. Sample the pointer GETs we
    // already need. Require even the fastest hit to take at least 16 ms.
    let bucket = std::env::var_os(storage::POOL_DIR).is_none_or(|dir| dir.is_empty());
    resolve_pins(
        project,
        kv,
        session,
        bucket.then_some(Duration::from_millis(16)),
    )
}

fn resolve_pins(
    project: &Project,
    kv: &Arc<dyn Kv>,
    session: &Session,
    prefetch_after: Option<Duration>,
) -> Result<Vec<(Package, bool, Cid<Bdasl>)>> {
    let pinned = project
        .packages()?
        .into_iter()
        .filter_map(|package| match &package.source {
            Source::Git { commit, .. } => Some(
                project
                    .revision_key(session.scope(), &package, commit)
                    .map(|key| (package, key)),
            ),
            Source::Repository => None,
        })
        .collect::<Result<Vec<_>>>()?;
    let roots = storage::parallel(&pinned, |_, (_, key)| {
        let start = Instant::now();
        let root = storage::pointer(&**kv, key)?;
        Ok(root.map(|root| (root, start.elapsed())))
    })?;
    let fastest = roots.iter().flatten().map(|(_, time)| *time).min();
    let installs: Vec<_> = pinned
        .into_iter()
        .zip(roots)
        .filter_map(|((package, _), hit)| hit.map(|(root, _)| (package, false, root)))
        .collect();
    // A seed stages outputs privately while we look up the pins. Their
    // absence is only a cold-cache hint, never a reason to skip install.
    if let (Some(limit), Some(time)) = (prefetch_after, fastest)
        && time >= limit
        && !session.local().directory().join("outputs").exists()
    {
        let remote = pool::store(kv.clone(), session.scope())?;
        let local = session.local().nodes();
        // Each tree already downloads its levels in parallel. Keep one
        // tree in flight and let later pins reuse any shared subtrees.
        // Session::install still checks each root and installs mappings
        // and markers in order, after the seed.
        let mut nodes = 0;
        for (_, _, root) in &installs {
            nodes += pool::download_nodes(&remote, &*local, *root)?;
        }
        if nodes > 0 {
            println!("Lake cache: prefetched {nodes} dependency map nodes");
        }
    }
    Ok(installs)
}

/// The upstream snapshots of this workspace's Git dependencies, which
/// Mathlib's checkout configures.
pub(crate) fn snapshots(project: &Project) -> Result<Vec<Snapshot>> {
    if !config(project).exists() {
        return Ok(Vec::new());
    }
    let names = project
        .packages()?
        .into_iter()
        .filter(|package| matches!(package.source, Source::Git { .. }))
        .map(|package| package.name)
        .collect::<BTreeSet<_>>();
    let snapshot = project.git(&["-C", ".lake/packages/mathlib", "rev-parse", "HEAD"])?;
    let toolchain =
        fs::read_to_string(project.root.join("lean-toolchain")).operation("read Lean toolchain")?;
    let mut snapshots = Vec::new();
    for (name, upstream) in [
        ("mathlib", "mathlib4"),
        ("cslib", "cslib"),
        ("batteries", "batteries"),
        ("Qq", "quote4"),
        ("aesop", "aesop"),
        ("proofwidgets", "ProofWidgets4"),
        ("plausible", "plausible"),
        ("LeanSearchClient", "LeanSearchClient"),
        ("importGraph", "import-graph"),
        ("Cli", "lean4-cli"),
    ] {
        if !names.contains(name) {
            continue;
        }
        let revision = if name == "cslib" {
            project.git(&["-C", ".lake/packages/cslib", "rev-parse", "HEAD"])?
        } else {
            snapshot.clone()
        };
        snapshots.push(Snapshot {
            package: name.to_owned(),
            revision,
            scope: format!("{}/{upstream}", toolchain.trim()),
        });
    }
    Ok(snapshots)
}

/// Decodes the archives of `package`'s upstream snapshot at `revision`, which
/// Lake just downloaded, and installs their outputs as its mappings, so Lake
/// unpacks none of them.
fn unpack_snapshot(project: &Project, local: &Local, package: &str, revision: &str) -> Result<()> {
    let revisions = Snapshot {
        package: package.to_owned(),
        revision: revision.to_owned(),
        scope: String::new(),
    }
    .revisions(local.directory());
    if !revisions.is_file() {
        return Err(invalid(format!(
            "Lake kept no mappings for {package} at {}",
            revisions.display()
        )));
    }
    let outputs = mapping::outputs(&revisions)?;
    let unpacked = archives::expand(&local.directory().join("artifacts"), &outputs)?;
    if unpacked.is_empty() {
        return Ok(());
    }
    let file = tempfile::NamedTempFile::new().operation("stage upstream mappings")?;
    mapping::write(file.path(), &unpacked)?;
    run(
        "Lake dependency cache",
        project
            .lake()?
            .env("LAKE_CONFIG", config(project))
            .args(["cache", "add", &format!("--package={package}")])
            .arg(file.path()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_pins_cache_checked_nodes_but_do_not_install_the_map() {
        use covalence_kv_memory::MemoryKv;
        use std::collections::BTreeMap;

        let dir = tempfile::tempdir().unwrap();
        let project = Project {
            root: dir.path().to_owned(),
            repository: "o/workspace".into(),
            workspace: String::new(),
            record: dir.path().join("record"),
            lean: crate::toolchain::Lean::default(),
        };
        let rev = "a".repeat(40);
        let git = |name| {
            serde_json::json!({
                "type": "git", "url": "o/lib", "rev": rev, "name": name
            })
        };
        let manifest = serde_json::json!({
            "name": "root", "packages": [git("b"), git("unpublished"), git("a")]
        });
        fs::write(dir.path().join("lake-manifest.json"), manifest.to_string()).unwrap();
        let kv = MemoryKv::default().into_dyn();
        let remote = Arc::new(pool::store(kv.clone(), "scope").unwrap());
        let root = pool::build(remote.clone(), &BTreeMap::new())
            .unwrap()
            .root();
        for name in ["a", "b"] {
            let key = pool::revision_key("scope", "o/lib", &rev, name).unwrap();
            kv.put(key.as_bytes(), root.to_string().into()).unwrap();
        }
        let cache = dir.path().join("cache");
        let local = Local::at(cache.clone()).unwrap();
        let session = Session::new(&project, &kv, "scope", local).unwrap();
        let key = remote.key(&root.raw_blake3().unwrap());
        let saved = kv.get(key.as_bytes()).unwrap().unwrap();
        kv.put(key.as_bytes(), "broken".into()).unwrap();
        // A warm lookup defers the read to install. On a cold bucket
        // lookup corruption must fail early, even if two pins share a root.
        fs::create_dir(cache.join("outputs")).unwrap();
        let resolve = |limit| resolve_pins(&project, &kv, &session, limit);
        let slow = Some(Duration::ZERO);
        let expected = resolve(slow).unwrap();
        assert_eq!(expected.len(), 2);
        assert_eq!(expected[0].0.name, "b");
        assert_eq!(expected[1].0.name, "a");
        fs::remove_dir(cache.join("outputs")).unwrap();
        assert_eq!(resolve(None).unwrap(), expected);
        assert_eq!(resolve(Some(Duration::MAX)).unwrap(), expected);
        assert!(matches!(
            resolve(slow),
            Err(crate::error::Error::Cas { .. })
        ));
        kv.put(key.as_bytes(), saved).unwrap();
        assert_eq!(resolve(slow).unwrap(), expected);
        let local = session.local();
        assert!(local.nodes().has(&root.into()).unwrap());
        kv.erase(key.as_bytes()).unwrap();
        assert_eq!(resolve(slow).unwrap(), expected);
        assert!(!cache.join("outputs").exists());
        for (package, _, _) in expected {
            for level in [Installed::Mappings, Installed::Artifacts] {
                assert_eq!(
                    local.installed(level, "scope", &package.name).unwrap(),
                    None
                );
            }
        }
    }

    #[test]
    fn an_incomplete_snapshot_is_a_miss_but_a_bad_mapping_is_an_error() {
        let cache = tempfile::tempdir().unwrap();
        let local = Local::at(cache.path().to_owned()).unwrap();
        let snapshot = Snapshot {
            package: "demo".into(),
            revision: "abc".into(),
            scope: "scope".into(),
        };
        let level = Installed::Artifacts;
        local
            .set_upstream_installed(level, &snapshot.request())
            .unwrap();
        let check = || installed(&local, level, &snapshot);
        let map = snapshot.revisions(cache.path());
        fs::create_dir_all(map.parent().unwrap()).unwrap();
        let row = format!("\"{}\"\n[\"0000000000000000\",1]\n", mapping::SCHEMA);
        fs::write(&map, &row).unwrap();
        assert!(!check().unwrap());
        assert!(installed(&local, Installed::Mappings, &snapshot).unwrap());
        let dir = cache.path().join("artifacts");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("0000000000000001.art");
        fs::write(&file, b"ok").unwrap();
        assert!(check().unwrap());
        fs::remove_file(file).unwrap();
        assert!(!check().unwrap());
        fs::write(&map, row + "[").unwrap();
        assert!(matches!(check(), Err(crate::error::Error::Json { .. })));
    }
}
