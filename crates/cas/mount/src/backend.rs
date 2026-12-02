//! Checked tree reads and fenced workspace operations used by a Linux mount.
//!
//! Portable tree and delta handles use `Cid32`. Convert a filesystem `Cid<Bdasl>`
//! losslessly with `cast()`; on input, check the profile, CID format and object
//! type before use. A root alone does not identify the tree profile.

use std::{fmt, io};

use covalence_lib_cid::Cid32;

/// Linux inode number; the pinned root is always 1.
pub type Inode = u64;

/// A raw-name page and the directory version observed while reading it.
pub struct DirectoryPage {
    /// Equal versions on a pinned directory imply the same ordered names.
    /// `None` means only exact raw-name continuations are supported.
    pub version: Option<u64>,
    /// Entries in strict byte order, with the same contract as [`Backend::readdir`].
    pub entries: Vec<(Vec<u8>, Node)>,
}
// Linux FUSE dirent hint used by libfuse for entries without an allocated inode.
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub(crate) const UNKNOWN_INODE: Inode = u32::MAX as Inode;
/// Nonzero idempotency key supplied by the caller.
pub type RequestId = [u8; 16];
/// Backend-issued workspace identifier; zero denotes an immutable tree without a workspace.
pub type WorkspaceId = u128;
/// Identifier of the candidate source-tree encoding used for portable mounts.
pub const SOURCE_PROFILE: &str = "vc.cov.fs.x1.source.c20.f10";
/// Identifier of the opt-in timestamp tree encoding.
pub const TIMESTAMP_PROFILE: &str = "vc.cov.fs.x2.times.c20.f10";
/// The timestamp profile with 32 KiB file leaves.
pub const TIMESTAMP_32K_PROFILE: &str = "vc.cov.fs.x2.times.c15.f10";
/// Identifier of the single-owner worker profile with exact permission bits.
pub const WORKER_PROFILE: &str = "vc.cov.fs.x3.worker.c20.f10";
/// Identifier reserved for volatile test fixtures, not a source-tree encoding.
pub const MEMORY_PROFILE: &str = "mount.memory.v1";
/// Maximum FUSE dispatcher threads for one mount.
pub const MAX_MOUNT_THREADS: usize = 64;

/// Dispatcher settings for one FUSE mount.
#[derive(Debug, Default, Clone, Copy)]
pub struct SessionConfig {
    pub(crate) n_threads: Option<usize>,
}

impl SessionConfig {
    /// Request a FUSE dispatcher thread count.
    ///
    /// Counts from 1 through [`MAX_MOUNT_THREADS`] are valid with
    /// [`KernelCache::Off`]. Other cache policies accept only four. The Linux
    /// service rejects unsupported counts with `InvalidInput` before mounting.
    pub fn with_n_threads(mut self, n_threads: usize) -> Self {
        self.n_threads = Some(n_threads);
        self
    }
}

/// Entries representable by the source-tree profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Regular file; the flag selects executable mode.
    File(bool),
    /// Directory.
    Directory,
    /// Symbolic link with a byte-string target.
    Symlink,
}

/// Authenticated attributes of one stable inode incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// Mount-local stable identifier.
    pub ino: Inode,
    /// Backend incarnation number, unchanged across rename; it may be constant if inodes are never reused.
    pub generation: u64,
    /// Profiled type and executable bit.
    pub kind: Kind,
    /// Exact worker permissions, or `None` on profiles with projected permissions.
    pub mode: Option<u16>,
    /// Verified length in bytes for files and symlinks.
    pub size: u64,
    /// Access time reported by the backend.
    pub atime: std::time::SystemTime,
    /// Modification time reported by the backend.
    pub mtime: std::time::SystemTime,
    /// Inode change time reported by the backend.
    pub ctime: std::time::SystemTime,
}

/// A timestamp assignment, with omitted fields represented by `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeUpdate {
    /// Sample wall time at the edit.
    Now,
    /// Use the given value exactly.
    Explicit(std::time::SystemTime),
}

