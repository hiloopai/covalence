//! Immutable mounts of Covalence filesystem trees.
//!
//! Directory entries and file indexes are read by `covalence-cas-vfs`; there
//! is no mount-specific encoding. The tree reader caches decoding, never
//! authorization. Even a cached block must pass the scoped
//! [`View::get`] check; an unchecked or provider-vouched reply is not enough.

use std::error::Error as StdError;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};

use covalence_cas_checked::{Error as CheckedError, RangeLimits, View};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Op, Put, ready};
use covalence_cas_vfs::{Content, Entry, InodeMetadata, Path, Profile, Tree, file};
use covalence_lib_cid::{Bdasl, Cid, Cid32, Fact, Format};
use covalence_lib_data::{ArrayVec, Bytes};

use crate::backend::{
    Apply, Backend, ControlError, Info, Inode, Kind, Node, Outcome, SOURCE_PROFILE, Snapshot,
    TIMESTAMP_32K_PROFILE, TIMESTAMP_PROFILE, WORKER_PROFILE,
};

mod inodes;
use inodes::Inodes;

type ReadPath = ArrayVec<Cid32, 8>;

// The ordered checks that established these attributes in the pinned tree.
// An extent, if present, is last. The record carries no authority.
struct Resolved {
    reads: ReadPath,
    attributes: (Kind, u64),
    directory: Option<Cid<Bdasl>>,
}

struct Source {
    view: Arc<View>,
    max_block_bytes: usize,
    max_record_bytes: usize,
}

impl Get for Source {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, Error> {
        Ok(self
            .get_fact_unchecked(key)?
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid32) -> Result<Option<Fact<Cid32>>, Error> {
        let limit = if key.format() == Format::DRISL_BLAKE3 {
            self.max_record_bytes
        } else {
            self.max_block_bytes
        };
        self.view.get(*key, limit).map_err(|error| Error::Io {
            source: checked_error(error),
        })
    }
}

impl AsyncGet for Source {
    fn aget_unchecked<'a>(&'a self, _: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(Err(Op::Get.unsupported()))
    }
}

impl Put for Source {
    fn put(&self, _: Bytes) -> Result<Cid32, Error> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncPut for Source {
    fn aput(&self, _: Bytes) -> CasFuture<'_, Cid32> {
        ready(Err(Op::Put.unsupported()))
    }
}

impl Cas for Source {}

fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

fn checked_error(error: CheckedError) -> io::Error {
    match error {
        CheckedError::Denied => errno(libc::EACCES),
        CheckedError::Overloaded => errno(libc::EAGAIN),
        CheckedError::Io { source } => source,
        _ => io::Error::other(error),
    }
}

fn read_error(error: impl StdError + 'static) -> io::Error {
    let mut cause: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(source) = cause {
        if let Some(error) = source.downcast_ref::<io::Error>()
            && let Some(code @ (libc::EACCES | libc::EAGAIN | libc::ENOMEM | libc::ENOSPC)) =
                error.raw_os_error()
        {
            return errno(code);
        }
        cause = source.source();
    }
    errno(libc::EIO)
}

fn node((ino, generation): (Inode, u64), (kind, size): (Kind, u64)) -> Node {
    Node {
        mode: None,
        ino,
        generation,
        kind,
        size,
        atime: std::time::UNIX_EPOCH,
        mtime: std::time::UNIX_EPOCH,
        ctime: std::time::UNIX_EPOCH,
    }
}

fn profile_id(profile: Profile) -> io::Result<&'static str> {
    match profile {
        Profile::CANDIDATE => Ok(SOURCE_PROFILE),
        Profile::TIMESTAMPS => Ok(TIMESTAMP_PROFILE),
        Profile::TIMESTAMPS_32K => Ok(TIMESTAMP_32K_PROFILE),
        Profile::WORKER => Ok(WORKER_PROFILE),
        _ => Err(errno(libc::EINVAL)),
    }
}

/// Resource policy for an online immutable mount.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Inode slots, including the permanently pinned root.
    pub inode_slots: usize,
    /// Bytes of encoded paths retained by the inode table.
    pub inode_path_bytes: usize,
    /// Bytes delivered per FUSE read.
    pub read_bytes: usize,
    /// Maximum bytes of encoded input for one metadata node.
    pub record_bytes: usize,
    /// Maximum range proof bytes, including the returned data.
    pub proof_bytes: usize,
}

