//! A volatile filesystem for exercising mount callbacks without a journal.

use std::collections::BTreeMap;
use std::io::{Error, Result};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use covalence_lib_cid::{Blake3, Cid32};

use crate::backend::{
    Backend, ControlError, Info, Inode, Kind, MEMORY_PROFILE, Node, Outcome, Snapshot, WorkspaceId,
};

const ROOT: Inode = 1;
static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(1);
const MAX_FILE: u64 = 16 * 1024 * 1024;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EACCES: i32 = 13;
const EEXIST: i32 = 17;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const EINVAL: i32 = 22;
const EFBIG: i32 = 27;
const ENOSPC: i32 = 28;
const EROFS: i32 = 30;
const ENAMETOOLONG: i32 = 36;
const ENOTEMPTY: i32 = 39;
const ELOOP: i32 = 40;
const EOPNOTSUPP: i32 = 95;

fn err(code: i32) -> Error {
    Error::from_raw_os_error(code)
}

fn validate_name(name: &[u8]) -> Result<()> {
    if name.len() > 255 {
        Err(err(ENAMETOOLONG))
    } else if matches!(name, b"" | b"." | b"..") || name.contains(&0) || name.contains(&b'/') {
        Err(err(EINVAL))
    } else {
        Ok(())
    }
}

enum Contents {
    Directory(BTreeMap<Vec<u8>, Inode>),
    File { bytes: Vec<u8>, executable: bool },
    Symlink(Vec<u8>),
}

struct Entry {
    listing_version: u64,
    parent: Option<Inode>,
    lookups: u64,
    opens: usize,
    contents: Contents,
}

impl Entry {
    fn attrs(&self, ino: Inode) -> Node {
        let (kind, size) = match &self.contents {
            Contents::Directory(_) => (Kind::Directory, 0),
            Contents::File { bytes, executable } => (Kind::File(*executable), bytes.len()),
            Contents::Symlink(target) => (Kind::Symlink, target.len()),
        };
        Node {
            mode: None,
            ino,
            generation: 1,
            kind,
            size: size as u64,
            atime: std::time::UNIX_EPOCH,
            mtime: std::time::UNIX_EPOCH,
            ctime: std::time::UNIX_EPOCH,
        }
    }

    fn dir(&self) -> Result<&BTreeMap<Vec<u8>, Inode>> {
        match &self.contents {
            Contents::Directory(children) => Ok(children),
            _ => Err(err(ENOTDIR)),
        }
    }

    fn check_removal(&self, directory: bool) -> Result<()> {
        match (&self.contents, directory) {
            (Contents::Directory(_), false) => Err(err(EISDIR)),
            (Contents::Directory(children), true) if !children.is_empty() => Err(err(ENOTEMPTY)),
            (Contents::Directory(_), true) => Ok(()),
            (_, true) => Err(err(ENOTDIR)),
            (_, false) => Ok(()),
        }
    }
}

struct State {
    workspace_id: WorkspaceId,
    origin: Cid32,
    revision: u64,
    next_inode: Inode,
    writable: bool,
    authorized: bool,
    full: bool,
    last_sync: Option<(Inode, bool, u64)>,
    entries: BTreeMap<Inode, Entry>,
}

impl State {
    fn entry(&self, ino: Inode) -> Result<&Entry> {
        self.entries.get(&ino).ok_or_else(|| err(ENOENT))
    }

    fn child(&self, parent: Inode, name: &[u8]) -> Result<Inode> {
        validate_name(name)?;
        self.entry(parent)?
            .dir()?
            .get(name)
            .copied()
            .ok_or_else(|| err(ENOENT))
    }

    fn edit(&self) -> Result<u64> {
        if !self.writable {
            return Err(err(EROFS));
        }
        if self.full {
            return Err(err(ENOSPC));
        }
        self.revision.checked_add(1).ok_or_else(|| err(ENOSPC))
    }