/// Overlay bases requested at a single cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// Compare to the fork root.
    Origin,
    /// Compare to the last committed snapshot.
    Previous,
    /// Return both labelled differences.
    Both,
}

/// Required acknowledgement boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// A synthetic acknowledgement for protocol tests only, never a storage guarantee.
    Synthetic,
    /// Synced to this workspace's local journal and spool.
    Local,
    /// Sealed by the hosted authority; never satisfied by a local sync.
    Hosted,
}

/// Inputs to one idempotent snapshot operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// Stable idempotency key.
    pub request_id: RequestId,
    /// Required basis or bases.
    pub basis: Basis,
    /// Required durability acknowledgement.
    pub durability: Durability,
}

/// A delta from a named basis tree to the receipt's result tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overlay {
    /// Root before the delta is applied.
    pub basis: Cid32,
    /// Delta object, not the result tree.
    pub delta: Cid32,
}

/// Retention of the sealed result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    /// Opaque pin identifier assigned by the sealing authority.
    Pin([u8; 16]),
    /// Lease expiry in Unix seconds.
    Lease(u64),
}

/// Immutable result of one cut, including its retention and previous-cursor transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Idempotency key of the original snapshot request.
    pub request_id: RequestId,
    /// Encoding shared by the tree and both overlays.
    pub profile: &'static str,
    /// Cursor version used as the previous basis for this cut.
    pub previous_version: u64,
    /// Committed cursor version, advancing even when the tree did not change.
    pub version: u64,
    /// Achieved acknowledgement boundary, not merely a requested policy.
    pub durability: Durability,
    /// Retention claim for the result.
    pub retention: Retention,
    /// Last sequence included in this cut.
    pub cut: u64,
    /// Complete result tree.
    pub tree: Cid32,
    /// Origin-basis pair, when requested.
    pub origin: Option<Overlay>,
    /// Previous-basis pair, when requested.
    pub previous: Option<Overlay>,
}

/// Outcome of submitting or retrying the identical snapshot request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The requested durability condition was met.
    Sealed(Box<Receipt>),
    /// This cut is captured but has not reached the requested acknowledgement boundary.
    Pending {
        /// Last revision included in the frozen cut, stable across retries.
        cut: u64,
        /// Deadline for retrying the original request, in Unix seconds.
        retry_before: u64,
    },
}

/// Identity and state visible to the bound mount capability.
#[derive(Debug, Clone, Copy)]
pub struct Info {
    /// Identifier of the bound workspace, or zero for an immutable origin.
    pub workspace_id: WorkspaceId,
    /// Encoding of the pinned origin and workspace trees.
    pub profile: &'static str,
    /// Pinned fork basis.
    pub origin: Cid32,
    /// Ordered workspace revision.
    pub revision: u64,
    /// False for an immutable mount.
    pub writable: bool,
}

/// Authorized starting point for an independent workspace and previous cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkAt {
    /// Retained tree in the bound mount's profile.
    Tree(Cid32),
    /// Committed snapshot identified by its original request in this workspace.
    Receipt(RequestId),
    /// Capture the live workspace before starting the child.
    Current,
}

