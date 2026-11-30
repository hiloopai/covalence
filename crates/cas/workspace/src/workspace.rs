//! A writable workspace: filesystem operations, edit batches and snapshots.

#[cfg(test)]
mod fold_scale;
mod read_cache;
use read_cache::ReadCache;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use covalence_cas_vfs::{
    Content, Entry, FileLink, InodeMetadata, MAX_NAME, MAX_TARGET, Path, Profile, Timestamp, Tree,
    diff, file, is_name,
};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::{Connection, Transaction};

use crate::{
    ApplyEdit, ApplyRequest, Attr, Closure, Commit, Cut, CutState, Durability, DurabilityClass,
    Error, GENERATION, Info, Ino, Kind, LocalClosure, Op, Outcome, Overlay, ROOT, Receipt,
    RequestId, SnapshotRequest, TimeUpdate, WriterCutoff,
    build::{Builder, empty_file, file_state},
    fault::Faults,
    journal::{self, Extent, Inode, InodeKind, Meta, Node, State},
    spool::{Spool, SpoolReader},
    store::StoreInner,
    timestamps::{Times, wall_time},
};

/// The deepest a directory may be, to bound walks over a corrupt journal.
const MAX_DEPTH: usize = 1 << 16;

/// A layer above every layer, to read the newest row of an inode.
const NEWEST: u64 = i64::MAX as u64;

/// Directory entries read from a base map per page.
const PAGE: usize = 256;

/// A writable (or read-only) workspace over an immutable origin tree.
///
/// Cloning shares the workspace. The journal serializes live state access.
/// Reads of unchanged base bytes and snapshot builds can run concurrently
/// with other operations.
#[derive(Clone)]
pub struct Workspace {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    meta: Meta,
    dir: PathBuf,
    store: Arc<StoreInner>,
    /// A tree handle on the store, whose `at` reads any root with one cache.
    tree: Tree,
    empty_dir: Cid<Bdasl>,
    faults: Faults,
    live: Mutex<Live>,
    /// Serializes snapshot requests.
    snapshots: Mutex<()>,
    /// The request whose cut this process verified the closure for, and
    /// what that copied, for its receipt.
    verified: Mutex<Option<(RequestId, covalence_cas_vfs::closure::Copied)>>,
    /// Held while the workspace is open: an exclusive lock on `lock`.
    _lock: File,
}

/// The state behind the workspace lock.
struct Live {
    cache: Option<Box<ReadCache>>,
    closing: Option<RequestId>,
    db: Connection,
    spool: Spool,
    state: State,
    /// Open handles per inode.
    opens: HashMap<Ino, u64>,
    /// Kernel lookup references per inode.
    lookups: HashMap<Ino, u64>,
}

/// Fail unless `name` is a name: 1 to 255 bytes, no `/` or NUL, not `.` or
/// `..`.
fn check_name(name: &[u8]) -> Result<(), Error> {
    if name.len() > MAX_NAME {
        return Err(Error::NameTooLong);
    }
    if !is_name(name) {
        return Err(Error::Invalid {
            reason: "not a valid name",
        });
    }
    Ok(())
}

/// Fail unless `target` is a symlink target: 1 to 4095 bytes, no NUL.
fn check_target(target: &[u8]) -> Result<(), Error> {
    if target.len() > MAX_TARGET {
        return Err(Error::NameTooLong);
    }
    if target.is_empty() || target.contains(&0) {
        return Err(Error::Invalid {
            reason: "not a valid symlink target",
        });
    }
    Ok(())
}

fn check_request(request: &RequestId) -> Result<(), Error> {
    if request.iter().all(|&byte| byte == 0) {
        return Err(Error::Invalid {
            reason: "a request ID must not be all zero",
        });
    }
    Ok(())
}

fn toggle_exec(mode: u16, executable: bool) -> u16 {
    if executable {
        mode | 0o100
    } else {
        mode & !0o100
    }
}

fn corrupt(reason: impl Into<String>) -> Error {
    Error::Corrupt {
        reason: reason.into(),
    }
}

/// The local pin name of a snapshot request.
pub(crate) fn local_pin(request: &RequestId) -> String {
    format!("local/{}", crate::types::hex(request))
}

/// What a name resolves to without allocating: an inode, or an entry of a
/// base directory not yet given a number.
enum Child {
    Ino(Ino),
    Base(Entry, InodeMetadata),
}

/// Context for reads and edits of the live layer.
struct Ctx<'a> {
    db: &'a Connection,
    tree: &'a Tree,
    empty_dir: Cid<Bdasl>,
    layer: u64,
    /// One wall-clock sample per edit; unused when only reading or binding base entries.
    now: Timestamp,
}

impl Ctx<'_> {
    fn inode(&self, ino: Ino) -> Result<Inode, Error> {
        journal::inode(self.db, ino)?.ok_or(Error::Stale { ino })
    }

    fn node(&self, ino: Ino) -> Result<Node, Error> {
        journal::node_at(self.db, ino, self.layer)?
            .ok_or_else(|| corrupt(format!("inode {ino} has no row")))
    }

    fn attr(&self, ino: Ino) -> Result<Attr, Error> {
        let inode = self.inode(ino)?;
        let node = self.node(ino)?;
        let (kind, size) = match inode.kind {
            InodeKind::File => (
                Kind::File {
                    executable: node.exec,
                },
                node.size,
            ),
            InodeKind::Directory => (Kind::Directory, 0),
            InodeKind::Symlink => (Kind::Symlink, inode.base_size),
        };
        let system_time = |time: Timestamp| {
            time.to_system_time().ok_or(Error::Unsupported {
                what: "inode timestamp outside the host time range",
            })
        };
        let mtime = system_time(node.times.0.mtime)?;
        if self.tree.profile().has_modes() != node.mode.is_some()
            || node.mode.is_some_and(|m| m > 0o777)
        {
            return Err(corrupt(format!("invalid mode for inode {ino}")));
        }
        Ok(Attr {
            ino,
            generation: GENERATION,
            kind,
            mode: node.mode,
            size,
            atime: if self.tree.profile().has_timestamps() {
                system_time(node.times.0.atime)?
            } else {
                mtime
            },
            mtime,
            ctime: system_time(node.times.0.ctime)?,
        })
    }

    /// The directory `dir`, checked to be one.
    fn directory(&self, dir: Ino) -> Result<Inode, Error> {
        let inode = self.inode(dir)?;
        if inode.kind != InodeKind::Directory {
            return Err(Error::NotADirectory);
        }
        Ok(inode)
    }

    /// Whether `ino` is reachable from the root. Only unreachable inodes are
    /// dropped, so an ancestor with no inode row means no; a journal that an
    /// earlier version left with such a parent is repaired on open.
    fn reachable(&self, mut ino: Ino) -> Result<bool, Error> {
        for _ in 0..MAX_DEPTH {
            if ino == ROOT {
                return Ok(true);
            }
            let Some(node) = journal::node_at(self.db, ino, self.layer)? else {
                if journal::inode(self.db, ino)?.is_none() {
                    return Ok(false);
                }
                return Err(corrupt(format!("inode {ino} has no row")));
            };
            match node.parent {
                Some(parent) => ino = parent,
                None => return Ok(false),
            }
        }
        Err(corrupt("a directory chain does not reach the root"))
    }

    /// Whether `ancestor` is `ino` or one of its ancestors.
    fn is_under(&self, mut ino: Ino, ancestor: Ino) -> Result<bool, Error> {
        for _ in 0..MAX_DEPTH {
            if ino == ancestor {
                return Ok(true);
            }
            match self.node(ino)?.parent {
                Some(parent) => ino = parent,
                None => return Ok(false),
            }
        }
        Err(corrupt("a directory chain does not reach the root"))
    }

    /// What `name` in `dir` is, without giving a base entry a number.
    fn child(&self, dir: Ino, name: &[u8]) -> Result<Option<Child>, Error> {
        if let Some(binding) = journal::dirent_at(self.db, dir, name, self.layer)? {
            return Ok(binding.map(Child::Ino));
        }
        if let Some(ino) = journal::bound(self.db, dir, name)? {
            return Ok(Some(Child::Ino(ino)));
        }
        let inode = self.directory(dir)?;
        let root = inode.link.unwrap_or(self.empty_dir);
        let path = Path::from_names([name])?;
        Ok(self
            .tree
            .at(root)
            .lookup_with_metadata(&path)?
            .map(|(entry, times)| Child::Base(entry, times)))
    }

    /// Give the base entry `entry`, named `name` in `dir`, a number. Run in
    /// a write transaction.
    fn bind(
        &self,
        dir: Ino,
        name: &[u8],
        entry: Entry,
        mut meta: InodeMetadata,
    ) -> Result<Ino, Error> {
        let ino = self.allocate()?;
        if let Entry::Directory { root } = entry {
            meta = self.tree.at(root).directory_metadata()?;
        }
        let (kind, link, base_size, target, exec) = match entry {
            Entry::File {
                executable,
                content,
            } => (
                InodeKind::File,
                Some(content.link.cid()),
                content.size,
                None,
                executable,
            ),
            Entry::Directory { root } => (InodeKind::Directory, Some(root), 0, None, false),
            Entry::Symlink { target } => (
                InodeKind::Symlink,
                None,
                target.len() as u64,
                Some(target),
                false,
            ),
        };
        journal::insert_inode(
            self.db,
            &Inode {
                ino,
                kind,
                link,
                base_size,
                target,
            },
        )?;
        let size = if kind == InodeKind::File {
            base_size
        } else {
            0
        };
        journal::put_node(
            self.db,
            &Node {
                ino,
                layer: 0,
                parent: Some(dir),
                name: Some(Bytes::copy_from_slice(name)),
                exec,
                size,
                floor: size,
                seq: 0,
                times: Times(meta.times),
                mode: meta.mode,
                time_writes: [0; 2],
            },
        )?;
        self.db
            .prepare("INSERT INTO ws_bind (dir, name, ino) VALUES (?1, ?2, ?3)")?
            .execute((&(dir as i64), &(name), &(ino as i64)))?;
        Ok(ino)
    }

    /// The next inode number. Run in a write transaction.
    fn allocate(&self) -> Result<Ino, Error> {
        let ino: i64 = self.db.query_one_with(
            "UPDATE ws_state SET next_ino = next_ino + 1 WHERE id = 1 RETURNING next_ino - 1",
            (),
            |row| row.column(0),
        )?;
        Ok(ino as u64)
    }

    /// The inode `name` in `dir` is bound to, numbering a base entry. Run in
    /// a write transaction.
    fn child_ino(&self, dir: Ino, name: &[u8]) -> Result<Option<Ino>, Error> {
        Ok(match self.child(dir, name)? {
            None => None,
            Some(Child::Ino(ino)) => Some(ino),
            Some(Child::Base(entry, times)) => Some(self.bind(dir, name, entry, times)?),
        })
    }

    /// Up to `limit` names of `dir` after `after`, in name order, with what
    /// each is.
    fn list(
        &self,
        dir: Ino,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Child)>, Error> {
        let inode = self.directory(dir)?;
        let root = inode.link.unwrap_or(self.empty_dir);
        let base = self.tree.at(root);
        let mut overrides = Vec::new().into_iter().peekable();
        let mut overlay_cursor = after.map(Bytes::copy_from_slice);
        let mut overlay_done = false;
        let mut out = Vec::new();
        let mut cursor: Option<Bytes> = after.map(Bytes::copy_from_slice);
        let mut page = Vec::new().into_iter();
        // Whether the base has no pages left to fetch; the current page may
        // still hold entries.
        let mut base_done = false;
        let mut next_base = None;
        while out.len() < limit {
            if overrides.peek().is_none() && !overlay_done {
                let page = journal::dirents_after(
                    self.db,
                    dir,
                    overlay_cursor.as_deref(),
                    self.layer,
                    PAGE,
                )?;
                overlay_done = page.len() < PAGE;
                overlay_cursor = page.last().map(|(name, _)| name.clone());
                overrides = page.into_iter().peekable();
            }
            if next_base.is_none() {
                next_base = page.next();
                if next_base.is_none() && !base_done {
                    let fetched =
                        base.list_with_metadata(&Path::root(), cursor.as_deref(), PAGE)?;
                    base_done = fetched.len() < PAGE;
                    if let Some((last, ..)) = fetched.last() {
                        cursor = Some(last.clone());
                    }
                    page = fetched.into_iter();
                    next_base = page.next();
                }
            }
            let take_override = match (overrides.peek(), &next_base) {
                (None, None) => break,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some((name, _)), Some((base_name, ..))) => name <= base_name,
            };
            if take_override {
                let (name, ino) = overrides.next().expect("peeked");
                if next_base
                    .as_ref()
                    .is_some_and(|(base_name, ..)| *base_name == name)
                {
                    next_base = None;
                }
                if let Some(ino) = ino {
                    out.push((name, Child::Ino(ino)));
                }
            } else {
                let (name, entry, times) = next_base.take().expect("checked");
                match journal::bound(self.db, dir, &name)? {
                    Some(ino) => out.push((name, Child::Ino(ino))),
                    None => out.push((name, Child::Base(entry, times))),
                }
            }
        }
        Ok(out)
    }

    fn is_empty(&self, dir: Ino) -> Result<bool, Error> {
        Ok(self.list(dir, None, 1)?.is_empty())
    }

    /// Count the immediate directories in the merged listing without binding them.
    fn count_subdirectories(&self, dir: Ino) -> Result<i64, Error> {
        let mut count = 0;
        let mut after = None;
        loop {
            let page = self.list(dir, after.as_deref(), PAGE)?;
            for (_, child) in &page {
                let directory = match child {
                    Child::Ino(ino) => self.inode(*ino)?.kind == InodeKind::Directory,
                    Child::Base(entry, _) => matches!(entry, Entry::Directory { .. }),
                };
                count += i64::from(directory);
            }
            if page.len() < PAGE {
                return Ok(count);
            }
            after = page.into_iter().last().map(|(name, _)| name);
        }
    }

    /// The row of `ino` at the live layer, copied up from below if needed.
    fn cow(&self, ino: Ino, seq: u64) -> Result<Node, Error> {
        let node = self.node(ino)?;
        if node.layer == self.layer {
            return Ok(node);
        }
        let node = Node {
            layer: self.layer,
            floor: node.size,
            seq,
            ..node
        };
        journal::put_node(self.db, &node)?;
        Ok(node)
    }

    /// Change a directory's entry list, not the contents of its descendants.
    fn touch_dir(&self, dir: Ino, seq: u64) -> Result<(), Error> {
        let node = self.cow(dir, seq)?;
        journal::put_node(
            self.db,
            &Node {
                times: node.times.changed(self.now, true, self.tree.profile())?,
                time_writes: [0; 2],
                seq,
                ..node
            },
        )
    }

    /// Bind `ino` as `name` in `dir`.
    fn link(&self, dir: Ino, name: &[u8], ino: Ino, seq: u64) -> Result<(), Error> {
        let directory = self.inode(ino)?.kind == InodeKind::Directory;
        journal::put_dirent(
            self.db,
            dir,
            name,
            self.layer,
            Some(ino),
            seq,
            i64::from(directory),
        )?;
        let node = self.cow(ino, seq)?;
        journal::put_node(
            self.db,
            &Node {
                parent: Some(dir),
                name: Some(Bytes::copy_from_slice(name)),
                seq,
                times: node.times.changed(self.now, false, self.tree.profile())?,
                time_writes: [node.time_writes[0], 0],
                ..node
            },
        )
    }

    /// Remove `name` from `dir`, where it binds `ino`.
    fn unlink(&self, dir: Ino, name: &[u8], ino: Ino, seq: u64) -> Result<(), Error> {
        let directory = self.inode(ino)?.kind == InodeKind::Directory;
        journal::put_dirent(
            self.db,
            dir,
            name,
            self.layer,
            None,
            seq,
            -i64::from(directory),
        )?;
        let node = self.cow(ino, seq)?;
        journal::put_node(
            self.db,
            &Node {
                parent: None,
                name: None,
                seq,
                times: node.times.changed(self.now, false, self.tree.profile())?,
                time_writes: [node.time_writes[0], 0],
                ..node
            },
        )?;
        self.touch_dir(dir, seq)
    }

    /// Create a new inode bound as `name` in `dir`.
    #[allow(clippy::too_many_arguments)]
    fn create(
        &self,
        dir: Ino,
        name: &[u8],
        kind: InodeKind,
        link: Option<Cid<Bdasl>>,
        base_size: u64,
        target: Option<Bytes>,
        exec: bool,
        mode: Option<u16>,
        seq: u64,
    ) -> Result<Ino, Error> {
        let ino = self.allocate()?;
        let mode = if self.tree.profile().has_modes() {
            Some(match (mode, kind) {
                (Some(m), _) => m,
                (None, InodeKind::Directory) => self
                    .tree
                    .at(link.unwrap_or(self.empty_dir))
                    .directory_metadata()?
                    .mode
                    .ok_or_else(|| corrupt("missing worker directory mode"))?,
                (None, InodeKind::Symlink) => 0o777,
                (None, InodeKind::File) => {
                    if exec {
                        0o755
                    } else {
                        0o644
                    }
                }
            })
        } else {
            None
        };
        journal::insert_inode(
            self.db,
            &Inode {
                ino,
                kind,
                link,
                base_size,
                target,
            },
        )?;
        let size = if kind == InodeKind::File {
            base_size
        } else {
            0
        };
        journal::put_node(
            self.db,
            &Node {
                ino,
                layer: self.layer,
                parent: Some(dir),
                name: Some(Bytes::copy_from_slice(name)),
                exec: if kind == InodeKind::File {
                    mode.map_or(exec, |m| m & 0o100 != 0)
                } else {
                    false
                },
                mode,
                size,
                floor: size,
                seq,
                times: Times::created(self.now, self.tree.profile())?,
                time_writes: [0; 2],
            },
        )?;
        journal::put_dirent(
            self.db,
            dir,
            name,
            self.layer,
            Some(ino),
            seq,
            i64::from(kind == InodeKind::Directory),
        )?;
        self.touch_dir(dir, seq)?;
        Ok(ino)
    }

    /// The inode at `path`, if any, numbering base entries on the way.
    fn resolve(&self, path: &Path) -> Result<Option<Ino>, Error> {
        let mut at = ROOT;
        for name in path.names() {
            if self.inode(at)?.kind != InodeKind::Directory {
                return Ok(None);
            }
            match self.child_ino(at, name)? {
                Some(ino) => at = ino,
                None => return Ok(None),
            }
        }
        Ok(Some(at))
    }

    /// The directory that will hold `path`, created with its missing
    /// ancestors, and the last name of `path`.
    fn parent_for_set<'p>(&self, path: &'p Path, seq: u64) -> Result<(Ino, &'p [u8]), Error> {
        let name = path.name().ok_or(Error::Invalid {
            reason: "an edit names the root",
        })?;
        let mut at = ROOT;
        let names: Vec<&[u8]> = path.names().collect();
        for component in &names[..names.len() - 1] {
            at = match self.child_ino(at, component)? {
                Some(ino) => {
                    if self.inode(ino)?.kind != InodeKind::Directory {
                        return Err(Error::NotADirectory);
                    }
                    ino
                }
                None => self.create(
                    at,
                    component,
                    InodeKind::Directory,
                    Some(self.empty_dir),
                    0,
                    None,
                    false,
                    None,
                    seq,
                )?,
            };
        }
        Ok((at, name))
    }

    /// Unbind whatever `name` in `dir` holds.
    fn clear(&self, dir: Ino, name: &[u8], seq: u64) -> Result<(), Error> {
        if let Some(ino) = self.child_ino(dir, name)? {
            self.unlink(dir, name, ino, seq)?;
        }
        Ok(())
    }
}