/// A pinned, immutable tree read through a scoped block provider.
pub struct ReadOnly {
    tree: Tree,
    profile_id: &'static str,
    root_reads: OnceLock<ReadPath>,
    local_grant: bool,
    ranges: Option<(Arc<View>, Limits)>,
    inodes: Mutex<Inodes>,
}

impl ReadOnly {
    /// Mount `root` under [`Profile::CANDIDATE`], checking its directory before use.
    ///
    /// This does not walk the tree or read file payloads. Equal content at
    /// different paths has distinct inode identities while referenced. The root
    /// is permanent; other numbers can be reused with a new generation after
    /// the last lookup and open references are released.
    /// Every block goes through [`View::get`] with `max_block_bytes`, including
    /// index nodes and raw file chunks. A provider miss cannot prove path absence.
    /// This mount has at most 1,048,576 inode slots and retains at most 128 MiB
    /// of encoded path keys. New identities return `ENOSPC` at either limit.
    /// The decoder retains up to 4,096 nodes weighing at most 16 MiB by encoded
    /// size, 4,096 directory validation markers, and 4,096 file or directory
    /// lookups of at most four blocks each. These are not RSS limits.
    /// Live inodes can also retain resolved attributes and up to eight backing
    /// CIDs. Records share a 12 MiB budget, excluding slot pointers and allocator
    /// overhead. Each use rechecks the backing blocks in order.
    /// Plain directory listings do not acquire identities or lookup references.
    pub fn new(root: Cid32, view: View, max_block_bytes: usize) -> io::Result<Self> {
        Self::new_with_profile(root, Profile::CANDIDATE, view, max_block_bytes)
    }

    /// Mount a checked candidate, timestamp, 32 KiB timestamp, or worker tree.
    ///
    /// Timestamp profiles read inode metadata through the checked tree on
    /// each attribute request. Only the worker profile carries exact modes.
    /// Returns `EINVAL` for other profiles or an incompatible root CID.
    pub fn new_with_profile(
        root: Cid32,
        profile: Profile,
        view: View,
        max_block_bytes: usize,
    ) -> io::Result<Self> {
        Self::open(root, profile, view, max_block_bytes, None)
    }

    /// Open an online mount with bounded inode metadata, read buffers, and authenticated range reads.
    /// Whole chunks use checked facts. A partial chunk requires a verified proof.
    pub fn online(
        root: Cid32,
        view: View,
        max_block_bytes: usize,
        limits: Limits,
    ) -> io::Result<Self> {
        if limits.inode_slots == 0
            || limits.read_bytes == 0
            || limits.proof_bytes == 0
            || limits.record_bytes == 0
        {
            return Err(errno(libc::EINVAL));
        }
        Self::open(
            root,
            Profile::CANDIDATE,
            view,
            max_block_bytes,
            Some(limits),
        )
    }

    fn open(
        root: Cid32,
        profile: Profile,
        view: View,
        max_block_bytes: usize,
        limits: Option<Limits>,
    ) -> io::Result<Self> {
        if root.format() != Format::DRISL_BLAKE3 {
            return Err(errno(libc::EINVAL));
        }
        let view = Arc::new(view);
        let source = Source {
            view: view.clone(),
            max_block_bytes,
            max_record_bytes: limits
                .map_or(max_block_bytes, |l| l.record_bytes.min(max_block_bytes)),
        }
        .into_dyn();
        let mount = Self {
            tree: Tree::open_read_through(
                source,
                profile,
                root.cast().map_err(|_| errno(libc::EINVAL))?,
            ),
            profile_id: profile_id(profile)?,
            root_reads: OnceLock::new(),
            local_grant: false,
            ranges: limits.map(|limits| (view, limits)),
            inodes: Mutex::new(Inodes::new(
                limits.map_or(1 << 20, |l| l.inode_slots),
                limits.map_or(128 << 20, |l| l.inode_path_bytes),
            )),
        };
        mount.check_root()?;
        Ok(mount)
    }