/// One ordered edit with raw slash-separated paths relative to the workspace root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit<'a> {
    /// Create or replace file contents with inline bytes.
    Put(&'a [u8], &'a [u8]),
    /// Remove a path.
    Remove(&'a [u8]),
    /// Move the first path to the second.
    Rename(&'a [u8], &'a [u8]),
    /// Change a regular file's executable bit.
    SetExecutable(&'a [u8], bool),
    /// Create a symlink at the first path with the second byte string as its target.
    Symlink(&'a [u8], &'a [u8]),
    /// Create an empty directory.
    Mkdir(&'a [u8]),
    /// Attach a checked file object at a path, with the given executable bit.
    Attach(&'a [u8], Cid32, bool),
}

/// An atomic edit batch bound to an idempotency key and workspace revision.
#[derive(Debug, Clone, Copy)]
pub struct Apply<'a> {
    /// Nonzero caller idempotency key.
    pub request_id: RequestId,
    /// Compare against this revision before applying any edit.
    pub expected_revision: u64,
    /// Ordered edits to commit together in one revision.
    pub edits: &'a [Edit<'a>],
}

/// Control failure before transport-specific error conversion.
#[derive(Debug)]
pub enum ControlError {
    /// A known request ID was reused with different inputs.
    RequestMismatch,
    /// A different request already owns the unfinished cut.
    Busy {
        /// Request to resume.
        pending: RequestId,
    },
    /// The workspace revision no longer matches the edit precondition.
    Conflict {
        /// Revision requested by the caller.
        expected: u64,
        /// Revision observed by the backend.
        actual: u64,
    },
    /// The supplied link is absent or does not identify eligible file content.
    InvalidLink(Cid32),
    /// The writer fence no longer authorizes this caller.
    Fenced,
    /// The operation exceeded an allotted resource budget.
    Budget,
    /// The retention or retry window has expired.
    Expired,
    /// Spool or journal space was exhausted.
    NoSpace,
    /// The backend cannot fulfill this operation or its requested policy.
    Unsupported,
    /// A provider, transport or filesystem operation failed.
    Io(io::Error),
}

impl From<io::Error> for ControlError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestMismatch => write!(fmt, "request ID reused with different inputs"),
            Self::Busy { pending } => write!(fmt, "snapshot {pending:02x?} is unfinished"),
            Self::Conflict { expected, actual } => {
                write!(fmt, "expected revision {expected}, found {actual}")
            }
            Self::InvalidLink(link) => write!(fmt, "invalid file link: {link}"),
            Self::Fenced => write!(fmt, "writer fence is stale"),
            Self::Budget => write!(fmt, "resource budget exhausted"),
            Self::Expired => write!(fmt, "request expired"),
            Self::NoSpace => write!(fmt, "no storage space available"),
            Self::Unsupported => write!(fmt, "unsupported control or policy"),
            Self::Io(error) => error.fmt(fmt),
        }
    }
}