impl Workspace {
    pub(crate) fn from_parts(
        meta: Meta,
        dir: PathBuf,
        store: Arc<StoreInner>,
        faults: Faults,
        db: Connection,
        lock: File,
    ) -> Result<Self, Error> {
        let state = journal::read_state(&db)?;
        let spool = Spool::open(&dir.join("spool"), store.spool_bytes)?;
        let tree = Tree::open(store.cas.clone(), meta.profile, meta.origin);
        let empty_dir = Tree::empty(store.cas.clone(), meta.profile)?.root();
        Ok(Workspace {
            inner: Arc::new(Inner {
                meta,
                dir,
                store,
                tree,
                empty_dir,
                faults,
                live: Mutex::new(Live {
                    cache: None,
                    closing: None,
                    db,
                    spool,
                    state,
                    opens: HashMap::new(),
                    lookups: HashMap::new(),
                }),
                snapshots: Mutex::new(()),
                verified: Mutex::new(None),
                _lock: lock,
            }),
        })
    }

    fn live(&self) -> MutexGuard<'_, Live> {
        self.inner
            .live
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Memoize mount metadata and up to `bytes` of checked basis reads on this local workspace.
    ///
    /// Ordinary edits invalidate affected observations after commit. Batch apply, capture
    /// and fold discard all observations. Passing `false, 0` disables the cache.
    /// Upstream-backed workspaces are ineligible.
    pub fn configure_local_read_cache(&self, metadata: bool, bytes: usize) -> Result<(), Error> {
        if self.inner.store.upstream && (metadata || bytes != 0) {
            return Err(Error::Invalid {
                reason: "mount read cache requires a local-only store",
            });
        }
        self.live().cache =
            (metadata || bytes != 0).then(|| Box::new(ReadCache::new(metadata, bytes)));
        Ok(())
    }

    fn ctx<'a>(&'a self, live: &'a Live) -> Ctx<'a> {
        Ctx {
            db: &live.db,
            tree: &self.inner.tree,
            empty_dir: self.inner.empty_dir,
            layer: live.state.active,
            now: Timestamp::EPOCH,
        }
    }

    fn writable(&self) -> Result<(), Error> {
        if self.inner.meta.writable {
            Ok(())
        } else {
            Err(Error::ReadOnly)
        }
    }

    fn require_open_writer(&self, live: &Live) -> Result<(), Error> {
        if live.closing.is_some() {
            return Err(Error::Fenced {
                fence: live.state.fence,
            });
        }
        Ok(())
    }

