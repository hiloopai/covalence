//! Immutable mounts of the candidate Covalence source-tree profile.
//!
//! Directory entries and file indexes are read by `covalence-cas-vfs`; there
//! is no mount-specific encoding. The tree reader caches decoding, never
//! authorization. Even a cached block must pass the scoped
//! [`View::get`] check; an unchecked or provider-vouched reply is not enough.

use std::error::Error as StdError;
use std::io;
use std::sync::Mutex;

use covalence_cas_checked::{Error as CheckedError, View};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Op, Put, ready};
use covalence_cas_vfs::{Content, Entry, Path, Profile, Tree, file};
use covalence_lib_cid::{Cid32, Fact, Format};
use covalence_lib_data::Bytes;

use crate::backend::{
    Apply, Backend, ControlError, Info, Inode, Kind, Node, Outcome, SOURCE_PROFILE, Snapshot,
};

mod inodes;
use inodes::Inodes;

struct Source {
    view: View,
    max_block_bytes: usize,
}

impl Get for Source {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, Error> {
        Ok(self
            .get_fact_unchecked(key)?
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid32) -> Result<Option<Fact<Cid32>>, Error> {
        self.view
            .get(*key, self.max_block_bytes)
            .map_err(|error| Error::Io {
                source: errno(match error {
                    CheckedError::Denied => libc::EACCES,
                    _ => libc::EIO,
                }),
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

fn read_error(error: covalence_cas_vfs::Error) -> io::Error {
    let mut cause: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(source) = cause {
        if let Some(error) = source.downcast_ref::<io::Error>()
            && error.kind() == io::ErrorKind::PermissionDenied
        {
            return errno(libc::EACCES);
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

/// A pinned, immutable tree read through a scoped block provider.
pub struct ReadOnly {
    tree: Tree,
    local_grant: bool,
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
    /// size, and 4,096 directory validation markers. These are not RSS limits.
    /// Plain directory listings do not acquire identities or lookup references.
    pub fn new(root: Cid32, view: View, max_block_bytes: usize) -> io::Result<Self> {
        if root.format() != Format::DRISL_BLAKE3 {
            return Err(errno(libc::EINVAL));
        }
        let source = Source {
            view,
            max_block_bytes,
        }
        .into_dyn();
        let mount = Self {
            tree: Tree::open_read_through(
                source,
                Profile::CANDIDATE,
                root.cast().map_err(|_| errno(libc::EINVAL))?,
            ),
            local_grant: false,
            inodes: Mutex::new(Inodes::new()),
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
            inodes: Mutex::new(Inodes::new()),
            local_grant: true,
        };
        mount.check_root()?;
        Ok(mount)
    }

    fn extent(&self, declared: Content) -> io::Result<u64> {
        let resolved = file::resolve(self.tree.cas().as_ref(), Profile::CANDIDATE, declared.link)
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

    fn check_root(&self) -> io::Result<()> {
        self.tree.list(&Path::root(), None, 1).map_err(read_error)?;
        Ok(())
    }

    fn path(&self, ino: Inode) -> io::Result<(Path, u64)> {
        self.inodes.lock().map_err(|_| errno(libc::EIO))?.path(ino)
    }

    fn acquire_lookup(&self, path: Path) -> io::Result<(Inode, u64)> {
        self.inodes
            .lock()
            .map_err(|_| errno(libc::EIO))?
            .lookup(path)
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
        Ok(Info {
            workspace_id: 0,
            profile: SOURCE_PROFILE,
            origin: self.tree.root().into(),
            revision: 0,
            writable: false,
        })
    }

    fn lookup(&self, parent: Inode, name: &[u8]) -> io::Result<Node> {
        let (parent, _) = self.path(parent)?;
        let path = parent.join(name).map_err(|_| {
            errno(if name.len() > covalence_cas_vfs::MAX_NAME {
                libc::ENAMETOOLONG
            } else {
                libc::EINVAL
            })
        })?;
        let tree = &self.tree;
        let parent_entry = tree
            .lookup(&parent)
            .map_err(read_error)?
            .ok_or_else(|| errno(libc::EIO))?;
        let root = parent_entry
            .as_directory()
            .ok_or_else(|| errno(libc::ENOTDIR))?;
        let child = Path::from_names([name]).map_err(read_error)?;
        let entry = tree
            .at(root)
            .lookup(&child)
            .map_err(read_error)?
            .ok_or_else(|| errno(libc::ENOENT))?;
        let attributes = self.attributes(entry)?;
        Ok(node(self.acquire_lookup(path)?, attributes))
    }

    fn forget(&self, ino: Inode, count: u64) {
        if let Ok(mut inodes) = self.inodes.lock() {
            inodes.forget(ino, count);
        }
    }

    fn getattr(&self, ino: Inode) -> io::Result<Node> {
        let (path, generation) = self.path(ino)?;
        Ok(node(
            (ino, generation),
            self.attributes(self.entry_at(&path)?)?,
        ))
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
        let rows = self
            .tree
            .list(&path, after, limit)
            .map_err(|error| match error {
                covalence_cas_vfs::Error::NotADirectory { .. } => errno(libc::ENOTDIR),
                other => read_error(other),
            })?;
        let entries = rows
            .into_iter()
            .map(|(name, entry)| {
                let child = path.join(&name).map_err(read_error)?;
                Ok((name, child, self.attributes(entry)?))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let inodes = self.inodes.lock().map_err(|_| errno(libc::EIO))?;
        Ok(entries
            .into_iter()
            .map(|(name, child, attributes)| (name.to_vec(), node(inodes.hint(&child), attributes)))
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
        let content = match self.entry(ino)? {
            Entry::File { content, .. } => content,
            Entry::Directory { .. } => return Err(errno(libc::EISDIR)),
            Entry::Symlink { .. } => return Err(errno(libc::EINVAL)),
        };
        if size == 0 || offset >= content.size {
            self.extent(content)?;
            return Ok(Vec::new());
        }
        let bytes = file::read(
            self.tree.cas().as_ref(),
            Profile::CANDIDATE,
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
