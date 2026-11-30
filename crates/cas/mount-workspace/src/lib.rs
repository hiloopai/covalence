#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![cfg(target_os = "linux")]

mod broker;
mod convert;
mod driver;
mod replay;
pub use broker::{Broker, ForkSession};
pub use driver::run_driver;

use std::io;

use covalence_cas_mount::backend::{
    Apply, Backend, ControlError, Info, Inode, Kind, Node, Outcome, Snapshot,
};
use covalence_cas_mount::control::{CAP_APPLY, CAP_SNAPSHOT};
use covalence_cas_workspace::{Workspace, WorkspaceId};

type SnapshotHandler = dyn Fn(&Workspace, Snapshot) -> Result<Outcome, ControlError> + Send + Sync;

/// A private workspace bound to its writer fence for one mount session.
pub struct Adapter {
    workspace: Workspace,
    id: WorkspaceId,
    fence: u64,
    domain: Option<broker::Domain>,
    snapshot_handler: Option<Box<SnapshotHandler>>,
    cache: covalence_cas_mount::backend::KernelCache,
}

impl Adapter {
    /// Bind a workspace whose profile and nonzero identity the mount can represent.
    pub fn bind(workspace: Workspace) -> io::Result<Self> {
        let info = workspace.info()?;
        let (fence, id) = (workspace.check_fence()?, info.id);
        convert::info(info)?;
        Ok(Self {
            workspace,
            id,
            fence,
            domain: None,
            snapshot_handler: None,
            cache: Default::default(),
        })
    }

    /// Bind a workspace with a caller-supplied policy for every snapshot.
    ///
    /// The handler receives the bound workspace and unchanged request. It must reject
    /// disallowed durability classes before capturing a cut, honor request-ID replay,
    /// and return only receipts and retention claims backed by the actual commit.
    /// Entry checks the persisted writer fence. The handler must also check authority
    /// atomically at finalization. Errors never fall back to a local snapshot.
    pub fn bind_with_snapshot(
        workspace: Workspace,
        handler: impl Fn(&Workspace, Snapshot) -> Result<Outcome, ControlError> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let mut adapter = Self::bind(workspace)?;
        adapter.snapshot_handler = Some(Box::new(handler));
        Ok(adapter)
    }

    /// Return the fence acquired by the workspace on this open, not a mount-generated token.
    pub fn fence(&self) -> u64 {
        self.fence
    }
}

impl Backend for Adapter {
    fn kernel_fence_probe(&self) -> io::Result<Box<dyn FnMut() -> io::Result<()> + Send>> {
        let mut probe = self.workspace.fence_probe()?;
        Ok(Box::new(move || probe().map_err(Into::into)))
    }
    fn kernel_cache(&self) -> covalence_cas_mount::backend::KernelCache {
        self.cache
    }
    fn grant_can_be_revoked(&self) -> bool {
        self.domain.is_some()
    }
    fn authorize_handoff(&self) -> io::Result<()> {
        self.info().map(drop)
    }

