//! A directory of workspaces sharing one block store.

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::Profile;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_sqlite::Connection;

use crate::{
    Error, RequestId, Workspace, WorkspaceId, WriterCutoff,
    fault::Faults,
    journal::{self, Inode, InodeKind, Meta, Node, State},
    layered::Layered,
    timestamps::Times,
    workspace::{Recovery, remove_incomplete},
};

/// A directory of workspaces and the block store they share.
///
/// - `blocks.sqlite` holds every block the workspaces write. With an
///   upstream store, reads that miss locally fall through to it; writes
///   stay local.
/// - `workspaces/<id>/` holds one workspace's journal, spool and lock.
///
/// Cloning shares the store.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

pub(crate) struct StoreInner {
    dir: PathBuf,
    pub(crate) cas: Arc<dyn Cas>,
    /// `blocks.sqlite` alone.
    pub(crate) local: Arc<SqliteCas>,
    /// Whether reads fall through to an upstream store.
    pub(crate) upstream: bool,
    pub(crate) spool_bytes: Option<u64>,
    /// A second connection to `blocks.sqlite`, whose fully synced commits
    /// sync the write-ahead log every block was written to.
    barrier: Mutex<Connection>,
    faults: Faults,
}

impl StoreInner {
    /// Make the closure of `roots` local: walk it, checking every block, and
    /// store in `blocks.sqlite` each block it lacks, read through the
    /// upstream store. Fails with [`Error::Incomplete`] if a block is
    /// missing everywhere.
    #[tracing::instrument(target = "covalence_cas", name = "cas.workspace.hydrate", skip_all)]
    pub(crate) fn localize(
        &self,
        roots: impl IntoIterator<Item = Cid<Bdasl>>,
    ) -> Result<covalence_cas_vfs::closure::Copied, Error> {
        covalence_cas_vfs::closure::copy(&*self.cas, &*self.local, roots).map_err(|error| {
            match error.missing_block() {
                Some(block) => Error::Incomplete { block },
                None => error.into(),
            }
        })
    }

    /// Check that `blocks.sqlite` alone holds the closure of `roots`,
    /// copying nothing. Fails with [`Error::Incomplete`] if it lacks a block.
    pub(crate) fn check_local(
        &self,
        roots: impl IntoIterator<Item = Cid<Bdasl>>,
    ) -> Result<(), Error> {
        covalence_cas_vfs::closure::copy(&*self.local, &*self.local, roots)
            .map(|_| ())
            .map_err(|error| match error.missing_block() {
                Some(block) => Error::Incomplete { block },
                None => error.into(),
            })
    }

    /// Check the tree `root` in `blocks.sqlite` alone: every directory a
    /// canonical map, every file complete with its recorded length.
    pub(crate) fn verify_tree(&self, profile: Profile, root: Cid<Bdasl>) -> Result<(), Error> {
        covalence_cas_vfs::Tree::open(self.local.clone(), profile, root)
            .verify()
            .map_err(|error| match error.missing_block() {
                Some(block) => Error::Incomplete { block },
                None => error.into(),
            })
    }

    /// Check the file `content` in `blocks.sqlite` alone: every index node
    /// and chunk present, canonical, and of the recorded length.
    pub(crate) fn verify_file(
        &self,
        profile: Profile,
        content: covalence_cas_vfs::Content,
    ) -> Result<(), Error> {
        covalence_cas_vfs::file::verify(&*self.local, profile, content).map_err(|error| match error
            .missing_block()
        {
            Some(block) => Error::Incomplete { block },
            None => error.into(),
        })
    }

    /// Make every block written so far durable.
    pub(crate) fn sync(&self) -> Result<(), Error> {
        let mut db = self
            .barrier
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        journal::durably(&mut db, |tx| {
            tx.execute("UPDATE ws_sync SET n = n + 1 WHERE id = 1", ())?;
            Ok(())
        })
    }
}

/// Take the exclusive lock of the workspace in `dir`.
fn lock(dir: &Path) -> Result<File, Error> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Locked),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