    /// Run `body` as one edit: one journal transaction taking the next
    /// revision, which is checked against the writer fence.
    fn edit<T>(
        &self,
        live: &mut Live,
        body: impl FnOnce(&Ctx<'_>, u64) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.require_open_writer(live)?;
        let fence = live.state.fence;
        let layer = live.state.active;
        let tree = &self.inner.tree;
        let empty_dir = self.inner.empty_dir;
        let faults = &self.inner.faults;
        let (seq, value) = journal::transact(&mut live.db, |tx| {
            let seq: Option<i64> = tx
                .query_one_with(
                    "UPDATE ws_state SET revision = revision + 1 WHERE id = 1 AND fence = ?1 RETURNING revision",
                    (fence as i64,),
                    |row| row.column(0),
                )
                .ok();
            let seq = seq.ok_or(Error::Fenced { fence })? as u64;
            let ctx = Ctx {
                db: tx,
                tree,
                empty_dir,
                layer,
                now: wall_time(),
            };
            let value = body(&ctx, seq)?;
            faults.check("journal.edit")?;
            Ok((seq, value))
        })?;
        live.state.revision = seq;
        Ok(value)
    }

    /// Information about the workspace.
    pub fn info(&self) -> Result<Info, Error> {
        let live = self.live();
        Ok(Info {
            id: self.inner.meta.id,
            profile: self.inner.meta.profile,
            origin: self.inner.meta.origin,
            revision: live.state.revision,
            writable: self.inner.meta.writable && live.closing.is_none(),
            previous: live.state.previous,
            version: live.state.version,
            fence: live.state.fence,
        })
    }

    /// The profile of every tree of this workspace.
    pub fn profile(&self) -> Profile {
        self.inner.meta.profile
    }

    /// The block store the workspace reads and writes.
    pub fn cas(&self) -> &Arc<dyn covalence_cas_trait::Cas> {
        &self.inner.store.cas
    }

    /// Look up `name` in the directory `parent`, taking one lookup
    /// reference on the result (see [`Workspace::forget`]).
    ///
    /// Fails with [`Error::NotFound`] only when the name is verifiably
    /// absent; a missing or corrupt block is an [`Error::Fs`].
    pub fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Attr, Error> {
        check_name(name)?;
        let mut live = self.live();
        if let Some(hit) = live.cache.as_ref().and_then(|c| c.name(parent, name)) {
            let ino = hit.ok_or(Error::NotFound)?;
            let attr = self.live_attr(&mut live, ino)?;
            *live.lookups.entry(ino).or_default() += 1;
            return Ok(attr);
        }
        let ino = {
            let ctx = self.ctx(&live);
            ctx.directory(parent)?;
            match ctx.child(parent, name)? {
                None => {
                    if let Some(c) = live.cache.as_mut().filter(|c| c.meta) {
                        c.remember_name(parent, name, None);
                    }
                    return Err(Error::NotFound);
                }
                Some(Child::Ino(ino)) => ino,
                Some(Child::Base(entry, times)) => {
                    // The live lock covers the lookup and allocation. Bind the
                    // checked entry directly instead of walking its map again.
                    let layer = live.state.active;
                    let (tree, empty_dir) = (&self.inner.tree, self.inner.empty_dir);
                    journal::transact(&mut live.db, |tx| {
                        let ctx = Ctx {
                            db: tx,
                            tree,
                            empty_dir,
                            layer,
                            now: Timestamp::EPOCH,
                        };
                        ctx.bind(parent, name, entry, times)
                    })?
                }
            }
        };
        let attr = self.ctx(&live).attr(ino)?;
        if let Some(c) = live.cache.as_mut().filter(|c| c.meta) {
            c.remember_name(parent, name, Some(ino));
            ReadCache::remember(&mut c.attrs, ino, attr);
        }
        *live.lookups.entry(ino).or_default() += 1;
        Ok(attr)
    }

    /// Drop `count` lookup references to `ino`.
    pub fn forget(&self, ino: Ino, count: u64) {
        let mut live = self.live();
        if let Some(held) = live.lookups.get_mut(&ino) {
            *held = held.saturating_sub(count);
            if *held == 0 {
                live.lookups.remove(&ino);
            }
        }
    }

    /// The attributes of `ino`, including an unlinked inode still open.
    pub fn getattr(&self, ino: Ino) -> Result<Attr, Error> {
        self.live_attr(&mut self.live(), ino)
    }

    /// Count a directory's links, including `.` and each child's `..`.
    ///
    /// Also counts the directory's own name in its parent, or the root's
    /// `..`. Returns zero for a directory no longer reachable from the root.
    ///
    /// On the first call for a directory, reads its immediate entries.
    /// Subsequent binding edits update the cached count in the edit transaction.
    /// Fails with [`Error::NotADirectory`] for other inode kinds, and
    /// [`Error::Unsupported`] if the count exceeds 32 bits.
    /// Unknown inodes and unreadable basis entries can also fail the observation.
    pub fn directory_link_count(&self, ino: Ino) -> Result<u32, Error> {
        let mut live = self.live();
        if let Some(&count) = live
            .cache
            .as_ref()
            .and_then(|c| c.directory_links.get(&ino))
        {
            return Ok(count);
        }
        let count = self.load_directory_link_count(&live, ino)?;
        if let Some(c) = live.cache.as_mut().filter(|c| c.meta) {
            ReadCache::remember(&mut c.directory_links, ino, count);
        }
        Ok(count)
    }

    fn load_directory_link_count(&self, live: &Live, ino: Ino) -> Result<u32, Error> {
        let ctx = self.ctx(live);
        ctx.directory(ino)?;
        if !ctx.reachable(ino)? {
            return Ok(0);
        }
        let cached = live
            .db
            .prepare("SELECT subdirectories FROM ws_listing WHERE dir = ?1")?
            .query_row_with((ino as i64,), |row| row.column::<Option<i64>>(0))?
            .flatten();
        let count = if let Some(count) = cached {
            count
        } else {
            let count = ctx.count_subdirectories(ino)?;
            let mut cache = live.db.prepare(
                "INSERT INTO ws_listing (dir, revision, subdirectories) VALUES (?1, 0, ?2)
                 ON CONFLICT (dir) DO UPDATE SET subdirectories = excluded.subdirectories",
            )?;
            cache.execute((&(ino as i64), &(count)))?;
            count
        };
        u32::try_from(count + 2).map_err(|_| Error::Unsupported {
            what: "directory link count exceeds 32 bits",
        })
    }

    fn live_attr(&self, live: &mut Live, ino: Ino) -> Result<Attr, Error> {
        if let Some(attr) = live.cache.as_ref().and_then(|c| c.attrs.get(&ino)) {
            return Ok(*attr);
        }
        let attr = self.ctx(live).attr(ino)?;
        if let Some(c) = live.cache.as_mut().filter(|c| c.meta) {
            ReadCache::remember(&mut c.attrs, ino, attr);
        }
        Ok(attr)
    }

    /// The directory `ino` is bound in now: `Some(ROOT)` for the root
    /// itself, `None` for an inode that is unlinked but still held, and
    /// [`Error::Stale`] for an unknown inode.
    ///
    /// Reflects every committed edit, from file operations and edit batches
    /// alike. A directory removed by an edit batch keeps the parents of the
    /// entries under it; [`Workspace::is_linked`] says whether a path from
    /// the root still reaches an inode. A held inode keeps its unlinked
    /// ancestors, so its parent stays known across snapshots.
    pub fn parent(&self, ino: Ino) -> Result<Option<Ino>, Error> {
        let live = self.live();
        let ctx = self.ctx(&live);
        ctx.inode(ino)?;
        if ino == ROOT {
            return Ok(Some(ROOT));
        }
        Ok(ctx.node(ino)?.parent)
    }

    /// Whether a path from the root reaches `ino` now. Walks up the parent
    /// chain, not the tree.
    pub fn is_linked(&self, ino: Ino) -> Result<bool, Error> {
        let mut live = self.live();
        if let Some(linked) = live.cache.as_ref().and_then(|c| c.linked.get(&ino)) {
            return Ok(*linked);
        }
        let ctx = self.ctx(&live);
        ctx.inode(ino)?;
        let linked = ctx.reachable(ino)?;
        if let Some(c) = live.cache.as_mut().filter(|c| c.meta) {
            ReadCache::remember(&mut c.linked, ino, linked);
        }
        Ok(linked)
    }

    /// The inode at `path` from the root, without taking a lookup
    /// reference.
    pub fn resolve(&self, path: &Path) -> Result<Attr, Error> {
        let mut live = self.live();
        let layer = live.state.active;
        let (tree, empty_dir) = (&self.inner.tree, self.inner.empty_dir);
        let ino = journal::transact(&mut live.db, |tx| {
            Ctx {
                db: tx,
                tree,
                empty_dir,
                layer,
                now: Timestamp::EPOCH,
            }
            .resolve(path)
        })?
        .ok_or(Error::NotFound)?;
        self.ctx(&live).attr(ino)
    }

    /// Up to `limit` entries of the directory `dir` whose names come after
    /// `after`, in bytewise name order, without `.` and `..`.
    ///
    /// Pass the last name of a page to get the next; a page shorter than
    /// `limit` is the last. A name cursor stays valid across concurrent
    /// edits.
    pub fn readdir(
        &self,
        dir: Ino,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Attr)>, Error> {
        Ok(self.readdir_versioned(dir, after, limit, None)?.1)
    }

    /// Read one raw-name page and its connection-local directory version.
    ///
    /// A mismatching expected version returns [`Error::Conflict`] before listing.
    /// Versions change on directory binding edits, not on writes to children.
    /// A snapshot keeps the version of every directory: one it folds lists
    /// the same entries afterwards, and so does a removed directory still
    /// held.
    pub fn readdir_versioned(
        &self,
        dir: Ino,
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<u64>,
    ) -> Result<(u64, Vec<(Bytes, Attr)>), Error> {
        let mut live = self.live();
        let layer = live.state.active;
        let (tree, empty_dir) = (&self.inner.tree, self.inner.empty_dir);
        journal::transact(&mut live.db, |tx| {
            let ctx = Ctx {
                db: tx,
                tree,
                empty_dir,
                layer,
                now: Timestamp::EPOCH,
            };
            tx.prepare("INSERT OR IGNORE INTO ws_listing (dir, revision) VALUES (?1, 0)")?
                .execute((dir as i64,))?;
            let version = tx
                .prepare("SELECT revision FROM ws_listing WHERE dir = ?1")?
                .query_one_with((dir as i64,), |row| row.column::<i64>(0))?
                as u64;
            if let Some(expected) = expected
                && expected != version
            {
                return Err(Error::Conflict {
                    expected,
                    actual: version,
                });
            }
            let mut out = Vec::new();
            for (name, child) in ctx.list(dir, after, limit)? {
                let ino = match child {
                    Child::Ino(ino) => ino,
                    Child::Base(entry, times) => ctx.bind(dir, &name, entry, times)?,
                };
                // Read all attributes in the page transaction; separate
                // autocommit reads would reacquire the WAL read lock per row.
                out.push((name, ctx.attr(ino)?));
            }
            Ok((version, out))
        })
    }

    /// Take an open handle on `ino`, which keeps it readable after unlink
    /// until [`Workspace::close`].
    pub fn open(&self, ino: Ino, write: bool) -> Result<(), Error> {
        let mut live = self.live();
        let attr = self.live_attr(&mut live, ino)?;
        if write {
            self.writable()?;
            self.require_open_writer(&live)?;
            if attr.kind == Kind::Directory {
                return Err(Error::IsADirectory);
            }
        }
        *live.opens.entry(ino).or_default() += 1;
        Ok(())
    }

    /// Drop one open handle on `ino`.
    pub fn close(&self, ino: Ino) {
        let mut live = self.live();
        if let Some(held) = live.opens.get_mut(&ino) {
            *held -= 1;
            if *held == 0 {
                live.opens.remove(&ino);
            }
        }
    }

    /// Up to `size` bytes of the file `ino` from `offset`: fewer at the end
    /// of the file. Base bytes are checked against their content link.
    pub fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Bytes, Error> {
        self.read_with_base(ino, offset, size, |_, _| Ok(None))
    }

    /// Read with an optional provider for unchanged bytes of the authenticated base file.
    ///
    /// The journal captures the content identity and clips the range to the file size before
    /// calling the provider without the journal lock. Concurrent edits can proceed while the
    /// provider verifies and reads those bytes. It must return exactly the requested range.
    /// Returning `None` reads blocks for the same captured identity. A provider failure ends
    /// the read.
    pub fn read_with_base(
        &self,
        ino: Ino,
        offset: u64,
        size: u32,
        read_base: impl FnOnce(Content, std::ops::Range<u64>) -> Result<Option<Bytes>, Error>,
    ) -> Result<Bytes, Error> {
        let mut live = self.live();
        if let Some(bytes) = live.cache.as_ref().and_then(|c| c.range(ino, offset, size)) {
            return Ok(bytes.clone());
        }
        let layer = live.state.active;
        let inode = self.ctx(&live).inode(ino)?;
        match inode.kind {
            InodeKind::File => {}
            InodeKind::Directory => return Err(Error::IsADirectory),
            InodeKind::Symlink => {
                return Err(Error::Invalid {
                    reason: "not a regular file",
                });
            }
        }
        let state = file_state(&live.db, &inode, layer)?;
        if let Some(content) = state.base.filter(|_| !state.changed()) {
            let end = offset.saturating_add(u64::from(size)).min(content.size);
            if offset >= end {
                return Ok(Bytes::new());
            }
            // Ordinary edits invalidate affected observations. Conservatively skip
            // publication after any edit, capture, fold or cache reconfiguration.
            let observed = live.cache.as_ref().map(|cache| {
                (
                    live.state.revision,
                    layer,
                    live.state.version,
                    cache.identity.clone(),
                )
            });
            drop(live);
            if let Some(bytes) = read_base(content, offset..end)? {
                if bytes.len() as u64 != end - offset {
                    return Err(Error::Corrupt {
                        reason: "base provider returned the wrong length".into(),
                    });
                }
                return Ok(bytes);
            }
            let bytes = file::read(
                &*self.inner.store.cas,
                self.inner.meta.profile,
                content,
                offset,
                end - offset,
            )?;
            if bytes.len() as u64 != end - offset {
                return Err(corrupt("a base file is shorter than its recorded length"));
            }
            if let Some((revision, layer, version, cache_id)) = observed {
                let mut live = self.live();
                if (live.state.revision, live.state.active, live.state.version)
                    == (revision, layer, version)
                    && let Some(cache) = &mut live.cache
                    && Arc::ptr_eq(&cache_id, &cache.identity)
                {
                    cache.remember_range(ino, offset, size, &bytes);
                }
            }
            return Ok(bytes);
        }
        let spool = &mut live.spool;
        let bytes = state.read(
            &*self.inner.store.cas,
            self.inner.meta.profile,
            offset,
            size as u64,
            &mut |layer, at, buf| spool.read(layer, at, buf),
        )?;
        Ok(bytes.into())
    }

    /// The target of the symlink `ino`.
    pub fn readlink(&self, ino: Ino) -> Result<Bytes, Error> {
        let live = self.live();
        let inode = self.ctx(&live).inode(ino)?;
        inode.target.ok_or(Error::Invalid {
            reason: "not a symlink",
        })
    }

    /// Create `name` in the directory `parent`: an empty file, an empty
    /// directory, or a symlink to `target`.
    ///
    /// Takes one lookup reference and, if `open` is `Some(write)`, one open
    /// handle, under the same lock as the journal transaction, so no other
    /// operation sees the new inode without its handle.
    ///
    /// - [`Error::Exists`] if the name is taken.
    /// - [`Error::IsADirectory`] if `open` is `Some(true)` for a directory.
    pub fn create(
        &self,
        parent: Ino,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
    ) -> Result<Attr, Error> {
        self.create_with_mode(parent, name, kind, target, open, None)
    }

    /// Create and optionally open an inode with its effective (already masked) worker mode.
    pub fn create_with_mode(
        &self,
        parent: Ino,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
        mode: Option<u16>,
    ) -> Result<Attr, Error> {
        if mode.is_some_and(|p| {
            !self.profile().has_modes() || p > 0o777 || (kind == Kind::Symlink && p != 0o777)
        }) {
            return Err(Error::Unsupported {
                what: "mode not representable by this profile",
            });
        }
        self.writable()?;
        if open == Some(true) && kind == Kind::Directory {
            return Err(Error::IsADirectory);
        }
        check_name(name)?;
        let (kind, link, base_size, target, exec) = match (kind, target) {
            (Kind::File { executable }, None) => (InodeKind::File, None, 0, None, executable),
            (Kind::Directory, None) => (
                InodeKind::Directory,
                Some(self.inner.empty_dir),
                0,
                None,
                false,
            ),
            (Kind::Symlink, Some(target)) => {
                check_target(target)?;
                (
                    InodeKind::Symlink,
                    None,
                    target.len() as u64,
                    Some(Bytes::copy_from_slice(target)),
                    false,
                )
            }
            _ => {
                return Err(Error::Invalid {
                    reason: "a target is given exactly for a symlink",
                });
            }
        };
        let mut live = self.live();
        let ino = self.edit(&mut live, |ctx, seq| {
            ctx.directory(parent)?;
            if !ctx.reachable(parent)? {
                return Err(Error::NotFound);
            }
            if ctx.child(parent, name)?.is_some() {
                return Err(Error::Exists);
            }
            let ino = ctx.create(parent, name, kind, link, base_size, target, exec, mode, seq)?;
            journal::log(
                ctx.db,
                seq,
                ctx.layer,
                "create",
                Some(ino),
                None,
                None,
                [Some((parent, name)), None],
            )?;
            Ok(ino)
        })?;
        if let Some(cache) = &mut live.cache {
            cache.binding_changed(parent, name);
        }
        let attr = self.ctx(&live).attr(ino)?;
        *live.lookups.entry(ino).or_default() += 1;
        if open.is_some() {
            *live.opens.entry(ino).or_default() += 1;
        }
        Ok(attr)
    }

    /// Hard links are not in the source profile.
    pub fn link(&self, _ino: Ino, _parent: Ino, _name: &[u8]) -> Result<Attr, Error> {
        Err(Error::Unsupported { what: "hard links" })
    }

    /// Write `data` to the file `ino` at `offset` and return the number of
    /// bytes written: all of them, or an error that records nothing.
    pub fn write(&self, ino: Ino, offset: u64, data: &[u8]) -> Result<u32, Error> {
        self.writable()?;
        let len = u32::try_from(data.len()).map_err(|_| Error::Invalid {
            reason: "a write is longer than 4 GiB",
        })?;
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| i64::try_from(end).is_ok())
            .ok_or(Error::Invalid {
                reason: "a write ends past 2^63",
            })?;
        let mut live = self.live();
        self.require_open_writer(&live)?;
        {
            let ctx = self.ctx(&live);
            match ctx.inode(ino)?.kind {
                InodeKind::File => {}
                InodeKind::Directory => return Err(Error::IsADirectory),
                InodeKind::Symlink => {
                    return Err(Error::Invalid {
                        reason: "not a regular file",
                    });
                }
            }
        }
        if data.is_empty() {
            return Ok(0);
        }
        let layer = live.state.active;
        self.inner.faults.check("spool.append")?;
        let spool = live.spool.append(layer, data)?;
        self.inner.faults.check("write.spooled")?;
        let hash = *blake3::hash(data).as_bytes();
        self.edit(&mut live, |ctx, seq| {
            let node = ctx.cow(ino, seq)?;
            let portable = ctx.tree.profile().has_timestamps();
            if portable {
                journal::put_time_undo(ctx.db, seq, &node)?;
            }
            journal::put_extent(
                ctx.db,
                &Extent {
                    ino,
                    layer,
                    seq,
                    offset,
                    len: data.len() as u64,
                    spool,
                    hash,
                },
            )?;
            journal::put_node(
                ctx.db,
                &Node {
                    size: node.size.max(end),
                    seq,
                    times: node.times.changed(ctx.now, true, ctx.tree.profile())?,
                    time_writes: if portable { [seq; 2] } else { [0; 2] },
                    ..node
                },
            )?;
            journal::log(
                ctx.db,
                seq,
                layer,
                "write",
                Some(ino),
                Some(offset),
                Some(data.len() as u64),
                [None, None],
            )
        })?;
        if let Some(cache) = &mut live.cache {
            cache.inode_changed(ino, true);
        }
        Ok(len)
    }