    /// Pin an immutable tree under a local grant that cannot be revoked during this mount.
    ///
    /// This offline capability reads only the supplied SQLite block store.
    /// Do not issue it for a grant that may be revoked during the mount.
    #[cfg(feature = "local-basis")]
    pub fn local_basis(
        root: covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>,
        source: std::sync::Arc<covalence_cas_sqlite::SqliteCas>,
    ) -> io::Result<Self> {
        let mount = Self {
            tree: Tree::open_read_through(source, Profile::CANDIDATE, root),
            profile_id: SOURCE_PROFILE,
            root_reads: OnceLock::new(),
            ranges: None,
            inodes: Mutex::new(Inodes::new(1 << 20, 128 << 20)),
            local_grant: true,
        };
        mount.check_root()?;
        Ok(mount)
    }

    fn read_online(
        &self,
        view: &View,
        limits: Limits,
        content: Content,
        offset: u64,
        size: u32,
    ) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        out.try_reserve_exact(u64::from(size).min(content.size - offset) as usize)
            .map_err(|_| errno(libc::ENOMEM))?;
        file::locate(
            self.tree.cas().as_ref(),
            self.tree.profile(),
            content,
            offset,
            size.into(),
            &mut |extent| {
                let error = |cause| covalence_cas_trait::Error::Io { source: cause };
                let key = extent.chunk.into();
                if extent.range.start == 0 && extent.range.end == extent.chunk_len {
                    let fact = self
                        .tree
                        .cas()
                        .get_fact(&key)?
                        .ok_or_else(|| error(errno(libc::EIO)))?;
                    if fact.bytes().len() as u64 != extent.chunk_len {
                        return Err(error(errno(libc::EIO)).into());
                    }
                    out.extend_from_slice(fact.bytes());
                } else {
                    let proof = view
                        .get_range(
                            key,
                            extent.range,
                            RangeLimits {
                                proof_bytes: limits.proof_bytes,
                                fallback_bytes: None,
                            },
                        )
                        .map_err(|cause| error(checked_error(cause)))?
                        .ok_or_else(|| error(errno(libc::EIO)))?;
                    if proof.extent().len() != extent.chunk_len {
                        return Err(error(errno(libc::EIO)).into());
                    }
                    out.extend_from_slice(proof.bytes());
                }
                Ok(())
            },
        )
        .map_err(read_error)?;
        Ok(out)
    }

    fn extent(&self, declared: Content) -> io::Result<u64> {
        let resolved = file::resolve(self.tree.cas().as_ref(), self.tree.profile(), declared.link)
            .map_err(read_error)?;
        if resolved.size != declared.size {
            return Err(errno(libc::EIO));
        }
        Ok(resolved.size)
    }

    fn attributes(&self, entry: Entry) -> io::Result<(Kind, u64)> {
        Ok(match entry {
            Entry::File {
                executable,
                content,
            } => (Kind::File(executable), self.extent(content)?),
            Entry::Symlink { target } => (Kind::Symlink, target.len() as u64),
            Entry::Directory { .. } => (Kind::Directory, 0),
        })
    }

    fn metadata_node(
        &self,
        identity: (Inode, u64),
        entry: Entry,
        mut metadata: InodeMetadata,
    ) -> io::Result<Node> {
        if let Entry::Directory { root } = entry {
            metadata = self
                .tree
                .at(root)
                .directory_metadata()
                .map_err(read_error)?;
        }
        let mut node = node(identity, self.attributes(entry)?);
        let time = |timestamp: covalence_cas_vfs::Timestamp| {
            timestamp
                .to_system_time()
                .ok_or_else(|| errno(libc::EOVERFLOW))
        };
        node.mode = metadata.mode;
        node.atime = time(metadata.times.atime)?;
        node.mtime = time(metadata.times.mtime)?;
        node.ctime = time(metadata.times.ctime)?;
        Ok(node)
    }

    fn check_root(&self) -> io::Result<()> {
        if let Some(reads) = self.root_reads.get() {
            return self.check_reads(reads);
        }
        let mut reads = ReadPath::new();
        let mut fits = true;
        self.tree
            .check_first_record(|cid| {
                fits &= reads.try_push(cid.into()).is_ok();
            })
            .map_err(read_error)?;
        if fits {
            let _ = self.root_reads.set(reads);
        }
        Ok(())
    }

    fn binding(&self) -> Info {
        Info {
            workspace_id: 0,
            profile: self.profile_id,
            origin: self.tree.root().into(),
            revision: 0,
            writable: false,
        }
    }

    fn path(&self, ino: Inode) -> io::Result<(Path, u64)> {
        self.inodes.lock().map_err(|_| errno(libc::EIO))?.path(ino)
    }

    fn acquire_lookup(&self, path: Path, resolved: Option<Resolved>) -> io::Result<(Inode, u64)> {
        self.inodes
            .lock()
            .map_err(|_| errno(libc::EIO))?
            .lookup(path, resolved)
    }

    fn check_reads(&self, reads: &[Cid32]) -> io::Result<()> {
        for cid in reads {
            self.tree
                .cas()
                .get_fact(cid)
                .map_err(read_error)?
                .ok_or_else(|| errno(libc::EIO))?;
        }
        Ok(())
    }

    fn entry(&self, ino: Inode) -> io::Result<Entry> {
        self.entry_at(&self.path(ino)?.0)
    }

    fn entry_at(&self, path: &Path) -> io::Result<Entry> {
        if path.is_root() {
            self.check_root()?;
            return Ok(Entry::directory(self.tree.root()));
        }
        self.tree
            .lookup(path)
            .map_err(read_error)?
            .ok_or_else(|| errno(libc::EIO))
    }
}