    fn live_dir(&self, ino: Inode) -> Result<&BTreeMap<Vec<u8>, Inode>> {
        let entry = self.entry(ino)?;
        let children = entry.dir()?;
        if ino != ROOT && entry.parent.is_none() {
            return Err(err(ENOENT));
        }
        Ok(children)
    }

    fn checked_dir_mut(&mut self, ino: Inode) -> &mut BTreeMap<Vec<u8>, Inode> {
        let entry = self.entries.get_mut(&ino).expect("checked inode");
        entry.listing_version = self.revision + 1; // already checked by edit()
        match &mut entry.contents {
            Contents::Directory(children) => children,
            _ => unreachable!("checked directory"),
        }
    }

    fn detach(&mut self, ino: Inode) {
        let entry = self.entries.get_mut(&ino).expect("linked inode");
        entry.parent = None;
        self.reap(ino);
    }

    fn reap(&mut self, ino: Inode) {
        if ino != ROOT
            && self.entries.get(&ino).is_some_and(|entry| {
                entry.parent.is_none() && entry.opens == 0 && entry.lookups == 0
            })
        {
            self.entries.remove(&ino);
        }
    }
}

/// In-memory mount demonstrator with a configurable read-only or writable namespace.
///
/// Files are limited to 16 MiB. Origin identifiers label built-in fixtures;
/// they are not portable tree roots. Sync calls record observations but do
/// not persist data. Snapshot requests never produce a receipt.
pub struct Memory {
    state: Mutex<State>,
    delay: Mutex<Option<ReadDelay>>,
}

/// The time a file read waits, by inode and offset.
type ReadDelay = std::sync::Arc<dyn Fn(Inode, u64) -> std::time::Duration + Send + Sync>;

impl Memory {
    /// Construct an empty filesystem with its root at inode 1.
    pub fn new(writable: bool) -> Self {
        let root = Entry {
            listing_version: 0,
            parent: None,
            lookups: 0,
            opens: 0,
            contents: Contents::Directory(BTreeMap::new()),
        };
        Self {
            state: Mutex::new(State {
                workspace_id: if writable {
                    NEXT_WORKSPACE
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                        .expect("workspace IDs exhausted")
                        .into()
                } else {
                    0
                },
                origin: Blake3::of(b"covalence mount memory demonstrator: empty v1").into(),
                revision: 0,
                next_inode: ROOT + 1,
                writable,
                authorized: true,
                full: false,
                last_sync: None,
                entries: BTreeMap::from([(ROOT, root)]),
            }),
            delay: Mutex::new(None),
        }
    }

    /// Construct a sample tree with `nested/empty`, `run`, `link`, `large` and a byte name `ff` (hex).
    ///
    /// `run` is executable, `link` points to it, and `large` spans two MiB plus one byte.
    pub fn fixture(writable: bool) -> Self {
        let mut memory = Self::new(true);
        let nested = memory
            .create(ROOT, b"nested", Kind::Directory, None, None)
            .unwrap();
        memory
            .create(nested.ino, b"empty", Kind::Directory, None, None)
            .unwrap();
        let run = memory
            .create(ROOT, b"run", Kind::File(true), None, None)
            .unwrap();
        memory.write(run.ino, 0, b"#!/bin/sh\nexit 0\n").unwrap();
        memory
            .create(ROOT, b"link", Kind::Symlink, Some(b"run"), None)
            .unwrap();
        memory
            .create(ROOT, b"\xff", Kind::File(false), None, None)
            .unwrap();
        let large = memory
            .create(ROOT, b"large", Kind::File(false), None, None)
            .unwrap();
        memory
            .write(large.ino, 0, &vec![0x5a; 2 * 1024 * 1024 + 1])
            .unwrap();
        let state = memory.state.get_mut().unwrap();
        state.writable = writable;
        if !writable {
            state.workspace_id = 0;
        }
        for entry in state.entries.values_mut() {
            entry.lookups = 0;
            entry.listing_version = 0;
        }
        state.revision = 0;
        state.origin = Blake3::of(b"covalence mount memory demonstrator: fixture v1").into();
        memory
    }

