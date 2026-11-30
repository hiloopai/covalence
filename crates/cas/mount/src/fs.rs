//! Linux FUSE callbacks for a single pinned tree or private workspace.
//!
//! Worker mounts report exact permissions. On older profiles file modes
//! project to 0755 when owner-execute is set and 0644 otherwise;
//! directories report 0755 and symlinks 0777. Access time does not change on reads.
//! Regular files use direct I/O unless a local immutable backend grants read caching.
//! A backend access denial is `EACCES` for data reads too, including reads
//! issued by `sendfile` and `splice`. Linux reports a failed page-cache fill
//! as it chooses: 6.19 through 7.3.5 drop the reply's errno and return `EIO`,
//! and before 7.3.6 and 7.4 they fill the page cache for `sendfile` and
//! `splice` on a direct-I/O file unless the descriptor has `O_DIRECT`.
//! Linux can return a completed prefix if a later FUSE read in one syscall fails.
//! The mount does not negotiate kernel writeback,
//! shared writable mappings or ID-mapped requests. Visible `O_SYNC` and
//! `O_DSYNC` flags are rejected with `EOPNOTSUPP`. Where the transport may
//! hide them, each write syncs the file before replying. A failed sync does
//! not roll back the write. Explicit file and directory sync requests are
//! always forwarded for authorized handles; `ENOSYS` becomes `EOPNOTSUPP`.
//!
//! Pinned trees and workspaces retain positions in an unchanged listing for
//! the open directory's lifetime. Across edits, the last 128 emitted entries
//! resume after their original raw names, even after deletion or inode reuse.
//! Other old or unknown positions return `ESTALE` without a directory scan.
//! Position memory per handle grows linearly with the names scanned: one
//! anchor per 128 names in a forward scan (about 780 per 100,000 names).
//! Scans resumed from different recent names after an edit can overlap.
//! Zero restarts enumeration. Cookies do not persist across remounts.
//! Immutable inode numbers can be reused. FUSE handles are never reused;
//! requests using a released immutable-tree handle return `ESTALE`.
//!
//! Linked entries report one link, including directories; detached entries
//! report zero. `..` follows a held directory across moves and points to the
//! directory itself after removal. If the backend has no reverse lookup, a
//! fresh lookup can confirm the last known name. If that name is gone or
//! replaced, return `EOPNOTSUPP`: it cannot distinguish removal from a move.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fuser::{
    AccessFlags, BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    ForgetOne, Generation, INodeNo, InitFlags, IoctlFlags, KernelConfig, LockOwner, OpenFlags,
    Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyIoctl, ReplyOpen, ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};

use crate::backend::{
    Backend, Info, Inode, Kind, MEMORY_PROFILE, MetadataObservation, Node, SOURCE_PROFILE,
    TIMESTAMP_32K_PROFILE, TIMESTAMP_PROFILE, TimeUpdate,
};

mod hot_ops;
pub(crate) mod kernel;
mod positions;
use hot_ops::{HotOps, Op};

type Result<T> = std::result::Result<T, Errno>;
type Dispatch = dyn Fn(u32, u64, u32, &[u8], u32) -> io::Result<Vec<u8>> + Send + Sync;
const ROOT: Inode = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    OrdinaryRead,
    Fresh,
    Write,
}

impl Admission {
    fn fresh(write: bool) -> Self {
        if write { Self::Write } else { Self::Fresh }
    }
}

fn reject_sync_flags(flags: OpenFlags) -> Result<()> {
    if flags.0 & (libc::O_SYNC | libc::O_DSYNC) != 0 {
        Err(Errno::EOPNOTSUPP)
    } else {
        Ok(())
    }
}

fn required_sync(error: Errno) -> Errno {
    if error == Errno::ENOSYS {
        Errno::EOPNOTSUPP
    } else {
        error
    }
}

fn authorize(uid: Option<u32>, owner: u32) -> Result<u32> {
    uid.filter(|&uid| uid == owner).ok_or(Errno::EACCES)
}