impl Store {
    /// Open or create the store in `dir`, with faults armed from
    /// `COVALENCE_WORKSPACE_FAULTS` (see [`Faults::from_env`]).
    pub fn open(dir: impl AsRef<Path>, upstream: Option<Arc<dyn Cas>>) -> Result<Store, Error> {
        Self::open_with(dir, upstream, Faults::from_env())
    }

    /// Open or create the store in `dir` with `faults` armed.
    pub fn open_with(
        dir: impl AsRef<Path>,
        upstream: Option<Arc<dyn Cas>>,
        faults: Faults,
    ) -> Result<Store, Error> {
        Self::open_with_limits(dir, upstream, faults, None)
    }

    /// Open a store with a per-workspace byte limit across all spool layers.
    ///
    /// Existing data remains readable when it exceeds the limit. New spool
    /// writes fail with storage-full until the workspace has capacity.
    pub fn open_bounded(
        dir: impl AsRef<Path>,
        upstream: Option<Arc<dyn Cas>>,
        spool_bytes: u64,
    ) -> Result<Store, Error> {
        Self::open_with_limits(dir, upstream, Faults::from_env(), Some(spool_bytes))
    }

    fn open_with_limits(
        dir: impl AsRef<Path>,
        upstream: Option<Arc<dyn Cas>>,
        faults: Faults,
        spool_bytes: Option<u64>,
    ) -> Result<Store, Error> {
        let dir = dir.as_ref().to_owned();
        crate::fsx::create_dir_durably(&dir.join("workspaces"))?;
        let path = dir.join("blocks.sqlite");
        let local = Arc::new(SqliteCas::open(&path)?);
        let has_upstream = upstream.is_some();
        let cas: Arc<dyn Cas> = match upstream {
            None => local.clone(),
            Some(upstream) => Arc::new(Layered {
                local: local.clone(),
                upstream,
            }),
        };
        let barrier = Connection::open(&path)?;
        barrier.busy_timeout(std::time::Duration::from_secs(30))?;
        barrier.execute_batch(
            "CREATE TABLE IF NOT EXISTS ws_sync (id INTEGER PRIMARY KEY, n INTEGER NOT NULL);
             INSERT OR IGNORE INTO ws_sync (id, n) VALUES (1, 0);",
        )?;
        Ok(Store {
            inner: Arc::new(StoreInner {
                dir,
                cas,
                local,
                upstream: has_upstream,
                spool_bytes,
                barrier: Mutex::new(barrier),
                faults,
            }),
        })
    }

    /// The block store workspaces read and write: `blocks.sqlite`, over the
    /// upstream store if one was given.
    pub fn cas(&self) -> &Arc<dyn Cas> {
        &self.inner.cas
    }

    /// The local `blocks.sqlite` store, without upstream or scoped-provider fallback.
    pub fn local_blocks(&self) -> &Arc<SqliteCas> {
        &self.inner.local
    }

    /// The store's directory.
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Make every block written so far durable.
    pub fn sync(&self) -> Result<(), Error> {
        self.inner.sync()
    }

    fn workspace_dir(&self, id: WorkspaceId) -> PathBuf {
        self.inner.dir.join("workspaces").join(id.to_hex())
    }

    /// Create workspace `id` over the tree `origin` of `profile`, and open
    /// it.
    ///
    /// The origin's root block must be readable. Fails with
    /// [`Error::Exists`] if `id` exists. Local snapshots of the workspace
    /// claim a fully local closure ([`Closure::Local`](crate::Closure)):
    /// the first one checks the origin's closure, copying from the
    /// upstream store what the local store lacks.
    pub fn create(
        &self,
        id: WorkspaceId,
        profile: Profile,
        origin: Cid<Bdasl>,
        writable: bool,
    ) -> Result<Workspace, Error> {
        self.create_with(id, profile, origin, writable, None)
    }