impl Backend for ReadOnly {
    fn kernel_cache(&self) -> crate::backend::KernelCache {
        if self.local_grant {
            crate::backend::KernelCache::Immutable
        } else {
            crate::backend::KernelCache::Off
        }
    }
    fn grant_can_be_revoked(&self) -> bool {
        !self.local_grant
    }

    fn apply(&self, _: Apply<'_>) -> Result<u64, ControlError> {
        Err(errno(libc::EROFS).into())
    }

    fn info(&self) -> io::Result<Info> {
        self.check_root()?;
        Ok(self.binding())
    }

    fn read_info(&self) -> io::Result<Info> {
        // The mount already validated this immutable root. Check its live
        // grant here; the operation checks every block of its own path.
        let binding = self.binding();
        self.tree
            .cas()
            .get_fact(&binding.origin)
            .map_err(read_error)?
            .ok_or_else(|| errno(libc::EIO))?;
        Ok(binding)
    }

    fn lookup(&self, parent: Inode, name: &[u8]) -> io::Result<Node> {
        let (path, parent_resolution) = {
            let inodes = self.inodes.lock().map_err(|_| errno(libc::EIO))?;
            if parent == 1
                && covalence_cas_vfs::is_name(name)
                && let Some((path, resolved)) = inodes.named(name)
            {
                drop(inodes);
                self.check_reads(&resolved.reads)?;
                let identity = self.acquire_lookup(path, None)?;
                return Ok(node(identity, resolved.attributes));
            }
            let (identity, _) = inodes.identity(parent)?;
            let path = identity.path.join(name).map_err(|_| {
                errno(if name.len() > covalence_cas_vfs::MAX_NAME {
                    libc::ENAMETOOLONG
                } else {
                    libc::EINVAL
                })
            })?;
            (path, identity.resolved.clone())
        };
        if self.tree.profile().has_timestamps() {
            let Some((entry, metadata)) =
                self.tree.lookup_with_metadata(&path).map_err(read_error)?
            else {
                let parent = self.entry_at(&path.parent().expect("a child has a parent"))?;
                return Err(errno(if parent.is_directory() {
                    libc::ENOENT
                } else {
                    libc::ENOTDIR
                }));
            };
            let mut result = self.metadata_node((0, 0), entry, metadata)?;
            (result.ino, result.generation) = self.acquire_lookup(path, None)?;
            return Ok(result);
        }
        let directory = if parent == 1 {
            Some(self.tree.root())
        } else {
            parent_resolution
                .as_ref()
                .and_then(|parent| parent.directory)
        };
        let (entry, reads) = if let Some(directory) = directory {
            let mut reads = ReadPath::new();
            if let Some(parent) = &parent_resolution {
                self.check_reads(&parent.reads)?;
                reads = parent.reads.clone();
            }
            let mut fits = true;
            let entry = self
                .tree
                .lookup_child_with_reads(directory, name, |cid| {
                    fits &= reads.try_push(cid.into()).is_ok();
                })
                .map_err(read_error)?;
            let Some(entry) = entry else {
                if let Some(parent) = &parent_resolution {
                    self.check_reads(&parent.reads)?;
                }
                return Err(errno(libc::ENOENT));
            };
            (entry, fits.then_some(reads))
        } else {
            let Some(entry) = self.tree.lookup(&path).map_err(read_error)? else {
                // Distinguish a miss from an attempt to search a non-directory.
                let parent = self.entry_at(&path.parent().expect("a child has a parent"))?;
                return Err(errno(if parent.is_directory() {
                    libc::ENOENT
                } else {
                    libc::ENOTDIR
                }));
            };
            (entry, None)
        };
        let mut directory = None;
        let mut extent = None;
        match &entry {
            Entry::Directory { root } => directory = Some(*root),
            Entry::File { content, .. } => extent = Some(content.link.cid()),
            Entry::Symlink { .. } => {}
        }
        let attributes = self.attributes(entry)?;
        let resolved = reads.and_then(|mut reads| {
            if let Some(extent) = extent {
                reads.try_push(extent.into()).ok()?;
            }
            Some(Resolved {
                reads,
                attributes,
                directory,
            })
        });
        Ok(node(self.acquire_lookup(path, resolved)?, attributes))
    }

