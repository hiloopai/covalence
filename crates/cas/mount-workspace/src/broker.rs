//! Placement is limited to empty, pre-provisioned direct children of `slots/`.
//! The caller's descriptor selects a slot, never a path to pass to mount(2).

use crate::{
    Adapter, convert,
    replay::{Authority, FORK, Key, SNAP},
};
use covalence_cas_mount::{
    backend::{Backend, ControlError, ForkAt, Outcome, RequestId, Snapshot},
    service::ChildMount,
};
use covalence_cas_workspace::{Basis, Durability, SnapshotRequest, Store, WorkspaceId};
use std::{
    fs::{self, File},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

type Identity = (u64, u64);
fn identity(f: &File) -> io::Result<Identity> {
    let m = f.metadata()?;
    Ok((m.dev(), m.ino()))
}
fn denied() -> io::Error {
    io::Error::from_raw_os_error(libc::EACCES)
}

enum Release {
    Complete,
    StillMounted,
}

impl Release {
    fn reply(result: io::Result<Self>) -> io::Result<()> {
        match result.map_err(release_error)? {
            Self::Complete => Ok(()),
            Self::StillMounted => Err(io::Error::from_raw_os_error(libc::EBUSY)),
        }
    }
}

fn release_error(error: io::Error) -> io::Error {
    if error.raw_os_error() == Some(libc::EBUSY) {
        io::Error::from_raw_os_error(libc::EAGAIN)
    } else {
        error
    }
}

// Only used under the broker's exclusive lock, at a socket name reserved by the launcher.
// Refuse both a live listener and any non-socket entry. A SIGKILL leaves a dead socket inode.
pub(crate) fn recover_socket(path: &Path) -> io::Result<()> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };
    use std::os::unix::fs::FileTypeExt;
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Ok(meta) if meta.file_type().is_socket() => {}
        Ok(_) => return Err(io::Error::from_raw_os_error(libc::EEXIST)),
        Err(e) => return Err(e),
    }
    let sock = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    match connect(sock, &SocketAddrUnix::new(path)?) {
        Err(rustix::io::Errno::CONNREFUSED) => fs::remove_file(path),
        Ok(()) => Err(io::Error::from_raw_os_error(libc::EADDRINUSE)),
        Err(e) => Err(e.into()),
    }
}

// Walk top down so each directory is protected before inspecting its children.
// Root and the daemon can provision directories. Clients cannot replace them.
pub(crate) fn trusted(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(denied());
    }
    let uid = rustix::process::geteuid().as_raw();
    let mut current = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::RootDir | Component::Normal(_)) {
            return Err(denied());
        }
        current.push(component);
        let m = current.symlink_metadata()?;
        if !m.is_dir() || (m.uid() != 0 && m.uid() != uid) || m.mode() & 0o022 != 0 {
            return Err(denied());
        }
    }
    Ok(())
}