impl std::error::Error for ControlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Backend bound to one principal, pinned root, workspace and writer fence.
///
/// Each mutation must check the bound grant and writer fence atomically with
/// the edit or commit. An earlier successful [`Backend::info`] is not authority
/// for a later operation. Recheck authority before returning a recorded result.
/// Reads must not expose provisional bytes. Only verified absence maps to `ENOENT`.
/// Inode numbers cannot be recycled while a lookup or open handle survives.
///
/// Durable replay binds a workspace's request ID to the operation and all its
/// logical inputs, including expected revision, ordered edits or snapshot
/// options. Reject changed inputs with [`ControlError::RequestMismatch`]. A
/// local snapshot commits the receipt, retention and previous-cursor advance
/// together. A transport's in-memory reply table cannot provide either guarantee.
pub trait Backend: Send + Sync + 'static {
    /// Kernel caching contract explicitly granted by this backend for this mount.
    ///
    /// A revocable read grant uses [`KernelCache::Off`], or a verified
    /// exclusive writer lease with [`KernelCache::Delegated`].
    fn kernel_cache(&self) -> KernelCache {
        KernelCache::Off
    }
    /// Configure the FUSE session for this mount.
    ///
    /// The dispatcher count defaults to eight with [`KernelCache::Off`] and
    /// four with other policies. The Linux service also reads
    /// `COVALENCE_CAS_MOUNT_THREADS`. An explicit count takes precedence over
    /// a valid environment value. Invalid environment values prevent startup.
    fn session_config(&self) -> SessionConfig {
        SessionConfig::default()
    }
    /// Remaining checked publication window for delegated kernel metadata.
    ///
    /// Return zero on a closed gate, unknown clock or expired lease. This
    /// check must use the same mount identity as the filesystem callbacks.
    fn metadata_window(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// Optionally prepare a local-only lookup or getattr under a publication guard.
    /// Scope the guard to this thread and mount. The final release covers the
    /// prepared attributes, verified absence and lookup errors.
    fn metadata_observation(&self) -> io::Result<Option<Box<dyn MetadataObservation + '_>>> {
        Ok(None)
    }
    /// Report whether the principal's read grant can be removed during the mount.
    ///
    /// Keep the default for revocable or externally administered grants. A backend
    /// may return false only when its read grant lasts for the mount's lifetime.
    fn grant_can_be_revoked(&self) -> bool {
        true
    }
    /// Create an independent live fence probe for a leased kernel cache.
    fn kernel_fence_probe(&self) -> io::Result<Box<dyn FnMut() -> io::Result<()> + Send>> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Return supported controls: bit 0 fork, bit 1 apply, bit 2 snapshot.
    fn control_caps(&self) -> u64 {
        0
    }
    /// Create or replay an independent workspace; resolving and mounting its ID is separate.
    fn fork(&self, _request_id: RequestId, _at: ForkAt) -> Result<u64, ControlError> {
        Err(ControlError::Unsupported)
    }
    /// Return v2 controls backed by a durable replay authority and their retry horizon in seconds.
    fn durable_controls(&self) -> (u64, u64) {
        (0, 0)
    }
    /// Bind the destination to an approved slot, durably fork, and open its mounted root.
    #[cfg(target_os = "linux")]
    fn fork_mounted(
        &self,
        _uid: u32,
        _id: RequestId,
        _at: ForkAt,
        _destination: (u64, u64),
    ) -> Result<(WorkspaceId, std::fs::File), ControlError> {
        Err(ControlError::Unsupported)
    }
    /// Reauthorize and replay a durable, content-bound snapshot in the v2 request namespace.
    fn durable_snapshot(&self, _uid: u32, _request: Snapshot) -> Result<Outcome, ControlError> {
        Err(ControlError::Unsupported)
    }
    /// Release a direct child's mount after its clients close their descriptors.
    /// Reserve `EBUSY` for a still-mounted child with a durable retry acknowledgement.
    /// Report contention in authority or journal checks as `EAGAIN`.
    fn release_child(&self, _uid: u32, _child: WorkspaceId) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
    }
    /// Check the live child grant and its original writer fence immediately
    /// before redeeming a mounted-child delivery ticket.
    fn authorize_child_handoff(&self, _uid: u32, _child: WorkspaceId) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    /// Collect expired replay records during idle service time.
    fn collect_replay(&self) -> io::Result<()> {
        Ok(())
    }
    /// Commit a bounded edit batch atomically, or return the recorded replay outcome.
    fn apply(&self, _request: Apply<'_>) -> Result<u64, ControlError> {
        Err(ControlError::Unsupported)
    }
    /// Validate the session's live grant and return its current mount information.
    ///
    /// Check the bound principal's grant and, for a writer, its original fence
    /// on every call, even when all metadata is unchanged. Deny a revoked grant
    /// (`EACCES`) or stale fence (`ESTALE`); never rebind to a replacement fence.
    /// Transports must perform this check before serving cached results,
    /// redeeming tickets or handing out the mount root. The mount calls this
    /// again after preparing data, at the point it authorizes the reply.
    fn info(&self) -> io::Result<Info>;

    /// Check an ordinary read. A backend may use a bounded, fenced admission here;
    /// data replies, mutations, synchronization, controls and handoffs use fresh `info`.
    fn read_info(&self) -> io::Result<Info> {
        self.info()
    }
    /// Authorize handing out a new descriptor or redeeming a ticket for this bound mount.
    ///
    /// Check the bound principal and authority live, without relying on a read lease or a
    /// previous `info` call. An unavailable authority must deny the handoff. Backends
    /// without an explicit policy do not support handoff.
    fn authorize_handoff(&self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Resolve a single raw name and atomically acquire one lookup reference on success.
    fn lookup(&self, parent: Inode, name: &[u8]) -> io::Result<Node>;
    /// Release `nlookup` references from successful lookup or create replies, including transient lookups.
    fn forget(&self, ino: Inode, nlookup: u64);
    /// Read verified attributes by stable inode, including unlinked open files.
    fn getattr(&self, ino: Inode) -> io::Result<Node>;
    /// Read attributes and, when available from the same observation, link status.
    ///
    /// `None` asks the mount to query link status separately.
    fn getattr_with_link(&self, ino: Inode) -> io::Result<(Node, Option<bool>)> {
        Ok((self.getattr(ino)?, None))
    }
    /// Return the inode's current namespace parent without taking a reference.
    ///
    /// The root is its own parent. Return `None` only for a verified detached
    /// inode, including a held target replaced by rename. Observe committed
    /// POSIX edits and control batches alike. Denial, unknown inodes and
    /// unavailable evidence are errors, not proof of detachment.
    /// `Some(u32::MAX.into())` denotes a verified parent with no allocated identity.
    fn parent(&self, ino: Inode) -> io::Result<Option<Inode>> {
        if ino == 1 {
            self.getattr(ino)?;
            Ok(Some(ino))
        } else {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
    /// Report whether this inode is currently linked into the namespace.
    ///
    /// Return `false` only for a verified detached inode. A backend that knows
    /// link status without knowing the current parent may override this query.
    fn is_linked(&self, ino: Inode) -> io::Result<bool> {
        self.parent(ino).map(|parent| parent.is_some())
    }
    /// Report a linked directory's count, or the Linux unknown count of one.
    ///
    /// Writable workspace backends count the directory entry, dot, and each
    /// immediate subdirectory's dot-dot from one observation. They return
    /// zero if the directory has detached since its attributes were read.
    fn directory_link_count(&self, _ino: Inode) -> io::Result<u32> {
        Ok(1)
    }
    /// Return at most `limit` unpinned entries in byte order, strictly after `after`, excluding dot entries.
    /// Entries with no allocated identity may report `ino = u32::MAX.into()` and `generation = 0`.
    /// Use [`Backend::lookup`] to acquire an identity for inode operations.
    fn readdir(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<Vec<(Vec<u8>, Node)>>;
    /// Read a page, checking `expected` before enumerating any entries.
    ///
    /// Return `ESTALE` on mismatch. Compare and read from one observation;
    /// never reuse a version for different names during a directory open.
    fn directory_page(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<u64>,
    ) -> io::Result<DirectoryPage> {
        if expected.is_some() {
            return Err(io::Error::from_raw_os_error(116)); // Linux ESTALE
        }
        Ok(DirectoryPage {
            version: None,
            entries: self.readdir(ino, after, limit)?,
        })
    }
    /// Pin this inode until the matching close, independent of its path.
    fn open(&self, ino: Inode, write: bool) -> io::Result<()>;
    /// Drop one open reference.
    fn close(&self, ino: Inode);
    /// Return only verified bytes or bytes in this private workspace.
    ///
    /// Determine EOF using the authenticated size of the same file version as
    /// the bytes. Clamp the request to that size before asking for an exact
    /// range; an out-of-bounds error or a short provider reply is not EOF.
    /// A scoped cache miss may fetch a referenced block lazily. If it is still
    /// missing, return `EIO`, not `ENOENT` or an empty read. Preserve `EACCES`
    /// for denial; do not retry integrity or I/O failures as misses. A
    /// provider's assurance without verified bytes or a verified range proof
    /// does not satisfy this contract.
    fn read(&self, ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>>;
    /// Optionally prepare and release a direct read as one authority operation.
    ///
    /// Used with kernel caching off. The backend must authorize upstream access before
    /// fetching protected bytes and take a fresh release decision after preparation.
    /// The returned information must carry the mount identity checked by that decision.
    fn read_direct(&self, _ino: Inode, _offset: u64, _size: u32) -> io::Result<(Vec<u8>, Info)> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Whether the mount may delegate direct reads to [`Self::read_direct`].
    fn releases_direct_reads(&self) -> bool {
        false
    }

    /// Return the uninterpreted link target.
    fn readlink(&self, ino: Inode) -> io::Result<Vec<u8>>;
    /// Exclusively create an entry with one lookup reference and optionally one open reference.
    ///
    /// `Some(write)` creates and opens a regular file in the same atomic edit;
    /// do not open it again. `target` is present only for symlinks. On failure
    /// neither the entry nor any reference is installed.
    fn create(
        &self,
        parent: Inode,
        name: &[u8],
        kind: Kind,
        target: Option<&[u8]>,
        open: Option<bool>,
    ) -> io::Result<Node>;
    /// Write one ordered edit and return bytes written.
    fn write(&self, ino: Inode, offset: u64, bytes: &[u8]) -> io::Result<u32>;

    /// Create with the worker profile's already-masked permissions in the create transaction.
    fn create_with_mode(
        &self,
        _parent: Inode,
        _name: &[u8],
        _kind: Kind,
        _target: Option<&[u8]>,
        _open: Option<bool>,
        _mode: u16,
    ) -> io::Result<Node> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Atomically apply a worker profile attribute request, including all nine permission bits.
    fn setattr_with_mode(
        &self,
        _ino: Inode,
        _size: Option<u64>,
        _mode: Option<u16>,
        _atime: Option<TimeUpdate>,
        _mtime: Option<TimeUpdate>,
    ) -> io::Result<Node> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Apply an accepted attribute edit, with both values absent for a ctime-only touch.
    fn setattr(&self, ino: Inode, size: Option<u64>, executable: Option<bool>) -> io::Result<Node>;
    /// Apply an attribute edit including optional timestamp assignments atomically.
    fn setattr_with_times(
        &self,
        ino: Inode,
        size: Option<u64>,
        executable: Option<bool>,
        atime: Option<TimeUpdate>,
        mtime: Option<TimeUpdate>,
    ) -> io::Result<Node> {
        if atime.is_some() || mtime.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.setattr(ino, size, executable)
    }
    /// Atomically rename an entry; reject replacement when `no_replace` is true.
    fn rename(
        &self,
        parent: Inode,
        name: &[u8],
        dest: Inode,
        new_name: &[u8],
        no_replace: bool,
    ) -> io::Result<()>;
    /// Remove an entry; `directory` selects rmdir semantics.
    fn unlink(&self, parent: Inode, name: &[u8], directory: bool) -> io::Result<()>;
    /// Sync file contents and reopen metadata, or namespace edits for a directory.
    fn fsync(&self, ino: Inode, directory: bool) -> io::Result<()>;
    /// Capture one cut or replay this request's recorded result.
    fn snapshot(&self, _request: Snapshot) -> Result<Outcome, ControlError> {
        Err(ControlError::Unsupported)
    }
}

/// One lookup or getattr preparation with a live check before reply.
pub trait MetadataObservation {
    /// Verify that the mount may still release the prepared observation.
    fn release(&mut self) -> io::Result<()>;
}

/// Kernel cache authority for a single-principal mount.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KernelCache {
    /// Zero metadata TTL and direct I/O; this is not an mmap revocation guarantee.
    #[default]
    Off,
    /// An immutable local tree whose read grant lasts for the entire mount.
    Immutable,
    /// Exclusive local workspace with a mount-long read grant.
    ///
    /// All external mutations enter via its control engine. A separate lease
    /// guards the workspace's writer fence.
    Workspace(std::time::Duration),
    /// Direct I/O with bounded metadata publication under a revocable lease.
    ///
    /// Requires kernel epoch invalidation. Private page fills continue to use
    /// the revocable page sweeper. The backend closes admission before stop.
    Delegated(std::time::Duration),
}

impl KernelCache {
    /// Reject kernel caching for a revocable broker grant.
    ///
    /// A broker policy change need not change the workspace's writer fence.
    pub fn require_broker_off(self) -> io::Result<()> {
        match self {
            Self::Off => Ok(()),
            Self::Workspace(_) | Self::Immutable | Self::Delegated(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "kernel caching is not supported with a broker domain",
            )),
        }
    }
}