    fn forget(&self, ino: Inode, count: u64) {
        if let Ok(mut inodes) = self.inodes.lock() {
            inodes.forget(ino, count);
        }
    }

    fn getattr(&self, ino: Inode) -> io::Result<Node> {
        if self.tree.profile().has_timestamps() {
            let (path, generation) = self.path(ino)?;
            let (entry, metadata) = self
                .tree
                .lookup_with_metadata(&path)
                .map_err(read_error)?
                .ok_or_else(|| errno(libc::EIO))?;
            return self.metadata_node((ino, generation), entry, metadata);
        }
        let (generation, resolved, path) = {
            let inodes = self.inodes.lock().map_err(|_| errno(libc::EIO))?;
            let (identity, generation) = inodes.identity(ino)?;
            let path = identity.resolved.is_none().then(|| identity.path.clone());
            (generation, identity.resolved.clone(), path)
        };
        let attributes = if let Some(resolved) = resolved {
            self.check_reads(&resolved.reads)?;
            resolved.attributes
        } else {
            self.attributes(self.entry_at(&path.expect("an unresolved inode has a path"))?)?
        };
        Ok(node((ino, generation), attributes))
    }

    fn getattr_with_link(&self, ino: Inode) -> io::Result<(Node, Option<bool>)> {
        // A verified path in the pinned tree is always linked.
        Ok((self.getattr(ino)?, Some(true)))
    }

    fn parent(&self, ino: Inode) -> io::Result<Option<Inode>> {
        let (path, _) = self.path(ino)?;
        self.entry_at(&path)?;
        match path.parent() {
            Some(parent) => {
                let inodes = self.inodes.lock().map_err(|_| errno(libc::EIO))?;
                Ok(Some(inodes.hint(&parent).0))
            }
            None => Ok(Some(1)),
        }
    }

    fn is_linked(&self, ino: Inode) -> io::Result<bool> {
        self.entry(ino).map(|_| true)
    }