    /// Allow or deny all subsequent operations except releasing references.
    pub fn set_authorized(&self, authorized: bool) {
        self.state.lock().unwrap().authorized = authorized;
    }

    /// Simulate lack of space on edits and syncs until disabled.
    pub fn set_full(&self, full: bool) {
        self.state.lock().unwrap().full = full;
    }

    /// Make each file read wait for the time `delay` gives for its inode and
    /// offset first, like a remote backend. The wait holds no lock.
    pub fn set_read_delay(
        &self,
        delay: impl Fn(Inode, u64) -> std::time::Duration + Send + Sync + 'static,
    ) {
        *self.delay.lock().unwrap() = Some(std::sync::Arc::new(delay));
    }

    /// Return the last successful test sync as `(inode, is_directory, revision)`.
    pub fn last_sync(&self) -> Option<(Inode, bool, u64)> {
        self.state.lock().unwrap().last_sync
    }

    fn access(&self) -> Result<MutexGuard<'_, State>> {
        let state = self.state.lock().map_err(|_| err(EIO))?;
        if !state.authorized {
            return Err(err(EACCES));
        }
        Ok(state)
    }
}

fn resize(bytes: &mut Vec<u8>, size: u64) -> Result<()> {
    if size > MAX_FILE {
        return Err(err(EFBIG));
    }
    let size = size as usize;
    bytes
        .try_reserve(size.saturating_sub(bytes.len()))
        .map_err(|_| err(ENOSPC))?;
    bytes.resize(size, 0);
    Ok(())
}

impl Backend for Memory {
    fn authorize_handoff(&self) -> Result<()> {
        self.access().map(drop)
    }

    fn info(&self) -> Result<Info> {
        let state = self.access()?;
        Ok(Info {
            workspace_id: state.workspace_id,
            profile: MEMORY_PROFILE,
            origin: state.origin,
            revision: state.revision,
            writable: state.writable,
        })
    }

    fn lookup(&self, parent: Inode, name: &[u8]) -> Result<Node> {
        let mut state = self.access()?;
        let ino = state.child(parent, name)?;
        let entry = state.entries.get_mut(&ino).expect("linked inode");
        entry.lookups = entry.lookups.checked_add(1).ok_or_else(|| err(ENOSPC))?;
        Ok(entry.attrs(ino))
    }

    fn forget(&self, ino: Inode, nlookup: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.entries.get_mut(&ino) {
            entry.lookups = entry.lookups.saturating_sub(nlookup);
            state.reap(ino);
        }
    }

    fn getattr(&self, ino: Inode) -> Result<Node> {
        Ok(self.access()?.entry(ino)?.attrs(ino))
    }

    fn parent(&self, ino: Inode) -> Result<Option<Inode>> {
        let state = self.access()?;
        let entry = state.entry(ino)?;
        Ok(if ino == ROOT {
            Some(ROOT)
        } else {
            entry.parent
        })
    }

    fn directory_link_count(&self, ino: Inode) -> Result<u32> {
        let state = self.access()?;
        let entry = state.entry(ino)?;
        let children = entry.dir()?;
        if ino != ROOT && entry.parent.is_none() {
            return Ok(0);
        }
        let subdirectories = children
            .values()
            .filter(|child| matches!(state.entries[child].contents, Contents::Directory(_)))
            .count();
        u32::try_from(subdirectories)
            .ok()
            .and_then(|count| count.checked_add(2))
            .ok_or_else(|| err(libc::EOVERFLOW))
    }

    fn readdir(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Node)>> {
        Ok(self.directory_page(ino, after, limit, None)?.entries)
    }