    /// Update inode attributes and set ctime in one revision.
    ///
    /// Setting a file's length truncates or extends it with zeros and also
    /// advances mtime, even if the length is unchanged. Only files have an
    /// executable bit. With neither value set, the edit only updates ctime.
    pub fn setattr(
        &self,
        ino: Ino,
        size: Option<u64>,
        executable: Option<bool>,
    ) -> Result<Attr, Error> {
        self.setattr_with_times(ino, size, executable, None, None)
    }

    /// Assign access and modification time under the timestamp profile.
    ///
    /// Both omitted is a read of the attributes, not an edit. Permissions
    /// are the caller's responsibility, as with other workspace mutations.
    pub fn set_times(
        &self,
        ino: Ino,
        atime: Option<TimeUpdate>,
        mtime: Option<TimeUpdate>,
    ) -> Result<Attr, Error> {
        if atime.is_none() && mtime.is_none() {
            return self.getattr(ino);
        }
        self.setattr_with_times(ino, None, None, atime, mtime)
    }

    /// Set inode attributes and optional timestamps in the same revision.
    ///
    /// Assignments to atime and mtime override the automatic times for the
    /// operation. As in [`Workspace::setattr`], a successful edit sets ctime.
    pub fn setattr_with_times(
        &self,
        ino: Ino,
        size: Option<u64>,
        executable: Option<bool>,
        atime: Option<TimeUpdate>,
        mtime: Option<TimeUpdate>,
    ) -> Result<Attr, Error> {
        self.set_attributes(ino, size, executable, None, atime, mtime)
    }

    /// Set exact worker permissions, size and times in a single journal transaction.
    pub fn setattr_with_mode(
        &self,
        ino: Ino,
        size: Option<u64>,
        mode: Option<u16>,
        atime: Option<TimeUpdate>,
        mtime: Option<TimeUpdate>,
    ) -> Result<Attr, Error> {
        if !self.profile().has_modes() || mode.is_some_and(|p| p > 0o777) {
            return Err(Error::Unsupported {
                what: "mode not representable by this profile",
            });
        }
        self.set_attributes(ino, size, None, mode, atime, mtime)
    }

    fn set_attributes(
        &self,
        ino: Ino,
        size: Option<u64>,
        executable: Option<bool>,
        mode: Option<u16>,
        atime: Option<TimeUpdate>,
        mtime: Option<TimeUpdate>,
    ) -> Result<Attr, Error> {
        if (atime.is_some() || mtime.is_some()) && !self.profile().has_timestamps() {
            return Err(Error::Unsupported {
                what: "explicit timestamps in this profile",
            });
        }
        if [atime, mtime]
            .into_iter()
            .flatten()
            .any(|update| matches!(update, TimeUpdate::Explicit(t) if t.to_system_time().is_none()))
        {
            return Err(Error::Unsupported {
                what: "timestamp outside the host time range",
            });
        }
        let mut live = self.live();
        let (attr, inode) = {
            let ctx = self.ctx(&live);
            (ctx.attr(ino)?, ctx.inode(ino)?)
        };
        let file = inode.kind == InodeKind::File;
        if inode.kind == InodeKind::Symlink && mode.is_some_and(|p| p != 0o777) {
            return Err(Error::Unsupported {
                what: "changing symlink permissions",
            });
        }
        if size.is_some() && !file {
            return Err(match inode.kind {
                InodeKind::Directory => Error::IsADirectory,
                _ => Error::Invalid {
                    reason: "not a regular file",
                },
            });
        }
        if let Some(size) = size
            && i64::try_from(size).is_err()
        {
            return Err(Error::Invalid {
                reason: "a length past 2^63",
            });
        }
        let chmod = executable.filter(|_| file);
        self.writable()?;
        let layer = live.state.active;
        let Live { db, spool, .. } = &mut *live;
        let mut clipped: Vec<(Extent, [u8; 32])> = Vec::new();
        if let Some(size) = size.filter(|&size| size < attr.size) {
            // Rehash the writes a truncate cuts short.
            for extent in journal::extents(db, ino, layer)? {
                if extent.offset < size && extent.offset + extent.len > size {
                    let mut kept = vec![0; (size - extent.offset) as usize];
                    spool.read(layer, extent.spool, &mut kept)?;
                    clipped.push((extent, *blake3::hash(&kept).as_bytes()));
                }
            }
        }
        self.edit(&mut live, |ctx, seq| {
            let mut node = ctx.cow(ino, seq)?;
            if let Some(size) = size {
                if size < node.size {
                    for extent in journal::extents(ctx.db, ino, layer)? {
                        if extent.offset >= size {
                            journal::delete_extent(ctx.db, &extent)?;
                        }
                    }
                    for (extent, hash) in &clipped {
                        journal::put_extent(
                            ctx.db,
                            &Extent {
                                len: size - extent.offset,
                                hash: *hash,
                                ..extent.clone()
                            },
                        )?;
                    }
                    node.floor = node.floor.min(size);
                }
                node.size = size;
                journal::log(
                    ctx.db,
                    seq,
                    layer,
                    "truncate",
                    Some(ino),
                    Some(size),
                    None,
                    [None, None],
                )?;
            }
            if chmod.is_some() || mode.is_some() {
                node.mode = mode.or_else(|| {
                    node.mode
                        .map(|m| toggle_exec(m, chmod.expect("executable update")))
                });
                node.exec = file
                    && node
                        .mode
                        .map_or_else(|| chmod.unwrap_or(false), |m| m & 0o100 != 0);
                journal::log(
                    ctx.db,
                    seq,
                    layer,
                    "chmod",
                    Some(ino),
                    Some(node.mode.map_or(u64::from(node.exec), u64::from)),
                    None,
                    [None, None],
                )?;
            }
            if size.is_none() && chmod.is_none() && mode.is_none() {
                journal::log(
                    ctx.db,
                    seq,
                    layer,
                    "setattr",
                    Some(ino),
                    None,
                    None,
                    [None, None],
                )?;
            }
            node.seq = seq;
            node.times = node
                .times
                .changed(ctx.now, size.is_some(), ctx.tree.profile())?;
            node.times.assign(ctx.now, atime, mtime);
            node.time_writes[1] = 0;
            if size.is_some() || mtime.is_some() {
                node.time_writes[0] = 0;
            }
            journal::put_node(ctx.db, &node)
        })?;
        if let Some(cache) = &mut live.cache {
            cache.inode_changed(ino, size.is_some());
        }
        self.ctx(&live).attr(ino)
    }

    /// Move `name` in `parent` to `new_name` in `new_parent`, replacing
    /// what is there unless `no_replace`.
    ///
    /// - [`Error::Exists`] if `no_replace` and the destination exists.
    /// - [`Error::Invalid`] if a directory would move under itself.
    /// - [`Error::NotADirectory`], [`Error::IsADirectory`] or
    ///   [`Error::NotEmpty`] if the destination cannot be replaced.
    pub fn rename(
        &self,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        no_replace: bool,
    ) -> Result<(), Error> {
        self.writable()?;
        check_name(name)?;
        check_name(new_name)?;
        let mut live = self.live();
        let changed = self.edit(&mut live, |ctx, seq| {
            ctx.directory(parent)?;
            ctx.directory(new_parent)?;
            if !ctx.reachable(parent)? || !ctx.reachable(new_parent)? {
                return Err(Error::NotFound);
            }
            let source = ctx.child_ino(parent, name)?.ok_or(Error::NotFound)?;
            if parent == new_parent && name == new_name {
                // Like renameat2: the destination exists, so RENAME_NOREPLACE
                // refuses; otherwise renaming an entry onto itself does nothing.
                return if no_replace {
                    Err(Error::Exists)
                } else {
                    Ok(None)
                };
            }
            let source_dir = ctx.inode(source)?.kind == InodeKind::Directory;
            if source_dir && ctx.is_under(new_parent, source)? {
                return Err(Error::Invalid {
                    reason: "a directory cannot move under itself",
                });
            }
            let target = ctx.child_ino(new_parent, new_name)?;
            if let Some(target) = target {
                if target == source {
                    return Ok(None);
                }
                if no_replace {
                    return Err(Error::Exists);
                }
                let target_dir = ctx.inode(target)?.kind == InodeKind::Directory;
                match (source_dir, target_dir) {
                    (true, false) => return Err(Error::NotADirectory),
                    (false, true) => return Err(Error::IsADirectory),
                    (true, true) if !ctx.is_empty(target)? => return Err(Error::NotEmpty),
                    _ => {}
                }
                ctx.unlink(new_parent, new_name, target, seq)?;
            }
            journal::put_dirent(
                ctx.db,
                parent,
                name,
                ctx.layer,
                None,
                seq,
                -i64::from(source_dir),
            )?;
            ctx.link(new_parent, new_name, source, seq)?;
            ctx.touch_dir(parent, seq)?;
            if new_parent != parent {
                ctx.touch_dir(new_parent, seq)?;
            }
            journal::log(
                ctx.db,
                seq,
                ctx.layer,
                "rename",
                Some(source),
                None,
                None,
                [Some((parent, name)), Some((new_parent, new_name))],
            )?;
            Ok(Some((source, target)))
        })?;
        if let (Some(cache), Some((source, target))) = (&mut live.cache, changed) {
            cache.binding_changed(parent, name);
            cache.binding_changed(new_parent, new_name);
            cache.bindings_moved_or_removed();
            cache.inode_changed(source, false);
            if let Some(target) = target {
                cache.inode_changed(target, false);
            }
        }
        Ok(())
    }