    /// [`Store::create`], naming an upstream retention claim on the origin's
    /// closure: a seal or pin that keeps it.
    ///
    /// With a claim, local snapshots copy nothing of the origin and claim
    /// [`Closure::RetainedBasis`](crate::Closure): what the workspace wrote
    /// or attached is local, and the rest is retained upstream by the claim.
    /// Such a receipt is not restorable from this node alone until
    /// [`Workspace::verify_closure`] makes the origin's closure local.
    pub fn create_with(
        &self,
        id: WorkspaceId,
        profile: Profile,
        origin: Cid<Bdasl>,
        writable: bool,
        origin_retention: Option<String>,
    ) -> Result<Workspace, Error> {
        self.create_inner(id, profile, origin, writable, origin_retention, None, None)
    }

    /// Start a fresh journal at an authenticated hosted checkpoint. Its fork
    /// origin stays fixed; the live root and previous cursor start at the cut.
    /// The caller must verify the retained trees, receipt and current writer
    /// head. Never overwrite an existing journal or use this for local recovery.
    pub fn resume_hosted(
        &self,
        id: WorkspaceId,
        profile: Profile,
        origin: Cid<Bdasl>,
        checkpoint: HostedCheckpoint,
    ) -> Result<Workspace, Error> {
        if checkpoint.version == 0
            || checkpoint.version >= i64::MAX as u64
            || checkpoint.revision >= i64::MAX as u64
            || !(2..i64::MAX as u64).contains(&checkpoint.successor)
        {
            return Err(Error::Invalid {
                reason: "invalid hosted checkpoint counters",
            });
        }
        self.create_inner(id, profile, origin, true, None, None, Some(checkpoint))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_inner(
        &self,
        id: WorkspaceId,
        profile: Profile,
        origin: Cid<Bdasl>,
        writable: bool,
        origin_retention: Option<String>,
        creation: Option<&[u8; 32]>,
        checkpoint: Option<HostedCheckpoint>,
    ) -> Result<Workspace, Error> {
        let dir = self.workspace_dir(id);
        crate::fsx::create_dir_durably(&dir)?;
        // Hold the workspace's lock from here on, so no other process opens
        // or creates it meanwhile.
        let lock = lock(&dir)?;
        let path = dir.join("journal.sqlite");
        if path.exists() {
            if journal::initialized(&journal::open(&path)?)? {
                return Err(Error::Exists);
            }
            // A creation interrupted before it committed: start again.
            remove_incomplete(&dir)?;
        }
        // Check the origin before recording it.
        let root_times = |link| {
            let tree = covalence_cas_vfs::Tree::open(self.inner.cas.clone(), profile, link);
            tree.list(&covalence_cas_vfs::Path::root(), None, 1)
                .and_then(|_| tree.directory_metadata())
                .map_err(|source| Error::InvalidLink {
                    link,
                    source: Box::new(source),
                })
        };
        let origin_times = root_times(origin)?;
        crate::fsx::create_dir_durably(&dir.join("spool"))?;
        let HostedCheckpoint {
            tree,
            revision,
            version,
            successor,
        } = checkpoint.unwrap_or(HostedCheckpoint {
            tree: origin,
            revision: 0,
            version: 0,
            successor: 1,
        });
        let times = if tree == origin {
            origin_times
        } else {
            root_times(tree)?
        };
        let mut db = journal::open(&dir.join("journal.sqlite"))?;
        self.inner.faults.check("create.journal")?;
        let meta = Meta {
            id,
            profile,
            origin,
            writable,
            origin_retention,
        };
        journal::durably(&mut db, |tx| {
            journal::write_meta(tx, &meta)?;
            if let Some(key) = creation {
                tx.execute(
                    "INSERT INTO ws_meta(key,value) VALUES ('fork_creation',?1)",
                    (key.as_slice(),),
                )?;
            }
            journal::insert_state(
                tx,
                &State {
                    fence: 0,
                    revision,
                    active: successor,
                    previous: tree,
                    version,
                    next_ino: crate::ROOT + 1,
                    synced: revision,
                    clean: true,
                },
            )?;
            journal::insert_inode(
                tx,
                &Inode {
                    ino: crate::ROOT,
                    kind: InodeKind::Directory,
                    link: Some(tree),
                    base_size: 0,
                    target: None,
                },
            )?;
            journal::put_node(
                tx,
                &Node {
                    ino: crate::ROOT,
                    layer: 0,
                    parent: None,
                    name: None,
                    exec: false,
                    size: 0,
                    floor: 0,
                    seq: 0,
                    times: Times(times.times),
                    mode: times.mode,
                    time_writes: [0; 2],
                },
            )
        })?;
        drop(db);
        // Persist the new directory entries: the journal, the spool and the
        // workspace itself.
        File::open(&dir)?.sync_all()?;
        File::open(self.inner.dir.join("workspaces"))?.sync_all()?;
        let (workspace, _) = self.open_locked(id, dir, lock)?;
        Ok(workspace)
    }

    /// Open workspace `id`, recovering it.
    ///
    /// - Takes the workspace's lock, failing with [`Error::Locked`] if
    ///   another process holds it, and advances its writer fence.
    /// - After an unclean shutdown, drops writes newer than the last sync
    ///   whose spool bytes did not survive.
    /// - Finishes an unfinished local snapshot, so retrying its request
    ///   replays the receipt.
    pub fn open_workspace(&self, id: WorkspaceId) -> Result<Workspace, Error> {
        Ok(self.open_workspace_reporting(id)?.0)
    }

    /// [`Store::open_workspace`], also reporting what recovery did.
    pub fn open_workspace_reporting(
        &self,
        id: WorkspaceId,
    ) -> Result<(Workspace, Recovery), Error> {
        let dir = self.workspace_dir(id);
        if !dir.join("journal.sqlite").exists() {
            return Err(Error::NotFound);
        }
        let lock = lock(&dir)?;
        self.open_locked(id, dir, lock)
    }

    /// Replay the exact durable cutoff after the retired daemon has released its journal.
    ///
    /// Takes the same exclusive lock as opening a workspace. Returns `None`
    /// if the journal exists and retirement did not commit. A different
    /// close request fails with [`Error::RequestMismatch`].
    pub fn replay_writer_cutoff(
        &self,
        id: WorkspaceId,
        request: RequestId,
    ) -> Result<Option<WriterCutoff>, Error> {
        let dir = self.workspace_dir(id);
        if !dir.join("journal.sqlite").is_file() {
            return Err(Error::NotFound);
        }
        let _lock = lock(&dir)?;
        let mut db = journal::open(&dir.join("journal.sqlite"))?;
        if journal::read_meta(&db)?.id != id {
            return Err(Error::Corrupt {
                reason: "the journal belongs to another workspace".into(),
            });
        }
        journal::durably(&mut db, |tx| {
            journal::writer_cutoff(tx, id)?
                .map(|cutoff| journal::replay_writer_cutoff(tx, cutoff, request))
                .transpose()
        })
    }

    /// Open workspace `id` in `dir`, whose lock this process holds.
    #[tracing::instrument(target = "covalence_cas", name = "cas.workspace.reopen", skip_all)]
    fn open_locked(
        &self,
        id: WorkspaceId,
        dir: PathBuf,
        lock: File,
    ) -> Result<(Workspace, Recovery), Error> {
        let mut db = journal::open(&dir.join("journal.sqlite"))?;
        if !journal::initialized(&db)? {
            // A creation that never committed: the workspace does not exist.
            return Err(Error::NotFound);
        }
        let meta = journal::read_meta(&db)?;
        if meta.id != id {
            return Err(Error::Corrupt {
                reason: "the journal belongs to another workspace".into(),
            });
        }
        let (clean, check_links) = journal::durably(&mut db, |tx| {
            if let Some(cutoff) = journal::writer_cutoff(tx, id)? {
                return Err(Error::Fenced {
                    fence: cutoff.fence,
                });
            }
            let state = journal::read_state(tx)?;
            let check_links = !journal::links_checked(tx, state.fence)?;
            tx.execute(
                "UPDATE ws_state SET fence = fence + 1, clean = 0 WHERE id = 1",
                (),
            )?;
            Ok((state.clean, check_links))
        })?;
        let workspace = Workspace::from_parts(
            meta,
            dir,
            self.inner.clone(),
            self.inner.faults.clone(),
            db,
            lock,
        )?;
        let recovery = workspace.recover_after(clean, check_links)?;
        Ok((workspace, recovery))
    }

    /// Fork the tree `origin`: create, or find, the workspace whose origin
    /// it is, with an ID derived from `request_id`, so a retry finds the
    /// same workspace. Mount it separately.
    ///
    /// Fails with [`Error::RequestMismatch`] if `request_id` forked
    /// another tree or profile.
    pub fn fork(
        &self,
        request_id: RequestId,
        origin: Cid<Bdasl>,
        profile: Profile,
        writable: bool,
    ) -> Result<WorkspaceId, Error> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"vc.cov.ws.x1.fork\0");
        hasher.update(&request_id);
        let id = WorkspaceId(
            hasher.finalize().as_bytes()[..16]
                .try_into()
                .expect("16 bytes"),
        );
        match self.create(id, profile, origin, writable) {
            Ok(_) => Ok(id),
            Err(Error::Exists) => {
                let db = journal::open(&self.workspace_dir(id).join("journal.sqlite"))?;
                let meta = journal::read_meta(&db)?;
                if meta.origin == origin && meta.profile == profile && meta.writable == writable {
                    Ok(id)
                } else {
                    Err(Error::RequestMismatch {
                        request: request_id,
                    })
                }
            }
            Err(error) => Err(error),
        }
    }

    /// The IDs of the store's workspaces.
    pub fn workspaces(&self) -> Result<Vec<WorkspaceId>, Error> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(self.inner.dir.join("workspaces"))? {
            if let Some(id) = entry?.file_name().to_str().and_then(WorkspaceId::from_hex) {
                ids.push(id);
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// Materialize a child reserved by the broker, or confirm its exact creation record.
    ///
    /// An existing ordinary workspace, including one with the same tree and ID,
    /// cannot be adopted. Confirmation does not take over the child's writer fence.
    pub fn ensure_child(
        &self,
        id: WorkspaceId,
        origin: Cid<Bdasl>,
        profile: Profile,
        creation: &[u8; 32],
    ) -> Result<(), Error> {
        let path = self.workspace_dir(id).join("journal.sqlite");
        if path.exists() {
            let db = journal::open_read(&path)?;
            let has_meta = db.query_one_with(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='ws_meta')",
                (),
                |r| r.column::<bool>(0),
            )?;
            if has_meta && journal::initialized(&db)? {
                let meta = journal::read_meta(&db)?;
                let matches = db.query_one_with(
                    "SELECT EXISTS(SELECT 1 FROM ws_meta WHERE key='fork_creation' AND value=?1)",
                    (creation.as_slice(),),
                    |r| r.column::<bool>(0),
                )?;
                if meta.id == id
                    && meta.origin == origin
                    && meta.profile == profile
                    && meta.writable
                    && matches
                {
                    // Creation may have been interrupted after the FULL metadata
                    // commit but before its directory entries were synced.
                    File::open(self.workspace_dir(id))?.sync_all()?;
                    File::open(self.inner.dir.join("workspaces"))?.sync_all()?;
                    return Ok(());
                }
                return Err(Error::Exists);
            }
        }
        self.create_inner(id, profile, origin, true, None, Some(creation), None)?
            .close_clean()
    }
}

/// Verified cursor of a hosted workspace whose old journal is unavailable.
pub struct HostedCheckpoint {
    /// Result tree of the acknowledged cut.
    pub tree: Cid<Bdasl>,
    /// Last edit sequence included in the cut.
    pub revision: u64,
    /// Committed previous-cursor version, not the writer fence.
    pub version: u64,
    /// First writable journal layer after the captured cut.
    pub successor: u64,
}