pub(crate) fn socket_directory(path: &Path) -> io::Result<()> {
    trusted(path)?;
    if path.symlink_metadata()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn private_state(path: &Path) -> io::Result<()> {
    trusted(path)?;
    let m = path.symlink_metadata()?;
    if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o077 != 0 {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn client_uid(uid: u32) -> io::Result<()> {
    if uid == 0 || uid == u32::MAX || uid == rustix::process::geteuid().as_raw() {
        return Err(denied());
    }
    Ok(())
}

struct Slot {
    path: PathBuf,
    socket: PathBuf,
    base: Identity,
    _pin: File,
    // Set until the child's service has joined, including while draining.
    parent: Option<WorkspaceId>,
    mounted: Option<(WorkspaceId, Identity, ChildMount)>,
}

// A successful kernel unmount is the commit point for transferring ownership
// to the joining thread. Every error leaves the exact registration in place.
fn take_released<T>(
    registration: &mut Option<T>,
    prepare: impl FnOnce() -> io::Result<()>,
    unmount: impl FnOnce(&T) -> io::Result<()>,
) -> io::Result<Option<T>> {
    let live = registration
        .as_ref()
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
    prepare()?;
    match unmount(live) {
        Err(err) if err.raw_os_error() == Some(libc::EBUSY) => Ok(None),
        result => {
            result?;
            Ok(registration.take())
        }
    }
}
/// Exclusive owner of a worker's pre-provisioned child mount slots.
pub struct Broker {
    slots: Mutex<Vec<Slot>>,
    _lock: File,
}

impl Broker {
    /// Open a broker whose parent uses the reserved `parent` and `parent.sock`
    /// entries. Recover only a dead socket under the exclusive placement lock.
    pub fn open_provider(root: &Path) -> io::Result<Arc<Self>> {
        let broker = Self::open(root)?;
        trusted(&root.join("parent"))?;
        recover_socket(&root.join("parent.sock"))?;
        Ok(broker)
    }
    /// Pin the empty, trusted slots under `root/slots` and lock placement.
    ///
    /// The daemon must own `root`, where it binds child control sockets.
    pub fn open(root: &Path) -> io::Result<Arc<Self>> {
        socket_directory(root)?;
        let lock = File::open(root)?;
        lock.try_lock().map_err(io::Error::from)?;
        let dir = root.join("slots");
        trusted(&dir)?;
        let mut slots = Vec::new();
        for e in fs::read_dir(&dir)? {
            let path = e?.path();
            trusted(&path)?;
            let pin = File::open(&path)?;
            let key = identity(&pin)?;
            if key.0 != dir.metadata()?.dev() || fs::read_dir(&path)?.next().is_some() {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            if slots.len() >= 64 || slots.iter().any(|s: &Slot| s.base == key) {
                return Err(io::Error::from_raw_os_error(libc::EDQUOT));
            }
            let name = path
                .file_name()
                .and_then(|x| x.to_str())
                .ok_or_else(denied)?;
            let socket = root.join(format!("control-{name}"));
            recover_socket(&socket)?;
            slots.push(Slot {
                path,
                socket,
                base: key,
                _pin: pin,
                parent: None,
                mounted: None,
            });
        }
        Ok(Arc::new(Self {
            slots: Mutex::new(slots),
            _lock: lock,
        }))
    }
    /// Stop admission, then drain every child service.
    pub fn shutdown(&self) -> io::Result<()> {
        let mut first = Ok(());
        // Stop admission before joining any child: an in-flight callback can
        // itself be waiting for the placement lock.
        let slots = std::mem::take(
            &mut *self
                .slots
                .lock()
                .map_err(|_| io::Error::other("placement lock"))?,
        );
        for mut s in slots {
            if let Some((_, _, child)) = s.mounted.take() {
                first = first.and(child.shutdown());
            }
        }
        first
    }
}

#[derive(Clone)]
pub(crate) struct Domain {
    pub session: ForkSession,
    pub store: Store,
}
impl std::ops::Deref for Domain {
    type Target = ForkSession;
    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

/// A scoped placement and replay session. The provider supplies the authorized
/// fork effect and binds the recovered child to its own fenced backend.
#[derive(Clone)]
pub struct ForkSession {
    pub(crate) auth: Authority,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) broker: Weak<Broker>,
}

impl ForkSession {
    /// Open a worker-private replay journal and install its initial ordinary UID
    /// only if no policy exists. Reopening never resets revocation.
    ///
    /// The state directory is private to the daemon UID. The client UID must
    /// differ from both the daemon UID and root.
    pub fn open(
        broker: &Arc<Broker>,
        state: &Path,
        tenant: WorkspaceId,
        root: WorkspaceId,
        uid: u32,
        gid: u32,
    ) -> io::Result<Self> {
        private_state(state)?;
        client_uid(uid)?;
        if root.0 == [0; 16] || tenant.0 == [0; 16] {
            return Err(denied());
        }
        let auth = Authority::open(state, tenant, root)?;
        auth.initial_policy(uid)?;
        auth.authorize(uid)?;
        Ok(Self {
            auth,
            uid,
            gid,
            broker: Arc::downgrade(broker),
        })
    }

    /// Retry horizon for the durable control ABI.
    pub const HORIZON: u64 = crate::replay::HORIZON;

    /// Recheck the current principal before issuing or redeeming capabilities.
    pub fn authorize(&self) -> io::Result<()> {
        self.auth.authorize(self.uid)
    }

    /// Resolve a cut issued to this principal on this mounted workspace.
    pub fn receipt(&self, parent: WorkspaceId, id: RequestId, uid: u32) -> io::Result<RequestId> {
        if uid != self.uid {
            return Err(denied());
        }
        self.auth.receipt(parent, id, uid)
    }

    /// Recheck an already mounted direct child's grant and fence at delivery.
    pub fn authorize_child(
        &self,
        parent: WorkspaceId,
        uid: u32,
        child: WorkspaceId,
    ) -> io::Result<()> {
        if uid != self.uid {
            return Err(denied());
        }
        self.authorize()?;
        let broker = self
            .broker
            .upgrade()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESHUTDOWN))?;
        let slots = broker
            .slots
            .lock()
            .map_err(|_| io::Error::other("placement lock"))?;
        let (_, _, mount) = slots
            .iter()
            .filter(|s| s.parent == Some(parent))
            .filter_map(|s| s.mounted.as_ref())
            .find(|m| m.0 == child)
            .ok_or_else(denied)?;
        mount.authorize_handoff()
    }

    /// Collect expired requests without blocking a concurrent effect.
    pub fn collect(&self) -> io::Result<()> {
        self.auth.collect()
    }

    /// Guard an idempotent provider snapshot with the same policy, input
    /// binding and clock floor as fork. The provider commits and recovers
    /// the receipt using the original request ID in its scoped journal.
    pub fn snapshot_with(
        &self,
        parent: (WorkspaceId, u64),
        uid: u32,
        request: Snapshot,
        mut commit_or_recover: impl FnMut() -> Result<Outcome, ControlError>,
    ) -> Result<Outcome, ControlError> {
        if uid != self.uid {
            return Err(denied().into());
        }
        let key = Key {
            parent: parent.0,
            fence: parent.1,
            uid,
            op: SNAP,
            id: request.request_id,
        };
        let fingerprint = blake3::derive_key(
            "covalence.mount.v2/provider-snapshot",
            &[
                match request.basis {
                    covalence_cas_mount::backend::Basis::Origin => 1,
                    covalence_cas_mount::backend::Basis::Previous => 2,
                    covalence_cas_mount::backend::Basis::Both => 3,
                },
                match request.durability {
                    covalence_cas_mount::backend::Durability::Synthetic => 0,
                    covalence_cas_mount::backend::Durability::Local => 1,
                    covalence_cas_mount::backend::Durability::Hosted => 2,
                },
            ],
        );
        let mut result = None;
        let mut confirmed = || {
            let outcome = commit_or_recover()?;
            if !matches!(&outcome, Outcome::Sealed(r) if r.request_id == request.request_id && r.durability == request.durability)
            {
                return Err(io::Error::other("provider did not commit the requested cut").into());
            }
            Ok(outcome)
        };
        self.auth.run(key, fingerprint, |_| {
            result = Some(confirmed()?);
            Ok(request.request_id)
        })?;
        self.auth.authorize(uid)?;
        result.map_or_else(confirmed, Ok)
    }

    /// Drain a direct child of a currently authorized parent.
    pub fn release(&self, parent: WorkspaceId, uid: u32, child: WorkspaceId) -> io::Result<()> {
        Release::reply(self.release_inner(parent, uid, child))
    }

    fn release_inner(
        &self,
        parent: WorkspaceId,
        uid: u32,
        child: WorkspaceId,
    ) -> io::Result<Release> {
        if uid != self.uid {
            return Err(denied());
        }
        let broker = self
            .broker
            .upgrade()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESHUTDOWN))?;
        let lock = || {
            broker
                .slots
                .lock()
                .map_err(|_| io::Error::other("placement lock"))
        };
        let mut slots = lock()?;
        self.auth.authorize(uid)?;
        let Some(i) = slots.iter().position(|s| {
            s.parent == Some(parent) && s.mounted.as_ref().is_some_and(|m| m.0 == child)
        }) else {
            // Worker loss or failed final deletion: acknowledge a recorded release
            // once, only after verifying that its pinned slot is uncovered.
            let missing = || io::Error::from_raw_os_error(libc::ENOENT);
            let name = self
                .auth
                .busy_slot(parent, uid, child)?
                .ok_or_else(missing)?;
            let slot = slots
                .iter()
                .find(|s| s.parent.is_none() && s.path.as_os_str().as_bytes() == name)
                .ok_or_else(missing)?;
            if identity(&File::open(&slot.path)?)? != slot.base {
                return Err(io::Error::from_raw_os_error(libc::ESTALE));
            }
            self.auth.clear_busy(&name, Duration::ZERO)?;
            return Ok(Release::Complete);
        };
        // Write ahead of the irreversible syscall. A failed final DELETE can then
        // be retried, even if this child was never previously reported busy.
        let descendants = slots.iter().any(|s| s.parent == Some(child));
        let slot = &mut slots[i];
        let Some((_, _, service)) = take_released(
            &mut slot.mounted,
            || {
                self.auth
                    .prepare_release(parent, uid, child, slot.path.as_os_str().as_bytes())
            },
            |(_, _, mount)| {
                if descendants {
                    Err(io::Error::from_raw_os_error(libc::EBUSY))
                } else {
                    mount.try_unmount()
                }
            },
        )?
        else {
            return Ok(Release::StillMounted);
        };
        drop(slots); // A child callback waiting for placement must be able to finish.
        service.shutdown()?;
        let mut slots = lock()?;
        let s = slots
            .get_mut(i)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESHUTDOWN))?;
        if identity(&File::open(&s.path)?)? != s.base {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        s.parent = None;
        self.auth
            .clear_busy(s.path.as_os_str().as_bytes(), Duration::ZERO)?;
        Ok(Release::Complete)
    }
}
impl Domain {
    pub fn release_child(&self, a: &Adapter, uid: u32, child: WorkspaceId) -> io::Result<()> {
        a.workspace
            .check_fence()
            .map_err(|e| release_error(e.into()))?;
        self.release(a.id, uid, child)
    }
    fn key(&self, a: &Adapter, uid: u32, id: RequestId, op: i64) -> Result<Key, ControlError> {
        if uid != self.uid {
            return Err(denied().into());
        }
        a.workspace.check_fence().map_err(convert::control)?;
        Ok(Key {
            parent: a.id,
            uid,
            fence: a.fence,
            id,
            op,
        })
    }
    pub fn snapshot(
        &self,
        a: &Adapter,
        uid: u32,
        request: Snapshot,
    ) -> Result<Outcome, ControlError> {
        let mut inner = convert::snapshot(request)?;
        let fp = blake3::derive_key(
            "covalence.mount.v2/local-snapshot",
            &[match inner.basis {
                Basis::Origin => 1,
                Basis::Previous => 2,
                Basis::Both => 3,
            }],
        );
        let token = self
            .auth
            .run(self.key(a, uid, request.request_id, SNAP)?, fp, |seed| {
                inner.request_id = seed[..16].try_into().unwrap();
                a.workspace.snapshot(inner).map_err(convert::control)?;
                Ok(inner.request_id)
            })?;
        inner.request_id = token;
        let receipt = a
            .workspace
            .cut(&token)
            .map_err(convert::control)?
            .and_then(|c| c.receipt)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
        let Outcome::Sealed(mut outcome) = convert::outcome(
            a.id,
            inner,
            covalence_cas_workspace::Outcome::Committed(receipt),
        )?
        else {
            unreachable!()
        };
        outcome.request_id = request.request_id;
        Ok(Outcome::Sealed(outcome))
    }