    fn info(&self) -> io::Result<Info> {
        if let Some(domain) = &self.domain {
            domain.auth.authorize(domain.uid)?;
            if self.workspace.profile().has_modes() {
                return Err(io::ErrorKind::Unsupported.into());
            }
            self.cache.require_broker_off()?;
        }
        let info = self.workspace.info()?;
        if self.workspace.check_fence()? != self.fence || info.id != self.id {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        convert::info(info)
    }

    fn control_caps(&self) -> u64 {
        if self.domain.is_some() {
            0
        } else {
            CAP_APPLY | CAP_SNAPSHOT
        }
    }

    fn durable_controls(&self) -> (u64, u64) {
        if self.domain.is_some() {
            (
                covalence_cas_mount::control::CAP_FORK | CAP_SNAPSHOT,
                replay::HORIZON,
            )
        } else {
            (0, 0)
        }
    }

    fn fork_mounted(
        &self,
        uid: u32,
        id: [u8; 16],
        at: covalence_cas_mount::backend::ForkAt,
        target: (u64, u64),
    ) -> Result<(u128, std::fs::File), ControlError> {
        self.domain
            .as_ref()
            .ok_or(ControlError::Unsupported)?
            .fork(self, uid, id, at, target)
    }
    fn durable_snapshot(&self, uid: u32, request: Snapshot) -> Result<Outcome, ControlError> {
        self.domain
            .as_ref()
            .ok_or(ControlError::Unsupported)?
            .snapshot(self, uid, request)
    }
    fn collect_replay(&self) -> io::Result<()> {
        self.domain.as_ref().map_or(Ok(()), |d| d.auth.collect())
    }
    fn authorize_child_handoff(&self, uid: u32, child: u128) -> io::Result<()> {
        self.domain
            .as_ref()
            .ok_or(io::ErrorKind::Unsupported)?
            .authorize_child(self.id, uid, WorkspaceId(child.to_be_bytes()))
    }
    fn release_child(&self, uid: u32, child: u128) -> io::Result<()> {
        self.domain
            .as_ref()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EOPNOTSUPP))?
            .release_child(self, uid, WorkspaceId(child.to_be_bytes()))
    }

    fn lookup(&self, parent: Inode, name: &[u8]) -> io::Result<Node> {
        Ok(convert::attr(self.workspace.lookup(parent, name)?))
    }

    fn forget(&self, ino: Inode, nlookup: u64) {
        self.workspace.forget(ino, nlookup);
    }

    fn getattr(&self, ino: Inode) -> io::Result<Node> {
        Ok(convert::attr(self.workspace.getattr(ino)?))
    }

    fn parent(&self, ino: Inode) -> io::Result<Option<Inode>> {
        self.workspace.parent(ino).map_err(Into::into)
    }

    fn is_linked(&self, ino: Inode) -> io::Result<bool> {
        self.workspace.is_linked(ino).map_err(Into::into)
    }

    fn directory_link_count(&self, ino: Inode) -> io::Result<u32> {
        self.workspace.directory_link_count(ino).map_err(Into::into)
    }

    fn readdir(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<Vec<(Vec<u8>, Node)>> {
        Ok(self
            .workspace
            .readdir(ino, after, limit)?
            .into_iter()
            .map(|(name, attr)| (name.to_vec(), convert::attr(attr)))
            .collect())
    }

    fn directory_page(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<u64>,
    ) -> io::Result<covalence_cas_mount::backend::DirectoryPage> {
        let (version, rows) = self
            .workspace
            .readdir_versioned(ino, after, limit, expected)?;
        Ok(covalence_cas_mount::backend::DirectoryPage {
            version: Some(version),
            entries: rows
                .into_iter()
                .map(|(name, attr)| (name.to_vec(), convert::attr(attr)))
                .collect(),
        })
    }

    fn open(&self, ino: Inode, write: bool) -> io::Result<()> {
        Ok(self.workspace.open(ino, write)?)
    }

    fn close(&self, ino: Inode) {
        self.workspace.close(ino);
    }

    fn read(&self, ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>> {
        Ok(self.workspace.read(ino, offset, size)?.to_vec())
    }

    fn readlink(&self, ino: Inode) -> io::Result<Vec<u8>> {
        Ok(self.workspace.readlink(ino)?.to_vec())
    }

    fn create(
        &self,
        parent: Inode,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
    ) -> io::Result<Node> {
        if open.is_some() && !matches!(kind, Kind::File(_)) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(convert::attr(self.workspace.create(
            parent,
            name,
            convert::kind(kind),
            target,
            open,
        )?))
    }

    fn write(&self, ino: Inode, offset: u64, bytes: &[u8]) -> io::Result<u32> {
        Ok(self.workspace.write(ino, offset, bytes)?)
    }

    fn create_with_mode(
        &self,
        parent: Inode,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
        mode: u16,
    ) -> io::Result<Node> {
        if open.is_some() && !matches!(kind, Kind::File(_)) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(convert::attr(self.workspace.create_with_mode(
            parent,
            name,
            convert::kind(kind),
            target,
            open,
            Some(mode),
        )?))
    }

    fn setattr_with_mode(
        &self,
        ino: Inode,
        size: Option<u64>,
        mode: Option<u16>,
        atime: Option<covalence_cas_mount::backend::TimeUpdate>,
        mtime: Option<covalence_cas_mount::backend::TimeUpdate>,
    ) -> io::Result<Node> {
        Ok(convert::attr(self.workspace.setattr_with_mode(
            ino,
            size,
            mode,
            atime.map(convert::time),
            mtime.map(convert::time),
        )?))
    }

    fn setattr(&self, ino: Inode, size: Option<u64>, executable: Option<bool>) -> io::Result<Node> {
        Ok(convert::attr(
            self.workspace.setattr(ino, size, executable)?,
        ))
    }

    fn setattr_with_times(
        &self,
        ino: Inode,
        size: Option<u64>,
        executable: Option<bool>,
        atime: Option<covalence_cas_mount::backend::TimeUpdate>,
        mtime: Option<covalence_cas_mount::backend::TimeUpdate>,
    ) -> io::Result<Node> {
        Ok(convert::attr(self.workspace.setattr_with_times(
            ino,
            size,
            executable,
            atime.map(convert::time),
            mtime.map(convert::time),
        )?))
    }

    fn rename(
        &self,
        parent: Inode,
        name: &[u8],
        dest: Inode,
        new_name: &[u8],
        no_replace: bool,
    ) -> io::Result<()> {
        Ok(self
            .workspace
            .rename(parent, name, dest, new_name, no_replace)?)
    }

    fn unlink(&self, parent: Inode, name: &[u8], directory: bool) -> io::Result<()> {
        Ok(self.workspace.unlink(parent, name, directory)?)
    }

    fn fsync(&self, ino: Inode, directory: bool) -> io::Result<()> {
        match (self.getattr(ino)?.kind, directory) {
            (Kind::Directory, true) | (Kind::File(_), false) => Ok(self.workspace.fsync(ino)?),
            (Kind::Directory, false) => Err(io::Error::from_raw_os_error(libc::EISDIR)),
            (_, true) => Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
            (Kind::Symlink, false) => Err(io::Error::from_raw_os_error(libc::EINVAL)),
        }
    }

    fn apply(&self, request: Apply<'_>) -> Result<u64, ControlError> {
        self.workspace
            .apply(convert::apply(request)?)
            .map_err(convert::control)
    }

    fn snapshot(&self, request: Snapshot) -> Result<Outcome, ControlError> {
        if let Some(handler) = &self.snapshot_handler {
            self.workspace.check_fence().map_err(convert::control)?;
            return handler(&self.workspace, request);
        }
        let request = convert::snapshot(request)?;
        let outcome = self.workspace.snapshot(request).map_err(convert::control)?;
        convert::outcome(self.id, request, outcome)
    }
}