    /// Remove `name` from `parent`: a directory, which must be empty, if
    /// `directory`, and anything else otherwise. An open file stays
    /// readable through its handles.
    pub fn unlink(&self, parent: Ino, name: &[u8], directory: bool) -> Result<(), Error> {
        self.writable()?;
        check_name(name)?;
        let mut live = self.live();
        let ino = self.edit(&mut live, |ctx, seq| {
            ctx.directory(parent)?;
            let ino = ctx.child_ino(parent, name)?.ok_or(Error::NotFound)?;
            let is_dir = ctx.inode(ino)?.kind == InodeKind::Directory;
            match (directory, is_dir) {
                (true, false) => return Err(Error::NotADirectory),
                (false, true) => return Err(Error::IsADirectory),
                (true, true) if !ctx.is_empty(ino)? => return Err(Error::NotEmpty),
                _ => {}
            }
            ctx.unlink(parent, name, ino, seq)?;
            journal::log(
                ctx.db,
                seq,
                ctx.layer,
                "unlink",
                Some(ino),
                None,
                None,
                [Some((parent, name)), None],
            )?;
            Ok(ino)
        })?;
        if let Some(cache) = &mut live.cache {
            cache.binding_changed(parent, name);
            cache.bindings_moved_or_removed();
            cache.inode_changed(ino, false);
        }
        Ok(())
    }

    /// Make every edit so far durable on this node: sync the active spool,
    /// then commit a fully synced journal transaction. Works on a file or a
    /// directory; the journal is one ordered log, so it covers all of them.
    pub fn fsync(&self, ino: Ino) -> Result<(), Error> {
        let mut live = self.live();
        self.ctx(&live).inode(ino)?;
        let layer = live.state.active;
        let new_file = live.spool.dir_dirty();
        live.spool.sync(layer)?;
        if new_file {
            self.inner.faults.check("spool.dir")?;
        }
        journal::durably(&mut live.db, |tx| {
            tx.execute("UPDATE ws_state SET synced = revision WHERE id = 1", ())?;
            self.clear_time_undo(tx)?;
            Ok(())
        })?;
        live.state.synced = live.state.revision;
        Ok(())
    }