fn component(name: &[u8]) -> Result<()> {
    if name.len() > 255 {
        return Err(Errno::ENAMETOOLONG);
    }
    if name.is_empty() || name == b"." || name == b".." || name.contains(&0) || name.contains(&b'/')
    {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn executable(mode: u32, umask: u32) -> Result<bool> {
    if mode & 0o7000 != 0 {
        return Err(Errno::EPERM);
    }
    Ok(mode & !umask & 0o100 != 0)
}

fn profile(kind: Kind) -> (FileType, u16) {
    match kind {
        Kind::File(false) => (FileType::RegularFile, 0o644),
        Kind::File(true) => (FileType::RegularFile, 0o755),
        Kind::Directory => (FileType::Directory, 0o755),
        Kind::Symlink => (FileType::Symlink, 0o777),
    }
}

struct Pin {
    backend: Arc<dyn Backend>,
    ino: Inode,
}

impl Pin {
    fn new(backend: &Arc<dyn Backend>, ino: Inode, write: bool) -> Result<Self> {
        backend.open(ino, write)?;
        Ok(Self {
            backend: backend.clone(),
            ino,
        })
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        self.backend.close(self.ino);
    }
}

struct Known {
    edge: Option<(Inode, Vec<u8>)>,
    lookups: u64,
    opens: u64,
}

#[derive(Clone, Copy)]
struct Access {
    read: bool,
    write: bool,
}

impl Access {
    fn from_flags(flags: OpenFlags) -> Result<Self> {
        match flags.0 & libc::O_ACCMODE {
            libc::O_RDONLY => Ok(Self {
                read: true,
                write: false,
            }),
            libc::O_WRONLY => Ok(Self {
                read: false,
                write: true,
            }),
            libc::O_RDWR => Ok(Self {
                read: true,
                write: true,
            }),
            _ => Err(Errno::EINVAL),
        }
    }
}

const PAGE: usize = 128;
type Cursors = Arc<Mutex<positions::Positions>>;

enum Use {
    File(Access),
    Directory(Cursors),
}
struct Handle {
    pin: Arc<Pin>,
    usage: Use,
}

#[derive(Default)]
struct State {
    known: HashMap<Inode, Known>,
    handles: HashMap<FileHandle, Handle>,
    next: u64,
    stale_handles: bool,
    forget_summary: bool,
    forget_stats: ForgetStats,
}

#[derive(Default)]
struct ForgetStats {
    lookup_calls: u64,
    getattr_calls: u64,
    root_getattr_calls: u64,
    forget_calls: u64,
    batch_forget_calls: u64,
    forgotten_nlookup: u64,
    released_nlookup: u64,
    reclaimed_by_forget: u64,
    reclaimed_on_release: u64,
    peak_live: usize,
    highest_inode: Inode,
}

impl State {
    fn live_inodes(&self) -> usize {
        self.known.len() + usize::from(!self.known.contains_key(&ROOT))
    }

    fn remember(&mut self, parent: Inode, name: &OsStr, node: Node) -> Result<()> {
        let count = self.known.len();
        let known = self.known.entry(node.ino).or_insert(Known {
            edge: None,
            lookups: 0,
            opens: 0,
        });
        known.lookups = known.lookups.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        if !matches!(&known.edge, Some((p, n)) if *p == parent && n == name.as_bytes()) {
            known.edge = Some((parent, name.as_bytes().to_vec()));
        }
        if self.forget_summary && self.known.len() != count {
            self.forget_stats.peak_live = self.forget_stats.peak_live.max(self.live_inodes());
            self.forget_stats.highest_inode = self.forget_stats.highest_inode.max(node.ino);
        }
        Ok(())
    }

    fn forget(&mut self, backend: &dyn Backend, ino: Inode, count: u64) {
        self.forget_stats.forgotten_nlookup =
            self.forget_stats.forgotten_nlookup.saturating_add(count);
        if let Some(known) = self.known.get_mut(&ino) {
            let released = count.min(known.lookups);
            backend.forget(ino, released);
            known.lookups -= released;
            self.forget_stats.released_nlookup += released;
            if known.lookups == 0 && known.opens == 0 {
                self.known.remove(&ino);
                self.forget_stats.reclaimed_by_forget += u64::from(ino != ROOT);
            }
        }
    }

    fn install(
        &mut self,
        backend: &Arc<dyn Backend>,
        ino: Inode,
        usage: Use,
    ) -> Result<FileHandle> {
        let fh = self.next_handle()?;
        let write = matches!(usage, Use::File(Access { write: true, .. }));
        self.install_pin(fh, Pin::new(backend, ino, write)?, usage);
        Ok(fh)
    }

    fn next_handle(&self) -> Result<FileHandle> {
        self.next
            .checked_add(1)
            .map(FileHandle)
            .ok_or(Errno::EMFILE)
    }

    fn install_pin(&mut self, fh: FileHandle, pin: Pin, usage: Use) {
        let known = self.known.entry(pin.ino).or_insert(Known {
            edge: None,
            lookups: 0,
            opens: 0,
        });
        known.opens += 1;
        self.next = fh.0;
        self.handles.insert(
            fh,
            Handle {
                pin: Arc::new(pin),
                usage,
            },
        );
    }

    fn handle(&self, ino: Inode, fh: FileHandle) -> Result<&Handle> {
        match self.handles.get(&fh) {
            Some(handle) if handle.pin.ino == ino => Ok(handle),
            None if self.stale_handles && fh.0 != 0 && fh.0 <= self.next => Err(Errno::ESTALE),
            _ => Err(Errno::EBADF),
        }
    }

    fn checked(&self, ino: Inode, fh: FileHandle, dir: bool) -> Result<&Handle> {
        let handle = self.handle(ino, fh)?;
        if matches!(handle.usage, Use::Directory(_)) == dir {
            Ok(handle)
        } else {
            Err(Errno::EBADF)
        }
    }

    fn release(&mut self, ino: Inode, fh: FileHandle, dir: bool) -> Result<()> {
        self.checked(ino, fh, dir)?;
        self.handles.remove(&fh);
        if let Some(known) = self.known.get_mut(&ino) {
            known.opens -= 1;
            if known.opens == 0 && known.lookups == 0 {
                self.known.remove(&ino);
                self.forget_stats.reclaimed_on_release += u64::from(ino != ROOT);
            }
        }
        Ok(())
    }
}

/// A single-principal Linux filesystem with mount-local handle and lookup lifetimes.
pub struct MountFs {
    pub(crate) service_uid: Option<u32>,
    pub(crate) metadata_probe: Option<Arc<kernel::probe::Probe>>,
    // Set only by the service which installs Linux default_permissions and zero TTL.
    pub(crate) kernel_mode_readers: bool,
    pub(crate) userspace_permissions: bool,
    pub(crate) cache: Arc<kernel::Cache>,
    // A request arrives on a FUSE worker, not the thread that entered the mount session.
    session: tracing::Span,
    hot: Option<Box<HotOps>>,
    backend: Arc<dyn Backend>,
    control: Box<Dispatch>,
    owner_uid: u32,
    owner_gid: u32,
    writer_fence: u64,
    binding: Option<Info>,
    state: Mutex<State>,
    dir_ioctl: bool,
    // Record unmarked READs for the page sweep; set at INIT.
    guard_page_fills: bool,
    // Unit tests fix the kernel kind; `None` reads it from the running kernel.
    pub(crate) assume_native: Option<bool>,
    pub(crate) native_write_flags: Arc<AtomicBool>,
    pub(crate) pinned_abi: Option<fuser::Version>,
    pub(crate) forget_summary: bool,
}

impl Drop for MountFs {
    fn drop(&mut self) {
        if let Some(hot) = &self.hot {
            hot.record(&self.session);
        }
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        if state.forget_summary {
            use std::io::Write as _;
            let stats = &state.forget_stats;
            let _ = writeln!(
                io::stderr().lock(),
                "casfs lookup_calls={} getattr_calls={} root_getattr_calls={}",
                stats.lookup_calls,
                stats.getattr_calls,
                stats.root_getattr_calls,
            );
            let _ = writeln!(
                io::stderr().lock(),
                "casfs forget_calls={} batch_forget_calls={} forgotten_nlookup={} released_nlookup={} reclaimed_by_forget={} reclaimed_on_release={} live_inodes={} peak_live_inodes={} highest_inode={}",
                stats.forget_calls,
                stats.batch_forget_calls,
                stats.forgotten_nlookup,
                stats.released_nlookup,
                stats.reclaimed_by_forget,
                stats.reclaimed_on_release,
                state.live_inodes(),
                stats.peak_live.max(1),
                stats.highest_inode.max(ROOT),
            );
        }
        for (ino, known) in state.known.drain() {
            if known.lookups > 0 {
                self.backend.forget(ino, known.lookups);
            }
        }
    }
}

impl MountFs {
    /// Bind callbacks to a backend, control dispatcher, mount owner and writer fence.
    ///
    /// The backend and dispatcher must represent the same authorization and workspace.
    /// The dispatcher receives the authenticated UID, mount fence, command, input and output size.
    /// Standalone sessions sync each write because their transport is unknown.
    pub fn new(
        backend: Arc<dyn Backend>,
        control: impl Fn(u32, u64, u32, &[u8], u32) -> io::Result<Vec<u8>> + Send + Sync + 'static,
        owner_uid: u32,
        owner_gid: u32,
        writer_fence: u64,
    ) -> Self {
        let session = hot_ops::session();
        Self {
            service_uid: None,
            metadata_probe: None,
            cache: Arc::new(kernel::Cache::new(crate::backend::KernelCache::Off)),
            kernel_mode_readers: false,
            userspace_permissions: false,
            backend,
            hot: (!session.is_disabled()).then(Box::default),
            session,
            control: Box::new(control),
            owner_uid,
            owner_gid,
            writer_fence,
            binding: None,
            state: Mutex::default(),
            dir_ioctl: false,
            guard_page_fills: false,
            assume_native: None,
            native_write_flags: Arc::default(),
            pinned_abi: None,
            forget_summary: false,
        }
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| Errno::EIO)
    }

    fn check(&self, req: &Request, write: bool) -> Result<()> {
        self.check_as(req, Admission::fresh(write))
    }

    fn check_as(&self, req: &Request, admission: Admission) -> Result<()> {
        if admission == Admission::Write || !self.kernel_mode_readers || req.uid().is_none() {
            authorize(req.uid(), self.owner_uid)?;
        }
        self.check_scope(admission)
    }

    fn check_scope(&self, admission: Admission) -> Result<()> {
        self.observe_scope(self.decide_scope(admission))
    }

    fn observe_scope<T>(&self, result: Result<T>) -> Result<T> {
        if matches!(result, Err(e) if e == Errno::ESTALE || e == Errno::EACCES) {
            // A guarded mount's page sweep fails closed on a missed deadline from now on.
            self.cache.observe_grant_change();
        }
        result
    }

    fn decide_scope(&self, admission: Admission) -> Result<()> {
        self.cache.check_live()?;
        let bound = self.binding.ok_or(Errno::ESTALE)?;
        let current = if admission == Admission::OrdinaryRead {
            self.backend.read_info()?
        } else {
            self.backend.info()?
        };
        self.check_binding(&current)?;
        if admission == Admission::Write && !(bound.writable && current.writable) {
            return Err(Errno::EROFS);
        }
        Ok(())
    }

    fn check_binding(&self, current: &Info) -> Result<()> {
        let bound = self.binding.ok_or(Errno::ESTALE)?;
        if current.workspace_id != bound.workspace_id
            || current.origin != bound.origin
            || current.profile != bound.profile
        {
            return Err(Errno::ESTALE);
        }
        Ok(())
    }

    fn release_data(&self, data: Vec<u8>) -> Result<Vec<u8>> {
        self.check_scope(Admission::Fresh)?;
        Ok(data)
    }

    fn release_metadata<T>(
        &self,
        observation: &mut Option<Box<dyn MetadataObservation + '_>>,
        prepared: Result<T>,
        discard: impl FnOnce(T),
    ) -> Result<T> {
        if let Some(observation) = observation
            && let Err(error) = self.observe_scope(observation.release().map_err(Into::into))
        {
            if let Ok(value) = prepared {
                discard(value);
            }
            return Err(error);
        }
        prepared
    }

    fn check_directory_access(
        &self,
        req: &Request,
        ino: Inode,
        admission: Admission,
    ) -> Result<()> {
        // The service opens the root to bind its socket and hand off a real
        // directory FD. Content operations and ioctls still check the caller.
        if ino == ROOT
            && admission != Admission::Write
            && req
                .uid()
                .is_some_and(|uid| uid == 0 || Some(uid) == self.service_uid)
        {
            self.check_scope(admission)
        } else {
            self.check_as(req, admission)
        }
    }

    fn owner(&self, owner: Owner) -> Result<()> {
        if owner.uid != self.owner_uid || owner.gid != self.owner_gid {
            return Err(Errno::EPERM);
        }
        Ok(())
    }

    fn parent(&self, state: &State, ino: Inode) -> Result<Option<Inode>> {
        match self.backend.parent(ino) {
            Ok(parent) => return Ok(parent),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {}
            Err(err) => return Err(err.into()),
        }
        self.verify_edge(state, ino)
    }

    fn verify_edge(&self, state: &State, ino: Inode) -> Result<Option<Inode>> {
        let (parent, name) = state
            .known
            .get(&ino)
            .and_then(|known| known.edge.as_ref())
            .ok_or(Errno::EOPNOTSUPP)?;
        match self.backend.lookup(*parent, name) {
            Ok(node) => {
                self.backend.forget(node.ino, 1);
                if node.ino == ino {
                    Ok(Some(*parent))
                } else {
                    Err(Errno::EOPNOTSUPP)
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Err(Errno::EOPNOTSUPP),
            Err(err) => Err(err.into()),
        }
    }

    fn is_linked(&self, state: &State, ino: Inode) -> Result<bool> {
        match self.backend.is_linked(ino) {
            Ok(linked) => Ok(linked),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                self.verify_edge(state, ino).map(|parent| parent.is_some())
            }
            Err(err) => Err(err.into()),
        }
    }

    fn attr(&self, node: Node, linked: bool) -> Result<FileAttr> {
        let (kind, perm) = profile(node.kind);
        let nlink = match (linked, node.kind) {
            (true, Kind::Directory) => self.backend.directory_link_count(node.ino)?,
            _ => u32::from(linked),
        };
        let perm = if self.worker() {
            node.mode.filter(|p| *p <= 0o777).unwrap_or(0)
        } else {
            perm
        };
        Ok(FileAttr {
            ino: INodeNo(node.ino),
            size: node.size,
            blocks: node.size.div_ceil(512),
            atime: node.atime,
            mtime: node.mtime,
            ctime: node.ctime,
            crtime: UNIX_EPOCH,
            kind,
            perm,
            nlink,
            uid: self.owner_uid,
            gid: self.owner_gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    fn entry(
        &self,
        state: &mut State,
        parent: Inode,
        name: &OsStr,
        node: Node,
    ) -> Result<(FileAttr, Generation)> {
        let attr = self
            .attr(node, true)
            .and_then(|attr| {
                state.remember(parent, name, node)?;
                Ok(attr)
            })
            .inspect_err(|_| self.backend.forget(node.ino, 1))?;
        Ok((attr, Generation(node.generation)))
    }

    fn worker(&self) -> bool {
        self.binding
            .is_some_and(|info| info.profile == crate::backend::WORKER_PROFILE)
    }

    fn create_node(
        &self,
        parent: Inode,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
        mode: u16,
    ) -> Result<Node> {
        Ok(if self.worker() {
            self.backend
                .create_with_mode(parent, name, kind, target, open, mode)?
        } else {
            self.backend.create(parent, name, kind, target, open)?
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn create_entry(
        &self,
        req: &Request,
        parent: Inode,
        name: &OsStr,
        owner: Owner,
        kind: Kind,
        target: Option<&[u8]>,
        mode: u16,
    ) -> Result<(FileAttr, Generation)> {
        self.check(req, true)?;
        self.owner(owner)?;
        component(name.as_bytes())?;
        let mut state = self.state()?;
        let node = self.create_node(parent, name.as_bytes(), kind, target, None, mode)?;
        self.entry(&mut state, parent, name, node)
    }

    fn remove(&self, req: &Request, parent: Inode, name: &OsStr, directory: bool) -> Result<()> {
        self.check(req, true)?;
        component(name.as_bytes())?;
        self.backend.unlink(parent, name.as_bytes(), directory)?;
        Ok(())
    }

    fn file(&self, ino: Inode, fh: FileHandle, read: bool, write: bool) -> Result<Arc<Pin>> {
        let state = self.state()?;
        let handle = state.checked(ino, fh, false)?;
        if let Use::File(access) = handle.usage
            && (!read || access.read)
            && (!write || access.write)
        {
            Ok(handle.pin.clone())
        } else {
            Err(Errno::EBADF)
        }
    }

    fn listing(
        &self,
        ino: Inode,
        fh: FileHandle,
        offset: u64,
        mut emit: impl FnMut(Inode, u64, FileType, &[u8]) -> bool,
    ) -> Result<()> {
        let (parent, _pin, cursors) = {
            let state = self.state()?;
            let handle = state.checked(ino, fh, true)?;
            let Use::Directory(cursors) = &handle.usage else {
                return Err(Errno::EBADF);
            };
            (
                if offset <= 1 {
                    self.parent(&state, ino)?.unwrap_or(ino)
                } else {
                    ino
                },
                handle.pin.clone(),
                cursors.clone(),
            )
        };
        if offset == 0 && emit(ino, 1, FileType::Directory, b".") {
            return Ok(());
        }
        if offset <= 1 && emit(parent, 2, FileType::Directory, b"..") {
            return Ok(());
        }
        cursors.lock().map_err(|_| Errno::EIO)?.list(
            self.backend.as_ref(),
            ino,
            offset,
            |node, cookie, name| emit(node.ino, cookie, profile(node.kind).0, name),
        )
    }

    fn unsupported(&self, req: &Request, write: bool) -> Errno {
        self.check(req, write).err().unwrap_or(Errno::EOPNOTSUPP)
    }

    fn sync(&self, req: &Request, ino: Inode, fh: FileHandle, directory: bool) -> Result<()> {
        if !self.kernel_mode_readers || req.uid().is_none() {
            authorize(req.uid(), self.owner_uid).map_err(required_sync)?;
        }
        self.check_scope(Admission::Fresh).map_err(required_sync)?;
        let _pin = self.state()?.checked(ino, fh, directory)?.pin.clone();
        self.sync_backend(ino, directory)
    }

    fn sync_backend(&self, ino: Inode, directory: bool) -> Result<()> {
        self.backend
            .fsync(ino, directory)
            .map_err(|err| required_sync(err.into()))
    }

    fn write_data(&self, ino: Inode, offset: u64, data: &[u8]) -> Result<u32> {
        offset.checked_add(data.len() as u64).ok_or(Errno::EFBIG)?;
        let count = self.backend.write(ino, offset, data)?;
        if count as usize > data.len() {
            return Err(Errno::EIO);
        }
        if !self.native_write_flags.load(Ordering::Relaxed) {
            self.sync_backend(ino, false)?;
        }
        Ok(count)
    }
}

fn entry_reply(
    reply: ReplyEntry,
    result: Result<(FileAttr, Generation)>,
    ttl: impl FnOnce(Inode) -> Duration,
) {
    match result {
        Ok((attr, generation)) => reply.entry(&ttl(attr.ino.0), &attr, generation),
        Err(error) => reply.error(error),
    }
}

fn empty_reply(reply: ReplyEmpty, result: Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(error),
    }
}

macro_rules! fill {
    ($fs:expr, $reply:expr) => {
        match $fs.cache.fill() {
            Ok(g) => g,
            Err(e) => return $reply.error(e),
        }
    };
}

impl Filesystem for MountFs {
    fn with_worker<R>(&self, run: impl FnOnce() -> R) -> R {
        // Provider work nested inside callbacks inherits this mount, even on
        // read-only metadata requests that don't create their own spans.
        self.session.in_scope(run)
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.init", skip_all)]
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let bound = self.backend.info()?;
        if !matches!(
            bound.profile,
            SOURCE_PROFILE
                | TIMESTAMP_PROFILE
                | TIMESTAMP_32K_PROFILE
                | MEMORY_PROFILE
                | crate::backend::WORKER_PROFILE
        ) {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        let state = self
            .state
            .get_mut()
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        state.stale_handles = bound.profile == SOURCE_PROFILE && !bound.writable;
        state.forget_summary = state.stale_handles && self.forget_summary;
        self.guard_page_fills = self.cache.guards_page_fills(
            self.backend.grant_can_be_revoked(),
            self.assume_native
                .unwrap_or_else(|| crate::service::native_kernel_release().unwrap_or(true)),
        );
        self.binding = Some(bound);
        self.dir_ioctl = config.kernel_abi() >= fuser::Version(7, 18)
            && config
                .add_capabilities(InitFlags::FUSE_HAS_IOCTL_DIR)
                .is_ok();
        check_probe_abi(self.pinned_abi, config.negotiated_abi(), self.dir_ioctl)?;
        Ok(())
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if let Some(attr) = self
            .metadata_probe
            .as_ref()
            .and_then(|probe| probe.lookup(req, parent, name))
        {
            return reply.entry(&kernel::probe::TTL, &attr, Generation(1));
        }
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Lookup));
        let fill = fill!(self, reply);
        let start = Instant::now();
        let ttl = |ino| fill.metadata_ttl(self.backend.as_ref(), start, ino);
        let mut observation =
            match self.observe_scope(self.backend.metadata_observation().map_err(Into::into)) {
                Ok(observation) => observation,
                Err(error) => return reply.error(error),
            };
        let result = (|| {
            // The kernel's permission GETATTR used to validate the root listing
            // before searching it. Preserve this check for a top-level lookup.
            let admission = if self.userspace_permissions && parent.0 == ROOT {
                Admission::Fresh
            } else {
                Admission::OrdinaryRead
            };
            self.check_as(req, admission)?;
            component(name.as_bytes())?;
            let mut state = self.state()?;
            if state.forget_summary {
                state.forget_stats.lookup_calls += 1;
            }
            let prepared = match self.backend.lookup(parent.0, name.as_bytes()) {
                Ok(node) => self.entry(&mut state, parent.0, name, node).map(Some),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            };
            self.release_metadata(&mut observation, prepared, |entry| {
                if let Some((attr, _)) = entry {
                    state.forget(self.backend.as_ref(), attr.ino.0, 1);
                }
            })
        })();
        match result {
            Ok(Some(pair)) => entry_reply(reply, Ok(pair), ttl),
            Ok(None) => {
                let ttl = ttl(0);
                if ttl.is_zero() {
                    reply.error(Errno::ENOENT)
                } else {
                    reply.negative(ttl)
                }
            }
            Err(e) => reply.error(e),
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.forget", skip_all)]
    fn forget(&self, _: &Request, ino: INodeNo, count: u64) {
        if let Ok(mut state) = self.state() {
            state.forget_stats.forget_calls += 1;
            state.forget(self.backend.as_ref(), ino.0, count);
        }
    }

    fn batch_forget(&self, _: &Request, nodes: &[ForgetOne]) {
        if let Ok(mut state) = self.state() {
            state.forget_stats.batch_forget_calls += 1;
            for node in nodes {
                state.forget(self.backend.as_ref(), node.nodeid().0, node.nlookup());
            }
        }
    }

    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        if let Some(attr) = self
            .metadata_probe
            .as_ref()
            .and_then(|probe| probe.getattr(req, ino))
        {
            return reply.attr(&kernel::probe::TTL, &attr);
        }
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Getattr));
        let fill = fill!(self, reply);
        let start = Instant::now();
        let mut observation =
            match self.observe_scope(self.backend.metadata_observation().map_err(Into::into)) {
                Ok(observation) => observation,
                Err(error) => return reply.error(error),
            };
        let result = (|| {
            self.check_directory_access(req, ino.0, Admission::OrdinaryRead)?;
            let mut state = self.state()?;
            if state.forget_summary {
                state.forget_stats.getattr_calls += 1;
                state.forget_stats.root_getattr_calls += u64::from(ino.0 == ROOT);
            }
            let prepared = (|| {
                if let Some(fh) = fh {
                    state.handle(ino.0, fh)?;
                }
                let (node, linked) = self.backend.getattr_with_link(ino.0)?;
                let linked = match linked {
                    Some(linked) => linked,
                    None => self.is_linked(&state, ino.0)?,
                };
                self.attr(node, linked)
            })();
            self.release_metadata(&mut observation, prepared, drop)
        })();
        match result {
            Ok(attr) => reply.attr(
                &fill.metadata_ttl(self.backend.as_ref(), start, ino.0),
                &attr,
            ),
            Err(error) => reply.error(error),
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.setattr", skip_all)]
    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let fill = fill!(self, reply);
        let start = Instant::now();
        let result = (|| {
            self.check(req, true)?;
            if uid.is_some_and(|uid| uid != self.owner_uid)
                || gid.is_some_and(|gid| gid != self.owner_gid)
            {
                return Err(Errno::EPERM);
            }
            // Linux may send a ctime hint along with a metadata change. The
            // backend owns ctime and advances it with the committed edit.
            let with_times = atime.is_some() || mtime.is_some();
            if (with_times
                && self.binding.is_none_or(|info| {
                    !matches!(
                        info.profile,
                        TIMESTAMP_PROFILE | TIMESTAMP_32K_PROFILE | crate::backend::WORKER_PROFILE
                    )
                }))
                || crtime.is_some()
                || chgtime.is_some()
                || bkuptime.is_some()
                || flags.is_some()
            {
                return Err(Errno::EOPNOTSUPP);
            }
            let state = self.state()?;
            if let Some(fh) = fh {
                let handle = state.handle(ino.0, fh)?;
                if size.is_some() && !matches!(handle.usage, Use::File(Access { write: true, .. }))
                {
                    return Err(Errno::EBADF);
                }
            }
            let node = self.backend.getattr(ino.0)?;
            let linked = self.is_linked(&state, ino.0)?;
            let exec = mode
                .map(|mode| executable(mode, 0))
                .transpose()?
                .filter(|_| matches!(node.kind, Kind::File(_)));
            // The kernel's default_permissions performs the POSIX distinction
            // between explicit/mixed times and both-now (owner or write access),
            // as well as eliding OMIT/OMIT. The check above additionally binds
            // every mutation to this private mount's admitted UID.
            let update = |time| match time {
                TimeOrNow::Now => TimeUpdate::Now,
                TimeOrNow::SpecificTime(time) => TimeUpdate::Explicit(time),
            };
            // An accepted ownership or non-file mode request still touches ctime.
            let node = if self.worker() {
                self.backend.setattr_with_mode(
                    ino.0,
                    size,
                    mode.map(|m| (m & 0o777) as u16),
                    atime.map(update),
                    mtime.map(update),
                )?
            } else {
                self.backend.setattr_with_times(
                    ino.0,
                    size,
                    exec,
                    atime.map(update),
                    mtime.map(update),
                )?
            };
            self.attr(node, linked)
        })();
        match result {
            Ok(attr) => reply.attr(
                &fill.metadata_ttl(self.backend.as_ref(), start, ino.0),
                &attr,
            ),
            Err(error) => reply.error(error),
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.readlink", skip_all)]
    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        match self
            .check_as(req, Admission::OrdinaryRead)
            .and_then(|()| self.release_data(self.backend.readlink(ino.0)?))
        {
            Ok(bytes) => reply.data(&bytes),
            Err(error) => reply.error(error),
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.mknod", skip_all)]
    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let fill = fill!(self, reply);
        let start = Instant::now();
        entry_reply(
            reply,
            (|| {
                self.check(req, true)?;
                if !matches!(mode & libc::S_IFMT, 0 | libc::S_IFREG) {
                    return Err(Errno::EOPNOTSUPP);
                }
                self.create_entry(
                    req,
                    parent.0,
                    name,
                    owner,
                    Kind::File(executable(mode, umask)?),
                    None,
                    (mode & !umask & 0o777) as u16,
                )
            })(),
            |ino| fill.metadata_ttl(self.backend.as_ref(), start, ino),
        );
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.mkdir", skip_all)]
    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let fill = fill!(self, reply);
        let start = Instant::now();
        entry_reply(
            reply,
            (|| {
                self.check(req, true)?;
                executable(mode, umask)?;
                self.create_entry(
                    req,
                    parent.0,
                    name,
                    owner,
                    Kind::Directory,
                    None,
                    (mode & !umask & 0o777) as u16,
                )
            })(),
            |ino| fill.metadata_ttl(self.backend.as_ref(), start, ino),
        );
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.symlink", skip_all)]
    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let fill = fill!(self, reply);
        let start = Instant::now();
        entry_reply(
            reply,
            self.create_entry(
                req,
                parent.0,
                name,
                owner,
                Kind::Symlink,
                Some(target.as_os_str().as_bytes()),
                0o777,
            ),
            |ino| fill.metadata_ttl(self.backend.as_ref(), start, ino),
        );
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.unlink", skip_all)]
    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        empty_reply(reply, self.remove(req, parent.0, name, false));
    }
    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.rmdir", skip_all)]
    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        empty_reply(reply, self.remove(req, parent.0, name, true));
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.rename", skip_all)]
    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        dest: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        empty_reply(
            reply,
            (|| {
                self.check(req, true)?;
                if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
                    return Err(Errno::EOPNOTSUPP);
                }
                component(name.as_bytes())?;
                component(new_name.as_bytes())?;
                self.backend.rename(
                    parent.0,
                    name.as_bytes(),
                    dest.0,
                    new_name.as_bytes(),
                    flags.contains(RenameFlags::RENAME_NOREPLACE),
                )?;
                Ok(())
            })(),
        );
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Open));
        let _fill = fill!(self, reply);
        let result = (|| {
            let access = Access::from_flags(flags)?;
            self.check(req, access.write)?;
            reject_sync_flags(flags)?;
            let mut state = self.state()?;
            match self.backend.getattr(ino.0)?.kind {
                Kind::Directory => return Err(Errno::EISDIR),
                Kind::Symlink => return Err(Errno::ELOOP),
                Kind::File(_) => {}
            }
            Ok((
                state.install(&self.backend, ino.0, Use::File(access))?,
                self.cache.flags(ino.0, access.write),
            ))
        })();
        match result {
            Ok((fh, flags)) => reply.opened(fh, flags),
            Err(error) => reply.error(error),
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.create", skip_all)]
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        let fill = fill!(self, reply);
        let start = Instant::now();
        let result = (|| {
            self.check(req, true)?;
            self.owner(owner)?;
            component(name.as_bytes())?;
            let access = Access::from_flags(OpenFlags(flags))?;
            reject_sync_flags(OpenFlags(flags))?;
            let mut state = self.state()?;
            let fh = state.next_handle()?;
            let node = self.create_node(
                parent.0,
                name.as_bytes(),
                Kind::File(executable(mode, umask)?),
                None,
                Some(access.write),
                (mode & !umask & 0o777) as u16,
            )?;
            let pin = Pin {
                backend: self.backend.clone(),
                ino: node.ino,
            };
            let (attr, generation) = self.entry(&mut state, parent.0, name, node)?;
            state.install_pin(fh, pin, Use::File(access));
            Ok((
                attr,
                generation,
                fh,
                self.cache.flags(node.ino, access.write),
            ))
        })();
        match result {
            Ok((attr, generation, fh, flags)) => reply.created(
                &fill.metadata_ttl(self.backend.as_ref(), start, attr.ino.0),
                &attr,
                generation,
                fh,
                flags,
            ),
            Err(error) => reply.error(error),
        }
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Read));
        let fill = fill!(self, reply);
        self.cache.reading();
        if (!self.kernel_mode_readers || req.uid().is_none())
            && let Err(error) = authorize(req.uid(), self.owner_uid)
        {
            reply.error(error);
            return;
        }
        // A native page fill still uses the sweeper's existing publication path.
        if self.cache.sweeps_pages()
            && (!self.guard_page_fills || lock_owner.is_some())
            && self.backend.releases_direct_reads()
        {
            let released = (|| {
                self.cache.check_live()?;
                if self.binding.is_none() {
                    return Err(Errno::ESTALE);
                }
                let _pin = self.file(ino.0, fh, true, false)?;
                let (bytes, info) = self.backend.read_direct(ino.0, offset, size)?;
                self.cache.check_live()?;
                self.check_binding(&info)?;
                if bytes.len() > size as usize {
                    return Err(Errno::EIO);
                }
                Ok(bytes)
            })();
            match self.observe_scope(released) {
                Ok(bytes) => reply.data(&bytes),
                Err(error) => reply.error(error),
            }
            return;
        }
        let admitted = admit_data_read(self.guard_page_fills, lock_owner, || {
            self.check_scope(Admission::OrdinaryRead)
        });
        let read = || {
            let _pin = self.file(ino.0, fh, true, false)?;
            let data = self.backend.read(ino.0, offset, size)?;
            if data.len() > size as usize {
                return Err(Errno::EIO);
            }
            Ok(data)
        };
        match admitted {
            Err(error) => reply.error(error),
            Ok(false) => match read().and_then(|data| self.release_data(data)) {
                Ok(data) => reply.data(&data),
                Err(error) => reply.error(error),
            },
            Ok(true) => {
                // A page-cache fill. The sweeper can end it early with `EIO`
                // when fills close, so the reply is shared with it.
                let slot = Arc::new(Mutex::new(Some(reply)));
                let ended = slot.clone();
                let cancel = Box::new(move || {
                    if let Some(reply) = take_reply(&ended) {
                        reply.error(Errno::EIO);
                    }
                });
                // Admitted before the backend read, so any wait for the sweeper
                // or for room comes before the final live check. Published
                // after it: the publication holds the gate until the reply is
                // sent, with no backend work in between.
                let released = fill
                    .admit_page(ino.0, offset, size, cancel)
                    .and_then(|flight| {
                        let data = self.release_data(read()?)?;
                        Ok((data, flight.publish()?))
                    });
                if let Some(reply) = take_reply(&slot) {
                    match released {
                        Ok((data, _published)) => reply.data(&data),
                        Err(error) => reply.error(error),
                    }
                }
            }
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.write", skip_all)]
    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        flags: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let result = (|| {
            self.check(req, true)?;
            if write_flags.contains(WriteFlags::FUSE_WRITE_CACHE) {
                return Err(Errno::EIO);
            }
            let _pin = self.file(ino.0, fh, false, true)?;
            reject_sync_flags(flags)?;
            self.write_data(ino.0, offset, data)
        })();
        match result {
            Ok(count) => reply.written(count),
            Err(error) => reply.error(error),
        }
    }

    fn flush(&self, req: &Request, ino: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Flush));
        empty_reply(
            reply,
            self.check(req, false)
                .and_then(|()| self.file(ino.0, fh, false, false).map(drop)),
        );
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Release));
        empty_reply(
            reply,
            self.state().and_then(|mut state| {
                state.release(ino.0, fh, false)?;
                if !state.known.get(&ino.0).is_some_and(|k| k.opens != 0) {
                    self.cache.last_close(ino.0);
                }
                Ok(())
            }),
        );
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.fsync", skip_all)]
    fn fsync(&self, req: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        empty_reply(reply, self.sync(req, ino.0, fh, false));
    }

    fn opendir(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Opendir));
        let result = (|| {
            self.check_directory_access(req, ino.0, Admission::Fresh)?;
            reject_sync_flags(flags)?;
            if Access::from_flags(flags)?.write {
                return Err(Errno::EISDIR);
            }
            let mut state = self.state()?;
            if self.backend.getattr(ino.0)?.kind != Kind::Directory {
                return Err(Errno::ENOTDIR);
            }
            state.install(&self.backend, ino.0, Use::Directory(Cursors::default()))
        })();
        match result {
            // Directory offsets belong to this handle. Even a metadata-cached
            // mount must not let the kernel replay a directory's saved listing.
            Ok(fh) => reply.opened(fh, FopenFlags::empty()),
            Err(error) => reply.error(error),
        }
    }

    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Readdir));
        let result = (|| {
            self.check_as(req, Admission::OrdinaryRead)?;
            self.listing(ino.0, fh, offset, |ino, cookie, kind, name| {
                reply.add(INodeNo(ino), cookie, kind, OsStr::from_bytes(name))
            })
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn releasedir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let _op = self.hot.as_ref().map(|hot| hot.time(Op::Releasedir));
        empty_reply(
            reply,
            self.state()
                .and_then(|mut state| state.release(ino.0, fh, true)),
        );
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.fsyncdir", skip_all)]
    fn fsyncdir(&self, req: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        empty_reply(reply, self.sync(req, ino.0, fh, true));
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.ioctl", skip_all)]
    fn ioctl(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        flags: IoctlFlags,
        cmd: u32,
        input: &[u8],
        out_size: u32,
        reply: ReplyIoctl,
    ) {
        let result = (|| {
            let uid = authorize(req.uid(), self.owner_uid)?;
            self.check_scope(Admission::Fresh).map_err(|err| {
                if cmd == crate::control::RELEASE_CHILD_V2 && err == Errno::EBUSY {
                    Errno::EAGAIN
                } else {
                    err
                }
            })?;
            if !self.dir_ioctl || ino.0 != ROOT || !flags.contains(IoctlFlags::FUSE_IOCTL_DIR) {
                return Err(Errno::ENOTTY);
            }
            let allowed = IoctlFlags::FUSE_IOCTL_DIR
                | IoctlFlags::FUSE_IOCTL_COMPAT
                | IoctlFlags::FUSE_IOCTL_32BIT
                | IoctlFlags::FUSE_IOCTL_COMPAT_X32;
            if !(flags - allowed).is_empty() {
                return Err(Errno::EINVAL);
            }
            if !matches!(
                cmd,
                crate::control::GET_INFO
                    | crate::control::FORK
                    | crate::control::APPLY
                    | crate::control::SNAPSHOT
                    | crate::control::INFO_V2
                    | crate::control::FORK_V2
                    | crate::control::SNAPSHOT_V2
                    | crate::control::RELEASE_CHILD_V2
            ) {
                return Err(Errno::ENOTTY);
            }
            if input.len() != crate::control::FRAME_SIZE
                || out_size as usize != crate::control::FRAME_SIZE
            {
                return Err(Errno::EINVAL);
            }
            let _pin = self.state()?.checked(ino.0, fh, true)?.pin.clone();
            let output = (self.control)(uid, self.writer_fence, cmd, input, out_size)?;
            if output.len() != out_size as usize {
                return Err(Errno::EIO);
            }
            Ok(output)
        })();
        match result {
            Ok(out) => reply.ioctl(0, &out),
            Err(error) => reply.error(error),
        }
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.access", skip_all)]
    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        empty_reply(
            reply,
            (|| {
                self.check_directory_access(
                    req,
                    ino.0,
                    Admission::fresh(mask.contains(AccessFlags::W_OK)),
                )?;
                let node = self.backend.getattr(ino.0)?;
                if !self.worker()
                    && mask.contains(AccessFlags::X_OK)
                    && node.kind == Kind::File(false)
                {
                    return Err(Errno::EACCES);
                }
                Ok(())
            })(),
        );
    }

    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.link", skip_all)]
    fn link(&self, req: &Request, _: INodeNo, _: INodeNo, _: &OsStr, reply: ReplyEntry) {
        reply.error(self.unsupported(req, true));
    }
    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.setxattr", skip_all)]
    fn setxattr(
        &self,
        req: &Request,
        _: INodeNo,
        _: &OsStr,
        _: &[u8],
        _: i32,
        _: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(self.unsupported(req, true));
    }
    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.getxattr", skip_all)]
    fn getxattr(&self, req: &Request, _: INodeNo, _: &OsStr, _: u32, reply: ReplyXattr) {
        reply.error(self.unsupported(req, false));
    }
    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.listxattr", skip_all)]
    fn listxattr(&self, req: &Request, _: INodeNo, _: u32, reply: ReplyXattr) {
        reply.error(self.unsupported(req, false));
    }
    #[tracing::instrument(parent = &self.session, target = "covalence_cas", name = "cas.fuse.removexattr", skip_all)]
    fn removexattr(&self, req: &Request, _: INodeNo, _: &OsStr, reply: ReplyEmpty) {
        reply.error(self.unsupported(req, true));
    }
}

/// Take a fill's reply unless the page sweep already ended the fill.
fn take_reply(slot: &Mutex<Option<ReplyData>>) -> Option<ReplyData> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Admit a file READ and report whether its reply fills the page cache.
///
/// Native Linux sets READ_LOCKOWNER on direct reads by a userspace caller.
/// The filemap path (mmap faults, readahead and splice on older kernels) omits
/// it. Such a reply puts pages in the kernel cache that a later access can read
/// without FUSE, so a guarded mount records it for the page sweep.
fn admit_data_read(
    guard_page_fills: bool,
    lock_owner: Option<LockOwner>,
    check_scope: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    check_scope()?;
    Ok(guard_page_fills && lock_owner.is_none())
}

fn check_probe_abi(
    expected: Option<fuser::Version>,
    negotiated: fuser::Version,
    directory_ioctl: bool,
) -> io::Result<()> {
    if expected.is_some_and(|abi| abi != negotiated || !directory_ioctl) {
        return Err(io::Error::from_raw_os_error(libc::EPROTO));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    #[test]
    fn metadata_release_vetoes_positive_negative_and_failed_preparations() {
        use std::cell::Cell;

        struct Witness<'a>(&'a Cell<bool>, &'a Cell<u8>);
        impl MetadataObservation for Witness<'_> {
            fn release(&mut self) -> io::Result<()> {
                self.1.set(self.1.get() + 1);
                if self.0.get() {
                    return Err(io::Error::from_raw_os_error(libc::ESTALE));
                }
                Ok(())
            }
        }

        let fs = MountFs::new(
            Arc::new(Memory::new(true)),
            |_, _, _, _, _| unreachable!(),
            42,
            42,
            1,
        );
        for prepared in [Ok(Some(7)), Ok(None), Err(Errno::ENOENT)] {
            let fault = Cell::new(false);
            let checks = Cell::new(0);
            let discarded = Cell::new(None);
            let mut witness: Option<Box<dyn MetadataObservation>> =
                Some(Box::new(Witness(&fault, &checks)));
            assert_eq!(
                fs.release_metadata(&mut witness, prepared, |_| unreachable!()),
                prepared
            );
            fault.set(true);
            assert_eq!(
                fs.release_metadata(&mut witness, prepared, |value| discarded.set(value)),
                Err(Errno::ESTALE)
            );
            assert_eq!(discarded.get(), prepared.ok().flatten());
            assert_eq!(checks.get(), 2);
        }
    }

    /// A raw FUSE peer for a session over a socket pair.
    struct Peer(std::os::unix::net::UnixDatagram, u64);

    impl Peer {
        fn call(
            &mut self,
            opcode: u32,
            ino: u64,
            body: &[u8],
        ) -> std::result::Result<Vec<u8>, i32> {
            self.1 += 1;
            let mut packet = vec![0; 40];
            let len = (40 + body.len()) as u32;
            for (at, field) in [(0, len), (4, opcode), (24, 42), (28, 42)] {
                packet[at..at + 4].copy_from_slice(&field.to_ne_bytes());
            }
            packet[8..16].copy_from_slice(&self.1.to_ne_bytes());
            packet[16..24].copy_from_slice(&ino.to_ne_bytes());
            packet.extend_from_slice(body);
            self.0.send(&packet).unwrap();
            let reply = self.recv();
            assert_eq!(wide(&reply, 8), self.1);
            match i32::from_ne_bytes(reply[4..8].try_into().unwrap()) {
                0 => Ok(reply[16..].to_vec()),
                error => Err(-error),
            }
        }

        fn recv(&self) -> Vec<u8> {
            let mut reply = vec![0; 1 << 17];
            let len = self.0.recv(&mut reply).unwrap();
            reply.truncate(len);
            reply
        }
    }

    fn wide(bytes: &[u8], at: usize) -> u64 {
        u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    fn read_in(fh: u64, size: u32, lock_owner: bool) -> [u8; 40] {
        let mut read = [0; 40];
        read[..8].copy_from_slice(&fh.to_ne_bytes());
        read[16..20].copy_from_slice(&size.to_ne_bytes());
        // Native FUSE_READ_LOCKOWNER marks caller direct I/O; a page-cache fill has none.
        read[20..24].copy_from_slice(&(u32::from(lock_owner) * 2).to_ne_bytes());
        read
    }

    /// `git init` replaces `.git/config` through `config.lock`, flips its mode
    /// and then maps it. The fault arrives as a READ without a lock owner.
    #[test]
    fn native_page_fill_after_rename_is_released_recorded_and_swept() {
        let memory = Arc::new(Memory::new(true));
        let mut fs = MountFs::new(memory.clone(), |_, _, _, _, _| unreachable!(), 42, 42, 1);
        fs.assume_native = Some(true);
        let cache = fs.cache.clone();
        let (ours, theirs) = std::os::unix::net::UnixDatagram::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let attach = cache.clone();
        let worker = std::thread::spawn(move || {
            let session = fuser::Session::from_fd(
                fs,
                theirs.into(),
                fuser::SessionACL::All,
                fuser::Config::default(),
            )?;
            attach.attach(session.notifier())?;
            session.run()
        });
        let mut peer = Peer(ours, 0);
        let mut init = [0; 64];
        for (at, word) in [(0, 7u32), (4, 38), (8, 65536)] {
            init[at..at + 4].copy_from_slice(&word.to_ne_bytes());
        }
        peer.call(26, 0, &init).unwrap();

        let bytes = b"[core]\n\trepositoryformatversion = 0\n";
        let mut create = vec![0; 16];
        create[..4].copy_from_slice(&(libc::O_RDWR | libc::O_CREAT | libc::O_EXCL).to_ne_bytes());
        create[4..8].copy_from_slice(&0o100644u32.to_ne_bytes());
        create.extend_from_slice(b"config.lock\0");
        let created = peer.call(35, 1, &create).unwrap();
        let (ino, lock_fh) = (wide(&created, 0), wide(&created, created.len() - 16));
        let mut write = read_in(lock_fh, bytes.len() as u32, false).to_vec();
        write[20..24].fill(0);
        write.extend_from_slice(bytes);
        peer.call(16, ino, &write).unwrap();
        let mut release = [0; 24];
        release[..8].copy_from_slice(&lock_fh.to_ne_bytes());
        peer.call(18, ino, &release).unwrap();
        let mut rename = 1u64.to_ne_bytes().to_vec();
        rename.extend_from_slice(b"config.lock\0config\0");
        peer.call(12, 1, &rename).unwrap();
        assert_eq!(wide(&peer.call(1, 1, b"config\0").unwrap(), 0), ino);
        let mut chmod = [0; 88];
        chmod[..4].copy_from_slice(&1u32.to_ne_bytes());
        for mode in [0o100744u32, 0o100644] {
            chmod[68..72].copy_from_slice(&mode.to_ne_bytes());
            peer.call(4, ino, &chmod).unwrap();
        }
        let fh = wide(&peer.call(14, ino, &[0; 8]).unwrap(), 0);
        assert_eq!(
            wide(&peer.call(3, ino, &[0; 16]).unwrap(), 16 + 8),
            bytes.len() as u64
        );

        // The fault's READ is answered with every byte, not refused.
        cache.arm_pages();
        assert_eq!(
            peer.call(15, ino, &read_in(fh, 4096, false)).unwrap(),
            bytes
        );
        assert_eq!(peer.call(15, ino, &read_in(fh, 4096, true)).unwrap(), bytes);
        assert_eq!(cache.sweep_pages().unwrap(), 1);
        let notice = peer.recv();
        // FUSE_NOTIFY_INVAL_INODE for the filled range of the inode.
        assert_eq!(
            (wide(&notice, 8), &notice[4..8]),
            (0, &2i32.to_ne_bytes()[..])
        );
        assert_eq!(
            (wide(&notice, 16), wide(&notice, 24), wide(&notice, 32)),
            (ino, 0, 4096)
        );
        assert_eq!(cache.sweep_pages().unwrap(), 0);

        // A fill that waits for a record slot is checked live after the wait:
        // released when the grant holds, refused when it changed meanwhile.
        for revoke in [false, true] {
            let fill = cache.fill().unwrap();
            let full: Vec<_> = (0..kernel::PAGE_INODES as u64)
                .map(|i| {
                    fill.admit_page(1 << 40 | i, 0, 4096, Box::new(|| ()))
                        .unwrap()
                })
                .collect();
            let waiting = std::thread::spawn(move || {
                let reply = peer.call(15, ino, &read_in(fh, 4096, false));
                (peer, reply)
            });
            std::thread::sleep(Duration::from_millis(30));
            assert!(!waiting.is_finished());
            memory.set_authorized(!revoke);
            drop(full);
            let reply;
            (peer, reply) = waiting.join().unwrap();
            assert_eq!(
                reply,
                if revoke {
                    Err(libc::EACCES)
                } else {
                    Ok(bytes.to_vec())
                }
            );
            assert_eq!(cache.sweep_pages().unwrap(), usize::from(!revoke));
            if !revoke {
                peer.recv();
            }
        }

        memory.set_authorized(false);
        for marked in [false, true] {
            assert_eq!(
                peer.call(15, ino, &read_in(fh, 4096, marked)),
                Err(libc::EACCES)
            );
        }
        assert_eq!(cache.sweep_pages().unwrap(), 0);
        memory.set_authorized(true);
        peer.call(38, 0, &[]).unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn native_read_admission_matches_revocation_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../prototypes/cas-provider-laws/vectors/revocation-delivery.json"
        ))
        .unwrap();
        for row in vectors["native_read"].as_array().unwrap() {
            let strict = row["strict"].as_bool().unwrap();
            let owner = row["lock_owner"].as_bool().unwrap().then_some(LockOwner(0));
            let live = row["live"].as_bool().unwrap();
            let result = admit_data_read(strict, owner, || {
                if live { Ok(()) } else { Err(Errno::EACCES) }
            });
            assert_eq!(
                result,
                match row["errno"].as_i64().unwrap() {
                    0 => Ok(row["fill"].as_bool().unwrap()),
                    errno => Err(Errno::from_i32(errno as i32)),
                },
                "{row}"
            );
        }
    }

    #[test]
    fn prepared_data_requires_live_grant_despite_admission() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../prototypes/cas-provider-laws/vectors/revocation-delivery.json"
        ))
        .unwrap();
        for row in vectors["release"].as_array().unwrap() {
            // This fixture keeps the original pin. Identity changes are tested separately.
            if !row["identity_matches"].as_bool().unwrap() {
                continue;
            }
            let backend = Arc::new(Memory::new(true));
            let mut fs = MountFs::new(backend.clone(), |_, _, _, _, _| unreachable!(), 42, 42, 1);
            fs.binding = Some(backend.info().unwrap());
            let admission = admit_data_read(false, None, || {
                if row["admitted"].as_bool().unwrap() {
                    Ok(())
                } else {
                    Err(Errno::EACCES)
                }
            });
            let result = admission.and_then(|_| {
                let prepared = vec![1];
                backend.set_authorized(row["live"].as_bool().unwrap());
                fs.release_data(prepared)
            });
            assert_eq!(
                result,
                match row["errno"].as_i64().unwrap() {
                    0 => Ok(vec![1]),
                    errno => Err(Errno::from_i32(errno as i32)),
                },
                "{row}",
            );
        }
    }

    #[test]
    fn native_cache_guard_matches_revocation_vectors() {
        use crate::backend::KernelCache;

        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../prototypes/cas-provider-laws/vectors/revocation-delivery.json"
        ))
        .unwrap();
        for row in vectors["cache_guard"].as_array().unwrap() {
            let policy = if row["cache_off"].as_bool().unwrap() {
                KernelCache::Off
            } else if row["writable"].as_bool().unwrap() {
                KernelCache::Workspace(Duration::from_millis(250))
            } else {
                KernelCache::Immutable
            };
            let cache = kernel::Cache::new(policy);
            assert_eq!(
                cache.guards_page_fills(
                    row["revocable"].as_bool().unwrap(),
                    row["native"].as_bool().unwrap(),
                ),
                row["strict"].as_bool().unwrap(),
                "{row}",
            );
        }
    }

    #[test]
    fn admitted_probe_checks_the_live_init() {
        use fuser::Version;

        let expected = Version(7, 38);
        assert!(check_probe_abi(Some(expected), expected, true).is_ok());
        assert!(check_probe_abi(None, Version(7, 31), false).is_ok());

        for (negotiated, directory_ioctl) in [
            (expected, false),
            (Version(7, 31), true),
            (Version(7, 39), true),
            (Version(8, 38), true),
        ] {
            let error = check_probe_abi(Some(expected), negotiated, directory_ioctl).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPROTO));
        }
    }

    #[test]
    fn ordinary_native_write_does_not_force_a_file_sync() {
        let backend = Arc::new(Memory::new(true));
        let ino = backend
            .create(ROOT, b"file", Kind::File(false), None, None)
            .unwrap()
            .ino;
        let fs = MountFs::new(backend.clone(), |_, _, _, _, _| unreachable!(), 42, 42, 1);
        fs.native_write_flags.store(true, Ordering::Relaxed);
        assert_eq!(fs.write_data(ino, 0, b"a"), Ok(1));
        assert_eq!(backend.last_sync(), None);
        backend.forget(ino, 1);
    }

    #[test]
    fn an_old_name_proves_neither_a_move_nor_detachment() {
        let backend = Arc::new(Memory::new(true));
        let fs = MountFs::new(backend.clone(), |_, _, _, _, _| unreachable!(), 42, 42, 1);
        let node = backend
            .create(ROOT, b"old", Kind::Directory, None, None)
            .unwrap();
        let mut state = fs.state().unwrap();
        state.remember(ROOT, OsStr::new("old"), node).unwrap();
        assert_eq!(fs.verify_edge(&state, node.ino), Ok(Some(ROOT)));
        backend.set_authorized(false);
        assert_eq!(fs.verify_edge(&state, node.ino), Err(Errno::EACCES));
        backend.set_authorized(true);
        backend.rename(ROOT, b"old", ROOT, b"new", false).unwrap();
        assert_eq!(fs.verify_edge(&state, node.ino), Err(Errno::EOPNOTSUPP));
        let replacement = backend
            .create(ROOT, b"old", Kind::Directory, None, None)
            .unwrap();
        assert_eq!(fs.verify_edge(&state, node.ino), Err(Errno::EOPNOTSUPP));
        backend.unlink(ROOT, b"old", true).unwrap();
        backend.forget(replacement.ino, 1);
        assert!(backend.getattr(replacement.ino).is_err());
        backend.unlink(ROOT, b"new", true).unwrap();
        assert_eq!(fs.verify_edge(&state, node.ino), Err(Errno::EOPNOTSUPP));
        drop(state);
        drop(fs);
        assert!(backend.getattr(node.ino).is_err());
    }

    #[test]
    fn a_live_backend_cannot_change_the_mount_identity_or_upgrade_its_grant() {
        let backend = Arc::new(Memory::new(true));
        let bound = backend.info().unwrap();
        let mut fs = MountFs::new(backend, |_, _, _, _, _| unreachable!(), 42, 42, 1);
        for changed in [
            Info {
                workspace_id: bound.workspace_id + 1,
                ..bound
            },
            Info {
                origin: Memory::fixture(true).info().unwrap().origin,
                ..bound
            },
            Info {
                profile: SOURCE_PROFILE,
                ..bound
            },
        ] {
            fs.binding = Some(changed);
            assert_eq!(fs.check_scope(Admission::OrdinaryRead), Err(Errno::ESTALE));
        }
        fs.binding = Some(Info {
            writable: false,
            ..bound
        });
        assert_eq!(fs.check_scope(Admission::Write), Err(Errno::EROFS));
        assert_eq!(fs.check_scope(Admission::OrdinaryRead), Ok(()));
    }
}