    pub fn fork(
        &self,
        a: &Adapter,
        uid: u32,
        id: RequestId,
        at: ForkAt,
        target: Identity,
    ) -> Result<(u128, File), ControlError> {
        let key = self.key(a, uid, id, FORK)?;
        let receipt = if let ForkAt::Receipt(r) = at {
            Some(self.auth.receipt(a.id, r, uid))
        } else {
            None
        };
        self.place(
            (a.id, key.fence),
            uid,
            id,
            at,
            target,
            |child, seed| {
                let info = a.workspace.info().map_err(convert::control)?;
                let origin = match at {
                    ForkAt::Tree(root) if root == info.origin.into() => info.origin,
                    ForkAt::Tree(_) => return Err(denied().into()),
                    ForkAt::Receipt(_) => {
                        a.workspace
                            .cut(&receipt.unwrap()?)
                            .map_err(convert::control)?
                            .and_then(|c| c.receipt)
                            .ok_or_else(denied)?
                            .tree
                    }
                    ForkAt::Current => {
                        let snap = SnapshotRequest {
                            request_id: seed[16..].try_into().unwrap(),
                            basis: Basis::Both,
                            durability: Durability::Local,
                        };
                        let covalence_cas_workspace::Outcome::Committed(r) =
                            a.workspace.snapshot(snap).map_err(convert::control)?
                        else {
                            return Err(io::Error::from_raw_os_error(libc::EBUSY).into());
                        };
                        r.tree
                    }
                };
                self.store
                    .ensure_child(child, origin, info.profile, &seed)
                    .map_err(convert::control)
            },
            |child| {
                let mut adapter =
                    Adapter::bind(self.store.open_workspace(child).map_err(convert::control)?)?;
                adapter.domain = Some(self.clone());
                let fence = adapter.fence;
                Ok((Arc::new(adapter), fence))
            },
        )
    }
}