    /// Sync and permanently retire this journal's writer for a close request.
    ///
    /// The caller must stop external admission and drain the mount, including
    /// kernel replies and mappings, before treating this as a hosted cutoff.
    /// The returned record attests only to the local journal.
    ///
    /// A pending snapshot must be reconciled first. A failed sync closes
    /// edits in this process and the same close request can be retried. Once
    /// retirement commits, reopening for edits fails, including after a crash.
    #[tracing::instrument(
        target = "covalence_cas",
        name = "cas.workspace.writer_cutoff",
        skip_all
    )]
    pub fn retire_writer(&self, request: RequestId) -> Result<WriterCutoff, Error> {
        check_request(&request)?;
        self.writable()?;
        let _serial = self
            .inner
            .snapshots
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut live = self.live();
        if live.closing.is_some_and(|closing| closing != request) {
            return Err(Error::RequestMismatch { request });
        }
        if let Some(cutoff) = journal::writer_cutoff(&live.db, self.inner.meta.id)? {
            return journal::durably(&mut live.db, |tx| {
                journal::replay_writer_cutoff(tx, cutoff, request)
            });
        }
        if let Some(pending) = journal::unfinished(&live.db)? {
            return Err(Error::Busy { pending });
        }
        live.closing = Some(request);
        let cutoff = WriterCutoff {
            workspace: self.inner.meta.id,
            request,
            fence: live.state.fence,
            revision: live.state.revision,
        };
        let layer = live.state.active;
        live.spool.sync(layer)?;
        self.inner.store.sync()?;
        self.inner.faults.check("writer_cutoff.synced")?;
        journal::durably(&mut live.db, |tx| {
            self.clear_time_undo(tx)?;
            journal::record_writer_cutoff(tx, cutoff)
        })?;
        live.state.synced = cutoff.revision;
        self.inner.faults.check("writer_cutoff.recorded")?;
        Ok(cutoff)
    }

    /// Apply an edit batch: all edits as one revision, or none.
    ///
    /// - The same request ID with the same batch returns the revision it
    ///   produced, even after later edits.
    /// - The same ID with another batch fails with
    ///   [`Error::RequestMismatch`].
    /// - [`Error::Conflict`] if the workspace is not at
    ///   `expected_revision`.
    /// - [`Error::InvalidLink`] if an attached link is missing or is not a
    ///   file or directory of the profile.
    /// - [`Error::Incomplete`] if a block under an attached object is missing
    ///   from the local store and from the upstream store. An attached
    ///   object's whole closure is checked and copied into the local store
    ///   before the batch is recorded.
    pub fn apply(&self, request: ApplyRequest) -> Result<u64, Error> {
        check_request(&request.request_id)?;
        let body = apply_hash(&request);
        let mut live = self.live();
        self.require_open_writer(&live)?;
        if let Some((kind, recorded, revision)) = journal::request(&live.db, &request.request_id)? {
            if kind == "apply" && recorded == body {
                journal::check_fence(&live.db, live.state.fence)?;
                return Ok(revision);
            }
            return Err(Error::RequestMismatch {
                request: request.request_id,
            });
        }
        self.writable()?;
        if live.state.revision != request.expected_revision {
            return Err(Error::Conflict {
                expected: request.expected_revision,
                actual: live.state.revision,
            });
        }
        // Check every linked object before taking the revision.
        let cas = self.inner.store.cas.clone();
        let profile = self.inner.meta.profile;
        let mut contents = Vec::new();
        for edit in &request.edits {
            match edit {
                ApplyEdit::Attach { link, .. } => {
                    let invalid = |source| Error::InvalidLink {
                        link: *link,
                        source: Box::new(source),
                    };
                    let typed = FileLink::try_from(*link).map_err(invalid)?;
                    let content = file::resolve(&*cas, profile, typed).map_err(invalid)?;
                    // The attached object's whole closure must be local and
                    // checked before a local receipt can name it.
                    self.inner.store.localize([*link])?;
                    self.inner.store.verify_file(profile, content)?;
                    contents.push(Some(content));
                }
                ApplyEdit::AttachDirectory { root, .. } => {
                    self.inner
                        .tree
                        .at(*root)
                        .list(&Path::root(), None, 1)
                        .map_err(|source| Error::InvalidLink {
                            link: *root,
                            source: Box::new(source),
                        })?;
                    self.inner.store.localize([*root])?;
                    self.inner.store.verify_tree(profile, *root)?;
                    contents.push(None);
                }
                ApplyEdit::Symlink { target, .. } => {
                    check_target(target)?;
                    contents.push(None);
                }
                _ => contents.push(None),
            }
        }
        let faults = self.inner.faults.clone();
        let empty_dir = self.inner.empty_dir;
        let seq = self.edit(&mut live, |ctx, seq| {
            for (edit, content) in request.edits.iter().zip(contents) {
                let (op, path) = match edit {
                    ApplyEdit::Attach {
                        path, executable, ..
                    } => {
                        let content = content.expect("resolved");
                        let (dir, name) = ctx.parent_for_set(path, seq)?;
                        ctx.clear(dir, name, seq)?;
                        ctx.create(
                            dir,
                            name,
                            InodeKind::File,
                            Some(content.link.cid()),
                            content.size,
                            None,
                            *executable,
                            None,
                            seq,
                        )?;
                        ("apply.attach", path)
                    }
                    ApplyEdit::AttachDirectory { path, root } => {
                        let (dir, name) = ctx.parent_for_set(path, seq)?;
                        ctx.clear(dir, name, seq)?;
                        ctx.create(
                            dir,
                            name,
                            InodeKind::Directory,
                            Some(*root),
                            0,
                            None,
                            false,
                            None,
                            seq,
                        )?;
                        ("apply.attach-directory", path)
                    }
                    ApplyEdit::Mkdir { path } => {
                        let (dir, name) = ctx.parent_for_set(path, seq)?;
                        ctx.clear(dir, name, seq)?;
                        ctx.create(
                            dir,
                            name,
                            InodeKind::Directory,
                            Some(empty_dir),
                            0,
                            None,
                            false,
                            None,
                            seq,
                        )?;
                        ("apply.mkdir", path)
                    }
                    ApplyEdit::Symlink { path, target } => {
                        let (dir, name) = ctx.parent_for_set(path, seq)?;
                        ctx.clear(dir, name, seq)?;
                        ctx.create(
                            dir,
                            name,
                            InodeKind::Symlink,
                            None,
                            target.len() as u64,
                            Some(target.clone()),
                            false,
                            None,
                            seq,
                        )?;
                        ("apply.symlink", path)
                    }
                    ApplyEdit::SetExecutable { path, executable } => {
                        let ino = ctx.resolve(path)?.ok_or(Error::NotFound)?;
                        if ctx.inode(ino)?.kind != InodeKind::File {
                            return Err(Error::Invalid {
                                reason: "only a file has an executable bit",
                            });
                        }
                        let node = ctx.cow(ino, seq)?;
                        journal::put_node(
                            ctx.db,
                            &Node {
                                exec: *executable,
                                mode: node.mode.map(|m| toggle_exec(m, *executable)),
                                seq,
                                times: node.times.changed(ctx.now, false, ctx.tree.profile())?,
                                time_writes: [node.time_writes[0], 0],
                                ..node
                            },
                        )?;
                        ("apply.chmod", path)
                    }
                    ApplyEdit::Rename { from, to } => {
                        if from.is_root() || to.is_root() {
                            return Err(Error::Invalid {
                                reason: "an edit names the root",
                            });
                        }
                        // The source must exist, even for a rename onto itself.
                        ctx.resolve(from)?.ok_or(Error::NotFound)?;
                        if from != to {
                            if to.is_under(from) || from.is_under(to) {
                                return Err(Error::Invalid {
                                    reason: "one rename path is under the other",
                                });
                            }
                            let ino = ctx.resolve(from)?.ok_or(Error::NotFound)?;
                            let from_dir = ctx
                                .resolve(&from.parent().expect("not the root"))?
                                .ok_or(Error::NotFound)?;
                            let from_name = from.name().expect("not the root");
                            ctx.unlink(from_dir, from_name, ino, seq)?;
                            let (dir, name) = ctx.parent_for_set(to, seq)?;
                            ctx.clear(dir, name, seq)?;
                            ctx.link(dir, name, ino, seq)?;
                            if dir != from_dir {
                                ctx.touch_dir(dir, seq)?;
                            }
                        }
                        ("apply.rename", from)
                    }
                    ApplyEdit::Remove { path } => {
                        if path.is_root() {
                            return Err(Error::Invalid {
                                reason: "an edit names the root",
                            });
                        }
                        let ino = ctx.resolve(path)?.ok_or(Error::NotFound)?;
                        let dir = ctx
                            .resolve(&path.parent().expect("not the root"))?
                            .ok_or(Error::NotFound)?;
                        ctx.unlink(dir, path.name().expect("not the root"), ino, seq)?;
                        ("apply.remove", path)
                    }
                };
                journal::log(
                    ctx.db,
                    seq,
                    ctx.layer,
                    op,
                    None,
                    None,
                    None,
                    [Some((0, path.key())), None],
                )?;
            }
            faults.check("apply.validated")?;
            journal::insert_request(ctx.db, &request.request_id, "apply", &body, seq)?;
            Ok(seq)
        })?;
        if let Some(cache) = &mut live.cache {
            cache.reset();
        }
        Ok(seq)
    }

    /// The operation log from revision `after` on, as far back as the
    /// oldest layer not yet folded into a snapshot.
    pub fn ops(&self, after: u64) -> Result<Vec<Op>, Error> {
        let live = self.live();
        journal::ops_after(&live.db, after)
    }

    /// The record of snapshot request `request_id`, if any.
    pub fn cut(&self, request_id: &RequestId) -> Result<Option<Cut>, Error> {
        let live = self.live();
        journal::cut(&live.db, request_id)
    }

    /// The receipts of committed snapshots with a cursor version above
    /// `version`, oldest first: what a promoter replays in sequence.
    pub fn committed_since(&self, version: u64) -> Result<Vec<Receipt>, Error> {
        let live = self.live();
        let mut statement = live.db.prepare(
            "SELECT receipt FROM ws_cut WHERE state = 2 AND previous_version >= ?1 ORDER BY previous_version",
        )?;
        let rows = statement
            .rows((version as i64,))?
            .map(|row| row.column::<Vec<u8>>(0));
        let mut receipts = Vec::new();
        for row in rows {
            receipts.push(crate::receipt::decode(&row?)?);
        }
        Ok(receipts)
    }

    /// The snapshot request that is not committed yet, if any.
    pub fn pending(&self) -> Result<Option<Cut>, Error> {
        let live = self.live();
        match journal::unfinished(&live.db)? {
            Some(request) => journal::cut(&live.db, &request),
            None => Ok(None),
        }
    }

    /// Take a snapshot, or replay the recorded result of `request`.
    ///
    /// With [`Durability::Local`] this captures the cut, builds the tree
    /// and the requested overlays, and commits, returning
    /// [`Outcome::Committed`]. With [`Durability::Hosted`] it stops after
    /// the build with [`Outcome::Pending`]; see [`Workspace::commit`].
    ///
    /// - [`Error::Busy`] if another snapshot is not finished.
    /// - [`Error::RequestMismatch`] if the ID was used with other options.
    #[tracing::instrument(target = "covalence_cas", name = "cas.workspace.snapshot", skip_all)]
    pub fn snapshot(&self, request: SnapshotRequest) -> Result<Outcome, Error> {
        check_request(&request.request_id)?;
        let _serial = self
            .inner
            .snapshots
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.prepare(request)?;
        let cut = self.capture_locked(request)?;
        let cut = match cut.state {
            CutState::Committed => {
                return Ok(Outcome::Committed(
                    cut.receipt
                        .ok_or_else(|| corrupt("a committed cut has no receipt"))?,
                ));
            }
            CutState::Captured => self.build_locked(&cut)?,
            CutState::Built => cut,
        };
        match request.durability {
            Durability::Local | Durability::LocalDeltaOnRetainedBasis => Ok(Outcome::Committed(
                self.commit_locked(&cut, &Commit::Local)?,
            )),
            Durability::Hosted => Ok(Outcome::Pending(cut)),
        }
    }

    /// Before a new cut: a [`Durability::Local`] request needs a verified
    /// local closure, made now if missing, and a
    /// [`Durability::LocalDeltaOnRetainedBasis`] one a retention claim. A
    /// request already recorded replays as it is. Failing here takes no
    /// cut.
    fn prepare(&self, request: SnapshotRequest) -> Result<(), Error> {
        if self.cut(&request.request_id)?.is_some() {
            return Ok(());
        }
        match request.durability {
            Durability::Local => {
                if !journal::closure_verified(&self.live().db)? {
                    let copied = self.verify_closure(self.inner.store.upstream)?;
                    *self
                        .inner
                        .verified
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner()) =
                        Some((request.request_id, copied));
                }
            }
            Durability::LocalDeltaOnRetainedBasis => {
                if self.inner.meta.origin_retention.is_none() {
                    return Err(Error::Invalid {
                        reason: "a retained-basis snapshot needs a retention claim on the origin",
                    });
                }
            }
            Durability::Hosted => {}
        }
        Ok(())
    }

    /// Capture a cut for `request`, or return its existing record. The
    /// first step of [`Workspace::snapshot`].
    #[tracing::instrument(target = "covalence_cas", name = "cas.cut.capture", skip_all)]
    pub fn capture(&self, request: SnapshotRequest) -> Result<Cut, Error> {
        check_request(&request.request_id)?;
        let _serial = self
            .inner
            .snapshots
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.prepare(request)?;
        self.capture_locked(request)
    }

    fn capture_locked(&self, request: SnapshotRequest) -> Result<Cut, Error> {
        let mut live = self.live();
        self.require_open_writer(&live)?;
        if let Some(cut) = journal::cut(&live.db, &request.request_id)? {
            if cut.request != request {
                return Err(Error::RequestMismatch {
                    request: request.request_id,
                });
            }
            journal::check_fence(&live.db, live.state.fence)?;
            return Ok(cut);
        }
        if let Some(pending) = journal::unfinished(&live.db)? {
            return Err(Error::Busy { pending });
        }
        self.writable()?;
        let state = live.state.clone();
        let frozen = state.active;
        let new_file = live.spool.dir_dirty();
        live.spool.sync(frozen)?;
        if new_file {
            self.inner.faults.check("spool.dir")?;
        }
        self.inner.faults.check("cut.synced")?;
        let cut = Cut {
            request,
            revision: state.revision,
            frozen_layer: frozen,
            next_layer: frozen + 1,
            origin: self.inner.meta.origin,
            previous: state.previous,
            previous_version: state.version,
            state: CutState::Captured,
            tree: None,
            origin_overlay: None,
            previous_overlay: None,
            closure: None,
            receipt: None,
        };
        let fence = state.fence;
        journal::durably(&mut live.db, |tx| {
            let updated = tx.execute_changed(
                "UPDATE ws_state SET active = ?1, synced = revision WHERE id = 1 AND fence = ?2 AND active = ?3",
                (&((frozen + 1) as i64), &(fence as i64), &(frozen as i64)),
            )?;
            if updated != 1 {
                return Err(Error::Fenced { fence });
            }
            self.clear_time_undo(tx)?;
            journal::insert_cut(tx, &cut)
        })?;
        live.state.active = frozen + 1;
        if let Some(cache) = &mut live.cache {
            cache.reset();
        }
        live.state.synced = live.state.revision;
        drop(live);
        self.inner.faults.check("cut.recorded")?;
        Ok(cut)
    }

    /// Build the tree and overlays of captured request `request_id`, or
    /// return its record if already built. The second step of
    /// [`Workspace::snapshot`].
    pub fn build(&self, request_id: &RequestId) -> Result<Cut, Error> {
        let _serial = self
            .inner
            .snapshots
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let cut = self.cut(request_id)?.ok_or(Error::UnknownRequest {
            request: *request_id,
        })?;
        match cut.state {
            CutState::Captured => self.build_locked(&cut),
            CutState::Built | CutState::Committed => {
                self.check_fence()?;
                Ok(cut)
            }
        }
    }

    #[tracing::instrument(target = "covalence_cas", name = "cas.cut.build", skip_all)]
    fn build_locked(&self, cut: &Cut) -> Result<Cut, Error> {
        let cas = self.inner.store.cas.clone();
        let profile = self.inner.meta.profile;
        let path = self.inner.dir.join("journal.sqlite");
        let db = journal::open_read(&path)?;
        let tx = Transaction::deferred(&db)?;
        let mut spool = SpoolReader::new(&self.inner.dir.join("spool"));
        let built = Builder {
            db: &tx,
            spool: &mut spool,
            cas: &*cas,
            tree: &self.inner.tree,
            profile,
            layer: cut.frozen_layer,
            empty_dir: self.inner.empty_dir,
        }
        .build()?;
        drop(tx);
        // A file created empty and never written still needs its content
        // stored, to fold it.
        let empty = empty_file(&*cas, profile)?;
        let folds: Vec<(Ino, Cid<Bdasl>, u64)> = built
            .folds
            .iter()
            .map(|&(ino, link, size)| (ino, link.unwrap_or(empty.link.cid()), size))
            .collect();
        let result = self.inner.tree.at(built.tree);
        let origin_overlay = if cut.request.basis.origin() {
            let (delta, _) = diff(&self.inner.tree.at(cut.origin), &result)?;
            Some(Overlay {
                basis: cut.origin,
                delta,
            })
        } else {
            None
        };
        let previous_overlay = if cut.request.basis.previous() {
            match origin_overlay {
                Some(overlay) if cut.previous == cut.origin => Some(overlay),
                _ => {
                    let (delta, _) = diff(&self.inner.tree.at(cut.previous), &result)?;
                    Some(Overlay {
                        basis: cut.previous,
                        delta,
                    })
                }
            }
        } else {
            None
        };
        // A local receipt states where its closure can be read; hosted ones
        // rest on the hosted seal.
        let closure = self.closure_for(cut)?;
        self.inner.store.sync()?;
        self.inner.faults.check("build.stored")?;
        let symlinks: HashSet<Ino> = built
            .folds
            .iter()
            .filter(|(_, link, _)| link.is_none())
            .map(|(ino, ..)| *ino)
            .collect();
        let mut live = self.live();
        let fence = live.state.fence;
        journal::transact(&mut live.db, |tx| {
            journal::check_fence(tx, fence)?;
            journal::record_build(
                tx,
                &cut.request.request_id,
                built.tree,
                origin_overlay,
                previous_overlay,
                closure.as_ref(),
                &folds,
            )?;
            // A symlink keeps no link: mark it with the empty file, and
            // let the fold skip it.
            for ino in &symlinks {
                tx.execute(
                    "UPDATE ws_fold SET size = -1 WHERE ino = ?1",
                    (*ino as i64,),
                )?;
            }
            Ok(())
        })?;
        drop(live);
        self.inner.faults.check("build.recorded")?;
        Ok(Cut {
            state: CutState::Built,
            tree: Some(built.tree),
            origin_overlay,
            previous_overlay,
            closure,
            ..cut.clone()
        })
    }

    /// What the receipt of `cut` will claim for its closure, by the class
    /// its request asked for. A [`Durability::Local`] request was verified
    /// before its cut was taken ([`Workspace::verify_closure`]); blocks the
    /// workspace wrote are local by construction, and attached objects were
    /// made local and checked when attached.
    fn closure_for(&self, cut: &Cut) -> Result<Option<Closure>, Error> {
        Ok(match cut.request.durability {
            Durability::Local => {
                if !journal::closure_verified(&self.live().db)? {
                    return Err(corrupt(
                        "a local cut was taken before its closure was verified",
                    ));
                }
                let copied = self
                    .inner
                    .verified
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .filter(|(request, _)| *request == cut.request.request_id)
                    .map(|(_, copied)| copied)
                    .unwrap_or_default();
                Some(Closure::Local {
                    copied_blocks: copied.blocks,
                    copied_bytes: copied.bytes,
                })
            }
            Durability::LocalDeltaOnRetainedBasis => Some(Closure::RetainedBasis {
                claim: self
                    .inner
                    .meta
                    .origin_retention
                    .clone()
                    .ok_or_else(|| corrupt("a retained-basis cut without a claim"))?,
            }),
            Durability::Hosted => None,
        })
    }

    /// The state of this workspace's local closure, without reading or
    /// copying any block: a preflight for a client that must know which
    /// durability classes it can ask for.
    pub fn local_closure(&self) -> Result<LocalClosure, Error> {
        let live = self.live();
        Ok(LocalClosure {
            verified: journal::closure_verified(&live.db)?,
            upstream: self.inner.store.upstream,
            retention: self.inner.meta.origin_retention.clone(),
        })
    }

    /// Make the closure of the origin and of the previous snapshot local,
    /// checked block by block and structurally (every directory a canonical
    /// map, every file complete with its recorded length), so
    /// [`Durability::Local`] requests need nothing more. Returns what was
    /// copied. A [`Durability::Local`] snapshot calls it before its cut when
    /// the closure is not verified yet.
    ///
    /// With `copy`, blocks the local store lacks are read through the
    /// upstream store, checked and stored. Without it, nothing is copied.
    /// A missing block fails with [`Error::Incomplete`], and a malformed
    /// tree or file with [`Error::Fs`], changing nothing. Reads every
    /// block of both closures.
    pub fn verify_closure(&self, copy: bool) -> Result<covalence_cas_vfs::closure::Copied, Error> {
        let (origin, previous) = {
            let live = self.live();
            (self.inner.meta.origin, live.state.previous)
        };
        let store = &self.inner.store;
        let copied = if copy {
            store.localize([origin, previous])?
        } else {
            store.check_local([origin, previous])?;
            covalence_cas_vfs::closure::Copied::default()
        };
        for root in [origin, previous] {
            store.verify_tree(self.inner.meta.profile, root)?;
        }
        store.sync()?;
        let mut live = self.live();
        let fence = live.state.fence;
        journal::durably(&mut live.db, |tx| {
            journal::check_fence(tx, fence)?;
            journal::set_closure_verified(tx)
        })?;
        Ok(copied)
    }

    /// The writer fence this process holds, checked against the journal:
    /// [`Error::Fenced`] if another writer advanced it. Changes nothing.
    /// Every edit checks it in its own transaction, and every replay of a
    /// recorded snapshot, edit batch or commit checks it before answering.
    pub fn check_fence(&self) -> Result<u64, Error> {
        let live = self.live();
        journal::check_fence(&live.db, live.state.fence)?;
        Ok(live.state.fence)
    }

    /// Check this incarnation from an independent read-only journal connection.
    ///
    /// The probe does not wait for the workspace mutex or retry a busy database.
    pub fn fence_probe(&self) -> Result<impl FnMut() -> Result<(), Error> + Send + 'static, Error> {
        let fence = self.check_fence()?;
        let db = Connection::open_read_only(self.inner.dir.join("journal.sqlite"))?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        Ok(move || journal::check_fence(&db, fence))
    }

    /// Finalize built request `request_id`: record the receipt, its pin and
    /// the advanced previous cursor in one transaction, and fold the frozen
    /// layer into the base. Replays the receipt of a committed request.
    ///
    /// [`Commit::Local`] finalizes a [`Durability::Local`] request;
    /// [`Commit::Hosted`] a [`Durability::Hosted`] one, after the hosted
    /// authority committed it. A captured request is built first.
    ///
    /// On a committed request, only the identical commit replays the
    /// receipt. A hosted commit of a request committed locally fails with
    /// [`Error::Invalid`]; one naming another pin or cursor version than
    /// the recorded hosted receipt fails with [`Error::RequestMismatch`].
    pub fn commit(&self, request_id: &RequestId, commit: Commit) -> Result<Receipt, Error> {
        let _serial = self
            .inner
            .snapshots
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let cut = self.cut(request_id)?.ok_or(Error::UnknownRequest {
            request: *request_id,
        })?;
        let cut = match cut.state {
            CutState::Committed => {
                self.check_fence()?;
                let receipt = cut
                    .receipt
                    .ok_or_else(|| corrupt("a committed cut has no receipt"))?;
                // Replay only the identical commit: a hosted commit never
                // stands in for a local receipt, nor for another hosted one.
                return match (&commit, receipt.durability) {
                    (
                        Commit::Local,
                        DurabilityClass::LocalJournal | DurabilityClass::LocalDeltaOnRetainedBasis,
                    ) => Ok(receipt),
                    (Commit::Hosted { pin, version }, DurabilityClass::Hosted)
                        if *pin == receipt.pin && *version == receipt.version =>
                    {
                        Ok(receipt)
                    }
                    (Commit::Hosted { .. }, DurabilityClass::Hosted) => {
                        Err(Error::RequestMismatch {
                            request: *request_id,
                        })
                    }
                    _ => Err(Error::Invalid {
                        reason: "the commit does not match the request's durability",
                    }),
                };
            }
            CutState::Captured => self.build_locked(&cut)?,
            CutState::Built => cut,
        };
        self.commit_locked(&cut, &commit)
    }

    #[tracing::instrument(target = "covalence_cas", name = "cas.journal.commit", skip_all)]
    fn commit_locked(&self, cut: &Cut, commit: &Commit) -> Result<Receipt, Error> {
        let (durability, pin) = match (cut.request.durability, commit) {
            (Durability::Local, Commit::Local) => (
                DurabilityClass::LocalJournal,
                local_pin(&cut.request.request_id),
            ),
            (Durability::LocalDeltaOnRetainedBasis, Commit::Local) => (
                DurabilityClass::LocalDeltaOnRetainedBasis,
                local_pin(&cut.request.request_id),
            ),
            (Durability::Hosted, Commit::Hosted { pin, version }) => {
                if *version != cut.previous_version + 1 {
                    return Err(Error::Conflict {
                        expected: cut.previous_version + 1,
                        actual: *version,
                    });
                }
                (DurabilityClass::Hosted, pin.clone())
            }
            _ => {
                return Err(Error::Invalid {
                    reason: "the commit does not match the request's durability",
                });
            }
        };
        let closure = match (commit, &cut.closure) {
            (Commit::Hosted { .. }, _) => Closure::Hosted,
            (Commit::Local, Some(closure)) => closure.clone(),
            (Commit::Local, None) => self
                .closure_for(cut)?
                .ok_or_else(|| corrupt("a local cut without a closure"))?,
        };
        let receipt = Receipt {
            workspace: self.inner.meta.id,
            request_id: cut.request.request_id,
            profile: self.inner.meta.profile,
            tree: cut.tree.ok_or_else(|| corrupt("a built cut has no tree"))?,
            origin: cut.origin_overlay,
            previous: cut.previous_overlay,
            cut: cut.revision,
            previous_version: cut.previous_version,
            version: cut.previous_version + 1,
            durability,
            pin,
            closure,
        };
        let mut live = self.live();
        let fence = live.state.fence;
        let held: HashSet<Ino> = live
            .opens
            .keys()
            .chain(live.lookups.keys())
            .copied()
            .collect();
        let layer = cut.frozen_layer;
        let kept = journal::durably(&mut live.db, |tx| {
            journal::check_fence(tx, fence)?;
            journal::record_commit(tx, &receipt)?;
            fold(tx, layer, &held)
        })?;
        live.state.previous = receipt.tree;
        live.state.version = receipt.version;
        if let Some(cache) = &mut live.cache {
            cache.reset();
        }
        if !kept {
            live.spool.remove(layer)?;
        }
        drop(live);
        self.inner.faults.check("commit.recorded")?;
        self.inner.faults.check("commit.released")?;
        Ok(receipt)
    }

    /// Mark a clean shutdown and release the workspace.
    pub fn close_clean(self) -> Result<(), Error> {
        let mut live = self.live();
        let layer = live.state.active;
        live.spool.sync(layer)?;
        journal::durably(&mut live.db, |tx| {
            tx.execute(
                "UPDATE ws_state SET clean = 1, synced = revision WHERE id = 1",
                (),
            )?;
            self.clear_time_undo(tx)?;
            Ok(())
        })?;
        Ok(())
    }

    fn clear_time_undo(&self, tx: &Connection) -> Result<(), Error> {
        if self.profile().has_timestamps() {
            tx.execute("DELETE FROM ws_time_undo", ())?;
        }
        Ok(())
    }

    /// The directory holding this workspace's journal and spool.
    pub fn dir(&self) -> &std::path::Path {
        &self.inner.dir
    }

    /// Recover after open: check unsynced writes after an unclean shutdown,
    /// repair entries left by dropped directories, finish any unfinished
    /// local snapshot, then drop unreachable inodes and delete spool files no
    /// write refers to.
    ///
    /// The repair scans the journal, so it runs only when `check_links`: the
    /// journal was never opened by this version, or another writer, perhaps
    /// an earlier version, opened it since (see [`journal::links_checked`]).
    pub(crate) fn recover_after(&self, clean: bool, check_links: bool) -> Result<Recovery, Error> {
        let mut report = Recovery::default();
        {
            let mut live = self.live();
            let Live {
                db, spool, state, ..
            } = &mut *live;
            state.clean = false;
            if !clean {
                let portable = self.profile().has_timestamps();
                report.dropped_writes = journal::transact(db, |tx| {
                    let mut dropped = 0;
                    let mut torn: HashSet<(Ino, u64)> = HashSet::new();
                    for extent in journal::extents_after(tx, state.synced)? {
                        let mut bytes = vec![0; extent.len as usize];
                        let intact = spool.read(extent.layer, extent.spool, &mut bytes).is_ok()
                            && *blake3::hash(&bytes).as_bytes() == extent.hash;
                        if !intact {
                            if portable {
                                journal::mark_lost_times(tx, &extent)?;
                            }
                            journal::delete_extent(tx, &extent)?;
                            torn.insert((extent.ino, extent.layer));
                            dropped += 1;
                        }
                    }
                    // A dropped write takes its extension of the file with it.
                    for (ino, layer) in torn {
                        resize_after_drop(tx, ino, layer, portable)?;
                    }
                    Ok(dropped)
                })?;
            }
            if check_links {
                report.repaired = repair(db)?;
            }
        }
        // Finish the unfinished local snapshot first: its frozen layer may
        // need inodes that later edits unlinked.
        if let Some(cut) = self.pending()?
            && cut.request.durability.is_local()
        {
            let outcome = self.snapshot(cut.request)?;
            if let Outcome::Committed(receipt) = outcome {
                report.resumed = Some(receipt);
            }
        }
        let mut live = self.live();
        let Live {
            db, spool, state, ..
        } = &mut *live;
        if journal::unfinished(db)?.is_none() {
            report.dropped_inodes = sweep(db, state.active)?;
        }
        let used: HashSet<u64> = {
            let mut statement = db.prepare("SELECT DISTINCT layer FROM ws_extent")?;
            statement
                .rows(())?
                .map(|row| row.column::<i64>(0))
                .map(|layer| layer.map(|layer| layer as u64))
                .collect::<Result<_, _>>()?
        };
        for layer in spool.layers()? {
            if layer < state.active && !used.contains(&layer) {
                spool.remove(layer)?;
                report.removed_spools += 1;
            }
        }
        spool.sync_dir()?;
        // Recovery is done: until another writer opens the journal, the next
        // open has nothing to repair.
        journal::set_links_checked(db, state.fence)?;
        Ok(report)
    }
}