    fn readdir(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<Vec<(Vec<u8>, Node)>> {
        let (path, _) = self.path(ino)?;
        let rows =
            self.tree
                .list_with_metadata(&path, after, limit)
                .map_err(|error| match error {
                    covalence_cas_vfs::Error::NotADirectory { .. } => errno(libc::ENOTDIR),
                    other => read_error(other),
                })?;
        let entries = rows
            .into_iter()
            .map(|(name, entry, metadata)| {
                let child = path.join(&name).map_err(read_error)?;
                let row = if self.tree.profile().has_timestamps() {
                    self.metadata_node((0, 0), entry, metadata)?
                } else {
                    node((0, 0), self.attributes(entry)?)
                };
                Ok((name, child, row))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let inodes = self.inodes.lock().map_err(|_| errno(libc::EIO))?;
        Ok(entries
            .into_iter()
            .map(|(name, child, mut row)| {
                (row.ino, row.generation) = inodes.hint(&child);
                (name.to_vec(), row)
            })
            .collect())
    }

    fn directory_page(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<u64>,
    ) -> io::Result<crate::backend::DirectoryPage> {
        if expected.is_some_and(|version| version != 0) {
            return Err(errno(libc::ESTALE));
        }
        Ok(crate::backend::DirectoryPage {
            version: Some(0),
            entries: self.readdir(ino, after, limit)?,
        })
    }

    fn open(&self, ino: Inode, write: bool) -> io::Result<()> {
        if write {
            return Err(errno(libc::EROFS));
        }
        let (path, generation) = self.path(ino)?;
        match self.entry_at(&path)? {
            Entry::Symlink { .. } => Err(errno(libc::ELOOP)),
            _ => self
                .inodes
                .lock()
                .map_err(|_| errno(libc::EIO))?
                .open(ino, generation),
        }
    }

    fn close(&self, ino: Inode) {
        if let Ok(mut inodes) = self.inodes.lock() {
            inodes.close(ino);
        }
    }

    fn read(&self, ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>> {
        if self
            .ranges
            .as_ref()
            .is_some_and(|(_, limits)| size as usize > limits.read_bytes)
        {
            return Err(errno(libc::ENOMEM));
        }
        let content = match self.entry(ino)? {
            Entry::File { content, .. } => content,
            Entry::Directory { .. } => return Err(errno(libc::EISDIR)),
            Entry::Symlink { .. } => return Err(errno(libc::EINVAL)),
        };
        if size == 0 || offset >= content.size {
            self.extent(content)?;
            return Ok(Vec::new());
        }
        if let Some((view, limits)) = &self.ranges {
            return self.read_online(view, *limits, content, offset, size);
        }
        let bytes = file::read(
            self.tree.cas().as_ref(),
            self.tree.profile(),
            content,
            offset,
            u64::from(size),
        )
        .map_err(read_error)?;
        Ok(bytes.to_vec())
    }

    fn readlink(&self, ino: Inode) -> io::Result<Vec<u8>> {
        match self.entry(ino)? {
            Entry::Symlink { target } => Ok(target.to_vec()),
            _ => Err(errno(libc::EINVAL)),
        }
    }

    fn create(
        &self,
        _: Inode,
        _: &[u8],
        _: Kind,
        _: Option<&[u8]>,
        _: Option<bool>,
    ) -> io::Result<Node> {
        Err(errno(libc::EROFS))
    }

    fn write(&self, _: Inode, _: u64, _: &[u8]) -> io::Result<u32> {
        Err(errno(libc::EROFS))
    }

    fn setattr(&self, _: Inode, _: Option<u64>, _: Option<bool>) -> io::Result<Node> {
        Err(errno(libc::EROFS))
    }

    fn rename(&self, _: Inode, _: &[u8], _: Inode, _: &[u8], _: bool) -> io::Result<()> {
        Err(errno(libc::EROFS))
    }

    fn unlink(&self, _: Inode, _: &[u8], _: bool) -> io::Result<()> {
        Err(errno(libc::EROFS))
    }

    fn fsync(&self, ino: Inode, directory: bool) -> io::Result<()> {
        match (self.entry(ino)?, directory) {
            (Entry::Directory { .. }, true) | (Entry::File { .. }, false) => Ok(()),
            (_, true) => Err(errno(libc::ENOTDIR)),
            (Entry::Directory { .. }, false) => Err(errno(libc::EISDIR)),
            (Entry::Symlink { .. }, false) => Err(errno(libc::EINVAL)),
        }
    }

    fn snapshot(&self, _: Snapshot) -> Result<Outcome, ControlError> {
        Err(errno(libc::EROFS).into())
    }
}

#[cfg(test)]
mod tests;