impl ForkSession {
    /// Bind an authorized request to its immutable inputs and a pinned slot.
    /// `create` must be idempotent for its persisted seed. `bind` reopens the
    /// exact child without taking over a newer provider writer. The caller
    /// checks the live provider grant and parent fence before and after placement.
    #[allow(clippy::too_many_arguments)]
    pub fn place(
        &self,
        parent: (WorkspaceId, u64),
        uid: u32,
        id: RequestId,
        at: ForkAt,
        target: Identity,
        create: impl FnOnce(WorkspaceId, [u8; 32]) -> Result<(), ControlError>,
        bind: impl FnOnce(WorkspaceId) -> Result<(Arc<dyn Backend>, u64), ControlError>,
    ) -> Result<(u128, File), ControlError> {
        self.place_with(
            parent,
            uid,
            id,
            at,
            target,
            |_, seed| Ok(seed),
            create,
            |child, _| bind(child),
        )
    }

    /// Place a child whose immutable effect token is reserved by a shared authority.
    /// `reserve` receives the validated logical slot name and a worker-private intent token.
    /// A retry on a different worker must obtain the same effect token. `bind` receives
    /// the private token so it can acquire its own writer fence, including after restart.
    #[allow(clippy::too_many_arguments)]
    pub fn place_with(
        &self,
        parent: (WorkspaceId, u64),
        uid: u32,
        id: RequestId,
        at: ForkAt,
        target: Identity,
        reserve: impl FnOnce(&str, [u8; 32]) -> Result<[u8; 32], ControlError>,
        create: impl FnOnce(WorkspaceId, [u8; 32]) -> Result<(), ControlError>,
        bind: impl FnOnce(WorkspaceId, [u8; 32]) -> Result<(Arc<dyn Backend>, u64), ControlError>,
    ) -> Result<(u128, File), ControlError> {
        if uid != self.uid {
            return Err(denied().into());
        }
        let (parent, fence) = parent;
        let key = Key {
            parent,
            fence,
            uid,
            id,
            op: FORK,
        };
        self.auth.authorize(uid)?;
        let broker = self
            .broker
            .upgrade()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESHUTDOWN))?;
        let mut slots = broker
            .slots
            .lock()
            .map_err(|_| io::Error::other("placement lock"))?;
        if parent != self.auth.root
            && !slots
                .iter()
                .any(|s| s.mounted.as_ref().is_some_and(|m| m.0 == parent))
        {
            return Err(io::Error::from_raw_os_error(libc::ESHUTDOWN).into());
        }
        let slot = slots
            .iter_mut()
            .find(|s| s.base == target || s.mounted.as_ref().is_some_and(|(_, k, _)| *k == target))
            .ok_or_else(denied)?;
        if slot.parent.is_some() && slot.mounted.is_none() {
            return Err(io::Error::from_raw_os_error(libc::EBUSY).into());
        }
        let mut fp = blake3::Hasher::new_derive_key("covalence.mount.v2/fork");
        fp.update(&slot.base.0.to_le_bytes());
        fp.update(&slot.base.1.to_le_bytes());
        fp.update(slot.path.as_os_str().as_bytes());
        fp.update(&[0]);
        match at {
            ForkAt::Tree(t) => {
                fp.update(&[0]);
                fp.update(&t.to_bytes());
            }
            ForkAt::Receipt(r) => {
                fp.update(&[1]);
                fp.update(&r);
            }
            ForkAt::Current => {
                fp.update(&[2]);
            }
        }
        let occupying = slot.mounted.as_ref().map(|s| s.0);
        let (child, local) = self.auth.run_seeded(
            key,
            *fp.finalize().as_bytes(),
            |local| {
                let name = slot
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(denied)?;
                reserve(name, local)
            },
            |seed| {
                let child = WorkspaceId(seed[..16].try_into().unwrap());
                if child == parent || child.0 == [0; 16] {
                    return Err(io::Error::other("invalid child allocation").into());
                }
                if occupying.is_some_and(|w| w != child) {
                    return Err(io::Error::from_raw_os_error(libc::EBUSY).into());
                }
                create(child, seed)?;
                Ok(child.0)
            },
        )?;
        let child = WorkspaceId(child);
        self.auth.authorize(uid)?;
        if let Some((current, _, mounted)) = &slot.mounted {
            if *current != child {
                return Err(io::Error::from_raw_os_error(libc::EBUSY).into());
            }
            let open = mounted.root_opener();
            drop(slots);
            return Ok((u128::from_be_bytes(child.0), open()?));
        }
        // Ordinary clients cannot rename a validated slot or change mount topology.
        if identity(&File::open(&slot.path)?)? != slot.base {
            return Err(io::Error::from_raw_os_error(libc::ESTALE).into());
        }
        let (backend, fence) = bind(child, local)?;
        // Placement already serializes forks. A collector or policy writer
        // can take the SQLite lock between the fork commit and slot cleanup.
        self.auth.clear_busy(
            slot.path.as_os_str().as_bytes(),
            crate::replay::JOURNAL_WAIT,
        )?;
        let mounted = ChildMount::start(backend, &slot.path, &slot.socket, uid, self.gid, fence)?;
        let open = mounted.root_opener();
        slot.mounted = Some((child, mounted.identity(), mounted));
        slot.parent = Some(parent);
        drop(slots);
        Ok((u128::from_be_bytes(child.0), open()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_rejects_ambiguous_paths_and_privileged_or_shared_uids() {
        for path in ["relative", "/../", "/proc/self", "/proc/self/.."] {
            assert_eq!(
                trusted(Path::new(path)).unwrap_err().raw_os_error(),
                Some(libc::EACCES)
            );
        }
        for uid in [0, u32::MAX, rustix::process::geteuid().as_raw()] {
            assert_eq!(
                client_uid(uid).unwrap_err().raw_os_error(),
                Some(libc::EACCES)
            );
        }
    }

    #[test]
    fn graceful_release_trace() {
        // The registration owns a real descriptor; an unsuccessful transition
        // must retain that same resource rather than construct a new service.
        use std::os::fd::AsRawFd;
        let lease = File::open("/dev/null").unwrap();
        let original = lease.as_raw_fd();
        let mut registered = Some(lease);
        let db = tempfile::tempdir().unwrap();
        let parent = WorkspaceId([1; 16]);
        let child = WorkspaceId([41; 16]);
        let auth = Authority::open(db.path(), WorkspaceId([2; 16]), parent).unwrap();
        auth.initial_policy(1000).unwrap();
        let writer =
            covalence_lib_sqlite::Connection::open(db.path().join("broker-v2.sqlite")).unwrap();
        let lock = |available: bool| {
            if !writer.is_autocommit() {
                writer.execute_batch("ROLLBACK").unwrap();
            }
            if !available {
                writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            }
        };
        for row in include_str!("../formal/release.tsv").lines() {
            let cells: Vec<_> = row.split('\t').collect();
            let [held, ticket, prep, clear, expected, live, ack] = cells[..] else {
                panic!("{row}")
            };
            lock(prep == "true");
            let result = Release::reply((|| {
                if registered.is_some() {
                    let detached = take_released(
                        &mut registered,
                        || auth.prepare_release(parent, 1000, child, b"slot"),
                        |lease| {
                            assert_eq!(lease.as_raw_fd(), original);
                            if held == "true" || ticket == "true" {
                                Err(io::Error::from_raw_os_error(libc::EBUSY))
                            } else {
                                Ok(())
                            }
                        },
                    )?;
                    if detached.is_none() {
                        return Ok(Release::StillMounted);
                    }
                } else if auth.busy_slot(parent, 1000, child)?.is_none() {
                    return Err(io::Error::from_raw_os_error(libc::ENOENT));
                }
                lock(clear == "true");
                auth.clear_busy(b"slot", Duration::ZERO)?;
                Ok(Release::Complete)
            })());
            assert_eq!(
                result.err().map(|e| e.raw_os_error().unwrap()),
                match expected {
                    "OK" => None,
                    "EBUSY" => Some(libc::EBUSY),
                    "EAGAIN" => Some(libc::EAGAIN),
                    "ENOENT" => Some(libc::ENOENT),
                    _ => panic!("{row}"),
                }
            );
            assert_eq!(registered.is_some(), live.parse::<bool>().unwrap());
            assert_eq!(
                auth.busy_slot(parent, 1000, child).unwrap().is_some(),
                ack.parse::<bool>().unwrap(),
                "{row}"
            );
        }
    }
}