/// What recovery did when a workspace was opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Writes newer than the last sync whose spool bytes were lost, dropped.
    pub dropped_writes: u64,
    /// Unreachable inodes dropped.
    pub dropped_inodes: u64,
    /// Spool files no write referred to, deleted.
    pub removed_spools: u64,
    /// Journal rows repaired that named a directory already dropped: entries
    /// recorded in it, its numbered base entries, and rows naming it as a
    /// parent. Earlier versions left them when they dropped an unreachable
    /// directory, and a later snapshot then failed with [`Error::Corrupt`].
    /// No path from the root reaches them, so the repair changes no tree.
    /// Opening checks for them only if the journal was not checked at its
    /// last open, or another writer opened it since.
    pub repaired: u64,
    /// The receipt of an unfinished local snapshot that recovery finished.
    pub resumed: Option<Receipt>,
}

/// Fold `layer` into the base after its cut committed. Returns whether
/// writes of `layer` remain, held by unreachable inodes still in use.
///
/// Unreachable inodes the layer changed are dropped or kept by whole
/// detached tree (see [`garbage`]). A kept one keeps its rows, writes and
/// entries of this layer, and with them its parent and what it lists.
fn fold(tx: &Connection, layer: u64, held: &HashSet<Ino>) -> Result<bool, Error> {
    let folds: HashMap<Ino, (Cid<Bdasl>, i64)> = {
        let mut statement = tx.prepare("SELECT ino, link, size FROM ws_fold")?;
        let rows = statement.rows(())?.map(|row| {
            Ok((
                row.column::<i64>(0)? as u64,
                row.column::<Vec<u8>>(1)?,
                row.column::<i64>(2)?,
            ))
        });
        let mut folds = HashMap::new();
        for row in rows {
            let (ino, link, size) = row?;
            folds.insert(ino, (journal::cid(link)?, size));
        }
        folds
    };
    for (&ino, &(link, size)) in &folds {
        if size >= 0 {
            tx.execute(
                "UPDATE ws_inode SET link = ?2, base_size = ?3 WHERE ino = ?1 AND kind != 2",
                (&(ino as i64), &(link.to_bytes()), &(size)),
            )?;
        }
    }
    // Bindings first, so dropping an inode below also drops bindings to it.
    // Statements run once per entry or directory are prepared once.
    {
        let mut bind =
            tx.prepare("INSERT OR REPLACE INTO ws_bind (dir, name, ino) VALUES (?1, ?2, ?3)")?;
        let mut unbind = tx.prepare("DELETE FROM ws_bind WHERE dir = ?1 AND name = ?2")?;
        for (dir, name, ino) in journal::dirents_in(tx, layer)? {
            match ino {
                Some(ino) => bind.execute((&(dir as i64), &(name.as_ref()), &(ino as i64)))?,
                None => unbind.execute((&(dir as i64), &(name.as_ref())))?,
            };
        }
    }
    // The build folded every changed inode a path reaches; the others are
    // unreachable, and stay unreachable.
    let mut unreachable = BTreeSet::new();
    for node in journal::nodes_in(tx, layer)? {
        if let Some(&(_, size)) = folds.get(&node.ino) {
            let size = if size >= 0 { size as u64 } else { node.size };
            journal::put_node(
                tx,
                &Node {
                    layer: 0,
                    size,
                    floor: size,
                    ..node.clone()
                },
            )?;
            tx.execute(
                "DELETE FROM ws_node WHERE ino = ?1 AND layer = ?2",
                (&(node.ino as i64), &(layer as i64)),
            )?;
            tx.execute(
                "DELETE FROM ws_extent WHERE ino = ?1 AND layer = ?2",
                (&(node.ino as i64), &(layer as i64)),
            )?;
        } else {
            unreachable.insert(node.ino);
        }
    }
    let garbage = garbage(tx, &unreachable, held, layer)?;
    let mut kept = false;
    for &ino in &unreachable {
        if garbage.contains(&ino) {
            drop_inode(tx, ino)?;
        } else {
            // Unreachable but in use: keep its rows and writes.
            kept |= !journal::extents(tx, ino, layer)?.is_empty();
        }
    }
    // A rebuilt directory's bindings are in its new base now. An unreachable
    // directory is not rebuilt: if kept, it keeps this layer's bindings,
    // which replace any it kept from an earlier layer, so what it lists does
    // not change.
    let dirs: Vec<Ino> = {
        let mut statement = tx.prepare("SELECT DISTINCT dir FROM ws_dirent WHERE layer = ?1")?;
        statement
            .rows((layer as i64,))?
            .map(|row| row.column::<i64>(0))
            .map(|dir| dir.map(|dir| dir as u64))
            .collect::<Result<_, _>>()?
    };
    {
        let mut replace = tx.prepare(
            "DELETE FROM ws_dirent WHERE dir = ?1 AND layer < ?2 AND EXISTS
               (SELECT 1 FROM ws_dirent AS new
                WHERE new.dir = ?1 AND new.name = ws_dirent.name AND new.layer = ?2)",
        )?;
        let mut clear = tx.prepare("DELETE FROM ws_dirent WHERE dir = ?1 AND layer = ?2")?;
        for dir in dirs {
            if unreachable.contains(&dir) {
                replace.execute((&(dir as i64), &(layer as i64)))?;
            } else {
                clear.execute((&(dir as i64), &(layer as i64)))?;
            }
        }
    }
    tx.execute("DELETE FROM ws_op WHERE layer <= ?1", (layer as i64,))?;
    tx.execute("DELETE FROM ws_fold", ())?;
    Ok(kept)
}