    fn directory_page(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<u64>,
    ) -> Result<crate::backend::DirectoryPage> {
        let state = self.access()?;
        let entry = state.entry(ino)?;
        let version = entry.listing_version;
        if expected.is_some_and(|v| v != version) {
            return Err(err(libc::ESTALE));
        }
        let entries = entry
            .dir()?
            .range::<[u8], _>((after.map_or(Unbounded, Excluded), Unbounded))
            .take(limit)
            .map(|(name, &child)| Ok((name.clone(), state.entry(child)?.attrs(child))))
            .collect::<Result<_>>()?;
        Ok(crate::backend::DirectoryPage {
            version: Some(version),
            entries,
        })
    }

    fn open(&self, ino: Inode, write: bool) -> Result<()> {
        let mut state = self.access()?;
        if write && !state.writable {
            return Err(err(EROFS));
        }
        let entry = state.entries.get_mut(&ino).ok_or_else(|| err(ENOENT))?;
        match entry.contents {
            Contents::Directory(_) if write => return Err(err(EISDIR)),
            Contents::Symlink(_) if write => return Err(err(ELOOP)),
            _ => (),
        }
        entry.opens = entry.opens.checked_add(1).ok_or_else(|| err(ENOSPC))?;
        Ok(())
    }

    fn close(&self, ino: Inode) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.entries.get_mut(&ino) {
            entry.opens = entry.opens.saturating_sub(1);
            state.reap(ino);
        }
    }

    fn read(&self, ino: Inode, offset: u64, size: u32) -> Result<Vec<u8>> {
        let delay = self.delay.lock().unwrap().clone();
        if let Some(delay) = delay {
            std::thread::sleep(delay(ino, offset));
        }
        match &self.access()?.entry(ino)?.contents {
            Contents::File { bytes, .. } => {
                let start = offset.min(bytes.len() as u64) as usize;
                let end = start.saturating_add(size as usize).min(bytes.len());
                Ok(bytes[start..end].to_vec())
            }
            Contents::Directory(_) => Err(err(EISDIR)),
            Contents::Symlink(_) => Err(err(EINVAL)),
        }
    }

    fn readlink(&self, ino: Inode) -> Result<Vec<u8>> {
        match &self.access()?.entry(ino)?.contents {
            Contents::Symlink(target) => Ok(target.clone()),
            _ => Err(err(EINVAL)),
        }
    }

    fn create(
        &self,
        parent: Inode,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
    ) -> Result<Node> {
        let mut state = self.access()?;
        let revision = state.edit()?;
        validate_name(name)?;
        if state.live_dir(parent)?.contains_key(name) {
            return Err(err(EEXIST));
        }
        if open.is_some() && !matches!(kind, Kind::File(_)) {
            return Err(err(EINVAL));
        }
        let contents = match (kind, target) {
            (Kind::Directory, None) => Contents::Directory(BTreeMap::new()),
            (Kind::File(executable), None) => Contents::File {
                bytes: Vec::new(),
                executable,
            },
            (Kind::Symlink, Some(target)) if target.len() >= 4096 => return Err(err(ENAMETOOLONG)),
            (Kind::Symlink, Some(target)) if !target.is_empty() && !target.contains(&0) => {
                Contents::Symlink(target.to_vec())
            }
            _ => return Err(err(EINVAL)),
        };
        let ino = state.next_inode;
        state.next_inode = ino.checked_add(1).ok_or_else(|| err(ENOSPC))?;
        let entry = Entry {
            listing_version: 0,
            parent: Some(parent),
            lookups: 1,
            opens: usize::from(open.is_some()),
            contents,
        };
        let node = entry.attrs(ino);
        state.entries.insert(ino, entry);
        state.checked_dir_mut(parent).insert(name.to_vec(), ino);
        state.revision = revision;
        Ok(node)
    }

    fn write(&self, ino: Inode, offset: u64, data: &[u8]) -> Result<u32> {
        let mut state = self.access()?;
        let revision = state.edit()?;
        let entry = state.entries.get_mut(&ino).ok_or_else(|| err(ENOENT))?;
        let bytes = match &mut entry.contents {
            Contents::File { bytes, .. } => bytes,
            Contents::Directory(_) => return Err(err(EISDIR)),
            Contents::Symlink(_) => return Err(err(EINVAL)),
        };
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| err(EFBIG))?;
        if end > bytes.len() as u64 {
            resize(bytes, end)?;
        }
        bytes[offset as usize..end as usize].copy_from_slice(data);
        state.revision = revision;
        Ok(data.len() as u32)
    }

    fn setattr(&self, ino: Inode, size: Option<u64>, executable: Option<bool>) -> Result<Node> {
        let mut state = self.access()?;
        let revision = state.edit()?;
        let entry = state.entries.get_mut(&ino).ok_or_else(|| err(ENOENT))?;
        if size.is_none() && executable.is_none() {
            return Ok(entry.attrs(ino));
        }
        match &mut entry.contents {
            Contents::File {
                bytes,
                executable: mode,
            } => {
                if let Some(size) = size {
                    resize(bytes, size)?;
                }
                if let Some(executable) = executable {
                    *mode = executable;
                }
            }
            Contents::Directory(_) if size.is_some() => return Err(err(EISDIR)),
            _ => return Err(err(EOPNOTSUPP)),
        }
        let node = entry.attrs(ino);
        state.revision = revision;
        Ok(node)
    }

    fn rename(
        &self,
        parent: Inode,
        name: &[u8],
        dest: Inode,
        new_name: &[u8],
        no_replace: bool,
    ) -> Result<()> {
        let mut state = self.access()?;
        let revision = state.edit()?;
        let ino = state.child(parent, name)?;
        validate_name(new_name)?;
        let replaced = state.live_dir(dest)?.get(new_name).copied();
        if no_replace && replaced.is_some() {
            return Err(err(EEXIST));
        }
        if replaced == Some(ino) {
            return Ok(());
        }
        let is_dir = matches!(state.entry(ino)?.contents, Contents::Directory(_));
        if is_dir {
            let mut ancestor = Some(dest);
            while let Some(current) = ancestor {
                if current == ino {
                    return Err(err(EINVAL));
                }
                ancestor = state.entry(current)?.parent;
            }
        }
        if let Some(old) = replaced {
            state.entry(old)?.check_removal(is_dir)?;
            state.detach(old);
        }
        state.checked_dir_mut(parent).remove(name);
        state.checked_dir_mut(dest).insert(new_name.to_vec(), ino);
        state.entries.get_mut(&ino).expect("linked inode").parent = Some(dest);
        state.revision = revision;
        Ok(())
    }

    fn unlink(&self, parent: Inode, name: &[u8], directory: bool) -> Result<()> {
        let mut state = self.access()?;
        let revision = state.edit()?;
        let ino = state.child(parent, name)?;
        state.entry(ino)?.check_removal(directory)?;
        state.checked_dir_mut(parent).remove(name);
        state.detach(ino);
        state.revision = revision;
        Ok(())
    }

    fn fsync(&self, ino: Inode, directory: bool) -> Result<()> {
        let mut state = self.access()?;
        match (&state.entry(ino)?.contents, directory) {
            (Contents::Directory(_), false) => return Err(err(EISDIR)),
            (Contents::File { .. } | Contents::Symlink(_), true) => return Err(err(ENOTDIR)),
            (Contents::Symlink(_), false) => return Err(err(EINVAL)),
            _ => (),
        }
        if state.full {
            return Err(err(ENOSPC));
        }
        state.last_sync = Some((ino, directory, state.revision));
        Ok(())
    }

    fn snapshot(&self, _request: Snapshot) -> std::result::Result<Outcome, ControlError> {
        let _state = self.access()?;
        Err(ControlError::Unsupported)
    }
}