/// The inodes a fold of `layer` drops, out of `unreachable`, the inodes the
/// layer changed that no path reaches.
///
/// They come in whole *detached trees*: the inodes under one unlinked
/// ancestor, the tree's top. A tree is dropped only if every member was
/// changed in `layer`, none since, and none is held. Otherwise all of it is
/// kept, so no kept inode loses its parent or a child it lists.
///
/// The work is linear in the inodes read, whatever the depth of a tree:
/// finding tops reads each row at most once, and each tree is checked once.
fn garbage(
    tx: &Connection,
    unreachable: &BTreeSet<Ino>,
    held: &HashSet<Ino>,
    layer: u64,
) -> Result<HashSet<Ino>, Error> {
    let mut known = HashMap::new();
    let mut tops: HashSet<Ino> = HashSet::new();
    let mut garbage = HashSet::new();
    for &ino in unreachable {
        let Some(top) = top(tx, ino, &mut known)? else {
            continue;
        };
        if !tops.insert(top) {
            continue;
        }
        if let Some(members) = dead_tree(tx, top, unreachable, held, layer)? {
            garbage.extend(members);
        }
    }
    Ok(garbage)
}

/// The top of the detached tree `ino` is in: its ancestor with no parent.
/// `None` if the chain reaches the root, or an ancestor with no row.
///
/// `known` holds, for each inode an earlier walk passed, its answer and the
/// number of links from it to the end of its chain. A walk stops at the
/// first inode it holds and adds the ones it passed, so walks from the
/// members of one tree read their shared ancestors once: a chain of n
/// directories takes n reads, not n²/2. With the counts, a chain of
/// `MAX_DEPTH` links or more is corrupt even if an earlier walk read its
/// upper part.
fn top(
    tx: &Connection,
    ino: Ino,
    known: &mut HashMap<Ino, (Option<Ino>, usize)>,
) -> Result<Option<Ino>, Error> {
    let mut walked = Vec::new();
    let mut at = ino;
    let (top, mut hops) = loop {
        if let Some(&answer) = known.get(&at) {
            break answer;
        }
        if walked.len() == MAX_DEPTH {
            return Err(corrupt("a directory chain does not reach the root"));
        }
        if at == ROOT {
            break (None, 0);
        }
        match journal::node_at(tx, at, NEWEST)? {
            None => break (None, 0),
            Some(node) => match node.parent {
                Some(parent) => {
                    walked.push(at);
                    at = parent;
                }
                None => break (Some(at), 0),
            },
        }
    };
    if walked.len() + hops >= MAX_DEPTH {
        return Err(corrupt("a directory chain does not reach the root"));
    }
    known.insert(at, (top, hops));
    for link in walked.into_iter().rev() {
        hops += 1;
        known.insert(link, (top, hops));
    }
    Ok(top)
}

/// Every member of the detached tree under `top`, if all of them are in
/// `unreachable`, not held and have no row above `layer`; `None` as soon as
/// one is not. Children are read one at a time, so a tree with an unchanged
/// child stops at the first one found.
fn dead_tree(
    tx: &Connection,
    top: Ino,
    unreachable: &BTreeSet<Ino>,
    held: &HashSet<Ino>,
    layer: u64,
) -> Result<Option<Vec<Ino>>, Error> {
    let eligible = |ino: Ino| -> Result<bool, Error> {
        Ok(unreachable.contains(&ino) && !held.contains(&ino) && !has_newer(tx, ino, layer)?)
    };
    if !eligible(top)? {
        return Ok(None);
    }
    let mut members = vec![top];
    let mut seen = HashSet::from([top]);
    let mut at = 0;
    while at < members.len() {
        let dir = members[at];
        at += 1;
        // A child is bound in its directory, by a recorded binding or a
        // numbered base entry; a binding it has left names another parent.
        for query in [
            "SELECT ino FROM ws_dirent WHERE dir = ?1 AND ino IS NOT NULL",
            "SELECT ino FROM ws_bind WHERE dir = ?1",
        ] {
            let mut statement = tx.prepare(query)?;
            let mut rows = statement.rows((dir as i64,))?;
            while let Some(mut row) = rows.next()? {
                let child = row.column::<i64>(0)? as u64;
                if seen.contains(&child)
                    || !journal::node_at(tx, child, NEWEST)?
                        .is_some_and(|node| node.parent == Some(dir))
                {
                    continue;
                }
                if !eligible(child)? {
                    return Ok(None);
                }
                seen.insert(child);
                members.push(child);
            }
        }
    }
    Ok(Some(members))
}

/// Recompute the length of `ino` at `layer` after recovery dropped some of
/// its writes there: replay the layer's surviving writes and its truncates,
/// in revision order, from the length the layer started at.
fn resize_after_drop(db: &Connection, ino: Ino, layer: u64, portable: bool) -> Result<(), Error> {
    let Some(mut node) = journal::node_at(db, ino, layer)?.filter(|node| node.layer == layer)
    else {
        return Ok(());
    };
    let inode = journal::inode(db, ino)?.ok_or(Error::Stale { ino })?;
    let mut size = match journal::node_at(db, ino, layer.saturating_sub(1))? {
        Some(below) if below.layer < layer => below.size,
        _ => inode.base_size,
    };
    let alive: HashSet<u64> = journal::extents(db, ino, layer)?
        .into_iter()
        .map(|extent| extent.seq)
        .collect();
    let mut statement = db.prepare(
        "SELECT seq, op, offset, len FROM ws_op WHERE ino = ?1 AND layer = ?2 ORDER BY id",
    )?;
    let ops = statement
        .rows((&(ino as i64), &(layer as i64)))?
        .map(|row| {
            Ok((
                row.column::<i64>(0)? as u64,
                row.column::<String>(1)?,
                row.column::<Option<i64>>(2)?.map(|value| value as u64),
                row.column::<Option<i64>>(3)?.map(|value| value as u64),
            ))
        });
    for op in ops {
        match op? {
            (seq, op, Some(offset), Some(len)) if op == "write" && alive.contains(&seq) => {
                size = size.max(offset + len);
            }
            (_, op, Some(new_size), _) if op == "truncate" => size = new_size,
            _ => {}
        }
    }
    if portable {
        journal::undo_lost_times(db, &mut node)?;
    }
    journal::put_node(
        db,
        &Node {
            size,
            floor: node.floor.min(size),
            ..node
        },
    )
}

/// Whether `ino` has a row above `layer`.
fn has_newer(tx: &Connection, ino: Ino, layer: u64) -> Result<bool, Error> {
    Ok(tx.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM ws_node WHERE ino = ?1 AND layer > ?2)",
        (&(ino as i64), &(layer as i64)),
        |row| row.column::<bool>(0),
    )?)
}

/// Delete every row of `ino`, and the entries it holds if it is a
/// directory: its recorded bindings and removals in every layer, and its
/// numbered base entries. A later build reads a layer's entries as edits of
/// their directory, so none may outlive it.
fn drop_inode(tx: &Connection, ino: Ino) -> Result<(), Error> {
    tx.execute("DELETE FROM ws_listing WHERE dir = ?1", (ino as i64,))?;
    for table in ["ws_node", "ws_extent", "ws_time_undo", "ws_inode"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE ino = ?1"),
            (ino as i64,),
        )?;
    }
    tx.execute("DELETE FROM ws_bind WHERE ino = ?1", (ino as i64,))?;
    tx.execute("DELETE FROM ws_dirent WHERE dir = ?1", (ino as i64,))?;
    tx.execute("DELETE FROM ws_bind WHERE dir = ?1", (ino as i64,))?;
    Ok(())
}

/// Drop every inode not reachable from the root at `layer`, after a
/// restart, when no handle can hold one and no snapshot is unfinished.
/// Returns how many were dropped. An inode whose chain meets an inode with
/// no row is unreachable.
fn sweep(db: &mut Connection, layer: u64) -> Result<u64, Error> {
    let tx = Transaction::deferred(db)?;
    let inos: Vec<Ino> = {
        let mut statement = tx.prepare("SELECT ino FROM ws_inode ORDER BY ino")?;
        statement
            .rows(())?
            .map(|row| row.column::<i64>(0))
            .map(|ino| ino.map(|ino| ino as u64))
            .collect::<Result<_, _>>()?
    };
    let mut reachable: HashMap<Ino, bool> = HashMap::from([(ROOT, true)]);
    let mut dropped = 0;
    for ino in inos {
        let mut chain = Vec::new();
        let mut at = ino;
        let verdict = loop {
            if let Some(&known) = reachable.get(&at) {
                break known;
            }
            if chain.len() > MAX_DEPTH {
                return Err(corrupt("a directory chain does not reach the root"));
            }
            chain.push(at);
            match journal::node_at(&tx, at, layer)?.and_then(|node| node.parent) {
                Some(parent) => at = parent,
                None => break false,
            }
        };
        for link in chain {
            reachable.insert(link, verdict);
        }
        if !verdict {
            drop_inode(&tx, ino)?;
            dropped += 1;
        }
    }
    tx.commit()?;
    Ok(dropped)
}

/// Repair what earlier versions left when they dropped an unreachable
/// directory: the entries recorded in it, which a build reads as edits of a
/// directory with no row, its numbered base entries, and rows of any layer,
/// the base included, that still name it as a parent and that a read or the
/// unfinished cut's build sees (the newest row of an inode, or its newest at
/// or below the frozen layer). Their inodes are unreachable, so detaching
/// them changes no tree; the unfinished cut can then build, and the sweep
/// after it drops them. Returns how many rows were repaired.
///
/// Older rows of an inode, which nothing reads again, may still name a
/// dropped parent: a kept inode that moved out of a tree later dropped.
fn repair(db: &mut Connection) -> Result<u64, Error> {
    journal::transact(db, |tx| {
        let mut repaired = 0;
        for table in ["ws_dirent", "ws_bind"] {
            repaired += tx.execute_changed(
                &format!("DELETE FROM {table} WHERE dir NOT IN (SELECT ino FROM ws_inode)"),
                (),
            )? as u64;
        }
        let frozen = match journal::unfinished(tx)? {
            Some(request) => journal::cut(tx, &request)?.map(|cut| cut.frozen_layer),
            None => None,
        };
        let rows: Vec<(Ino, u64)> = {
            let mut statement = tx.prepare(
                "SELECT ino, layer FROM ws_node
                 WHERE parent IS NOT NULL AND parent NOT IN (SELECT ino FROM ws_inode)",
            )?;
            statement
                .rows(())?
                .map(|row| Ok((row.column::<i64>(0)? as u64, row.column::<i64>(1)? as u64)))
                .collect::<Result<_, _>>()?
        };
        for (ino, layer) in rows {
            let seen = |at: u64| -> Result<bool, Error> {
                Ok(journal::node_at(tx, ino, at)?.is_some_and(|node| node.layer == layer))
            };
            if seen(NEWEST)? || frozen.map_or(Ok(false), seen)? {
                tx.execute(
                    "UPDATE ws_node SET parent = NULL, name = NULL WHERE ino = ?1 AND layer = ?2",
                    (&(ino as i64), &(layer as i64)),
                )?;
                repaired += 1;
            }
        }
        Ok(repaired)
    })
}

/// The BLAKE3 hash of an edit batch, binding its request ID to its body.
fn apply_hash(request: &ApplyRequest) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"vc.cov.ws.x1.apply\0");
    hasher.update(&request.expected_revision.to_be_bytes());
    let field = |hasher: &mut blake3::Hasher, bytes: &[u8]| {
        hasher.update(&(bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    for edit in &request.edits {
        match edit {
            ApplyEdit::Attach {
                path,
                link,
                executable,
            } => {
                hasher.update(&[0, u8::from(*executable)]);
                field(&mut hasher, path.key());
                field(&mut hasher, &link.to_bytes());
            }
            ApplyEdit::AttachDirectory { path, root } => {
                hasher.update(&[1]);
                field(&mut hasher, path.key());
                field(&mut hasher, &root.to_bytes());
            }
            ApplyEdit::Mkdir { path } => {
                hasher.update(&[2]);
                field(&mut hasher, path.key());
            }
            ApplyEdit::Symlink { path, target } => {
                hasher.update(&[3]);
                field(&mut hasher, path.key());
                field(&mut hasher, target);
            }
            ApplyEdit::SetExecutable { path, executable } => {
                hasher.update(&[4, u8::from(*executable)]);
                field(&mut hasher, path.key());
            }
            ApplyEdit::Rename { from, to } => {
                hasher.update(&[5]);
                field(&mut hasher, from.key());
                field(&mut hasher, to.key());
            }
            ApplyEdit::Remove { path } => {
                hasher.update(&[6]);
                field(&mut hasher, path.key());
            }
        }
    }
    hasher.finalize().as_bytes().to_vec()
}

/// Remove what an interrupted creation left in a workspace directory: the
/// journal and the spool. The lock, which the caller holds, stays.
pub(crate) fn remove_incomplete(dir: &std::path::Path) -> Result<(), Error> {
    for name in ["journal.sqlite", "journal.sqlite-wal", "journal.sqlite-shm"] {
        match fs::remove_file(dir.join(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    match fs::remove_dir_all(dir.join("spool")) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
