//! Identifiers, requests and results shared by the mount, the local journal
//! and the hosted finalizer.

use std::{fmt, time::SystemTime};

use covalence_cas_vfs::{Path, Profile};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;

/// A stable inode number. The root directory is [`ROOT`]. A workspace never
/// reuses a number, so a number names one inode for the workspace's life.
pub type Ino = u64;

/// The inode number of a workspace's root directory.
pub const ROOT: Ino = 1;

/// The generation reported with every inode. Numbers are never reused, so it
/// is constant.
pub const GENERATION: u64 = 1;

/// A caller's idempotency key: 16 bytes, not all zero.
///
/// The same ID with the same request replays the recorded result, even after
/// later edits and daemon restarts. The same ID with a different request
/// fails with [`Error::RequestMismatch`](crate::Error::RequestMismatch).
pub type RequestId = [u8; 16];

/// A workspace's identity: 16 bytes, shown as 32 hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspaceId(pub [u8; 16]);

impl WorkspaceId {
    /// The ID as 32 lowercase hex digits.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }

    /// The ID written as 32 hex digits, if `text` is one.
    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes = unhex(text)?;
        Some(WorkspaceId(bytes.try_into().ok()?))
    }

    /// The ID of `number`: 8 zero bytes, then `number` big-endian.
    ///
    /// ```
    /// use covalence_cas_workspace::WorkspaceId;
    /// let id = WorkspaceId::from_u64(7);
    /// assert_eq!(id.to_u64(), Some(7));
    /// assert_eq!(WorkspaceId([1; 16]).to_u64(), None);
    /// ```
    pub fn from_u64(number: u64) -> Self {
        let mut id = [0; 16];
        id[8..].copy_from_slice(&number.to_be_bytes());
        WorkspaceId(id)
    }

    /// The number this ID is the [`WorkspaceId::from_u64`] of, if it is one.
    pub fn to_u64(&self) -> Option<u64> {
        let (zeros, number) = self.0.split_at(8);
        zeros
            .iter()
            .all(|&byte| byte == 0)
            .then(|| u64::from_be_bytes(number.try_into().expect("8 bytes")))
    }
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WorkspaceId({self})")
    }
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The bytes of hex `text`, if it is hex of whole bytes.
pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// What an inode is, in the source-tree profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A regular file, executable or not.
    File {
        /// Whether the file is executable.
        executable: bool,
    },
    /// A directory.
    Directory,
    /// A symbolic link with a byte-string target.
    Symlink,
}

/// The attributes of one inode, as the workspace sees them now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    /// The inode number.
    pub ino: Ino,
    /// The inode's generation, always [`GENERATION`].
    pub generation: u64,
    /// The inode's kind and executable bit.
    pub kind: Kind,
    /// Exact nine-bit permissions under the worker profile; older profiles project from kind.
    pub mode: Option<u16>,
    /// The length in bytes of a file or of a symlink's target; 0 for a
    /// directory.
    pub size: u64,
    /// Access time for the timestamp profile; modification time for the source profile.
    pub atime: SystemTime,
    /// Local data modification time, or Unix epoch for untouched source entries.
    pub mtime: SystemTime,
    /// Local inode change time, or Unix epoch for untouched source entries.
    pub ctime: SystemTime,
}

/// A requested inode timestamp update. `None` at the call site means omit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeUpdate {
    /// Use the transaction's wall time, shared by both fields.
    Now,
    /// Use an exact timestamp supplied by the caller.
    Explicit(covalence_cas_vfs::Timestamp),
}

/// Information about a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// The workspace's ID.
    pub id: WorkspaceId,
    /// The profile every tree of the workspace is read and written under.
    pub profile: Profile,
    /// The tree the workspace started from.
    pub origin: Cid<Bdasl>,
    /// The last revision: the number of successful edits and edit batches.
    pub revision: u64,
    /// Whether the workspace accepts edits.
    pub writable: bool,
    /// The tree of the last committed snapshot, or the origin if none.
    pub previous: Cid<Bdasl>,
    /// The version of the previous-snapshot cursor: 0 at the origin, plus
    /// one for each committed snapshot.
    pub version: u64,
    /// The writer fence this process holds.
    pub fence: u64,
}

/// The final durable revision of a retired local writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriterCutoff {
    /// The workspace whose journal was retired.
    pub workspace: WorkspaceId,
    /// The authority's request to close this writer.
    pub request: RequestId,
    /// The retired journal fence, local to this store.
    pub fence: u64,
    /// The revision that was synced before retirement.
    pub revision: u64,
}

/// The bases a snapshot compares its tree with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Basis {
    /// The workspace's origin tree.
    Origin,
    /// The last committed snapshot, or the origin if none.
    Previous,
    /// Both, from the same cut.
    Both,
}

impl Basis {
    pub(crate) fn code(self) -> i64 {
        match self {
            Basis::Origin => 0,
            Basis::Previous => 1,
            Basis::Both => 2,
        }
    }

    pub(crate) fn from_code(code: i64) -> Option<Self> {
        [Basis::Origin, Basis::Previous, Basis::Both]
            .into_iter()
            .find(|basis| basis.code() == code)
    }

    /// Whether this asks for the origin overlay.
    pub fn origin(self) -> bool {
        matches!(self, Basis::Origin | Basis::Both)
    }

    /// Whether this asks for the previous overlay.
    pub fn previous(self) -> bool {
        matches!(self, Basis::Previous | Basis::Both)
    }
}

/// The acknowledgement a snapshot request waits for. The caller chooses
/// it, and a receipt never claims a different class than was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Durability {
    /// [`DurabilityClass::LocalJournal`]: the whole closure of the tree and
    /// overlays, bases included, is in this node's block store, checked
    /// block by block and structurally, and retained there. If the
    /// workspace's origin is not local yet, the request first copies it
    /// from the upstream store; if a block cannot be copied, the request
    /// fails before its cut is taken.
    Local,
    /// [`DurabilityClass::LocalDeltaOnRetainedBasis`]: the blocks this
    /// workspace wrote, and attached objects, are local and checked; the
    /// unchanged rest of the origin may be only upstream, kept by the
    /// retention claim named at creation
    /// ([`Store::create_with`](crate::Store::create_with)). Copies nothing
    /// of the origin. A workspace without a claim refuses it before the
    /// cut.
    LocalDeltaOnRetainedBasis,
    /// The hosted authority has sealed the closures and committed the
    /// receipt. Only the hosted finalizer can satisfy it; a local sync never
    /// does.
    Hosted,
}

impl Durability {
    pub(crate) fn code(self) -> i64 {
        match self {
            Durability::Local => 0,
            Durability::Hosted => 1,
            Durability::LocalDeltaOnRetainedBasis => 2,
        }
    }

    pub(crate) fn from_code(code: i64) -> Option<Self> {
        [
            Durability::Local,
            Durability::Hosted,
            Durability::LocalDeltaOnRetainedBasis,
        ]
        .into_iter()
        .find(|durability| durability.code() == code)
    }

    /// Whether the local journal and block store finalize it, without the
    /// hosted authority.
    pub fn is_local(self) -> bool {
        !matches!(self, Durability::Hosted)
    }
}

/// One idempotent snapshot request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SnapshotRequest {
    /// The idempotency key.
    pub request_id: RequestId,
    /// The bases to compare with.
    pub basis: Basis,
    /// The acknowledgement to wait for.
    pub durability: Durability,
}

/// One labelled overlay: a delta whose basis is `basis`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Overlay {
    /// The exact tree the delta applies to.
    pub basis: Cid<Bdasl>,
    /// The delta record, whose result is the
    /// snapshot's tree.
    pub delta: Cid<Bdasl>,
}

/// The durability a receipt attests: exactly the class its request asked
/// for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DurabilityClass {
    /// Synced to the writer node's journal, with the whole closure local,
    /// checked and retained: restorable from this node alone
    /// ([`Closure::Local`]).
    LocalJournal,
    /// Synced to the writer node's journal; what the workspace wrote and
    /// attached is local and checked, and the unchanged rest of the origin
    /// rests on a named retention claim ([`Closure::RetainedBasis`]). Not
    /// restorable from this node alone.
    LocalDeltaOnRetainedBasis,
    /// Committed by the hosted authority.
    Hosted,
}

/// What a receipt's closure rests on: where every block of its tree and
/// overlays, and of their bases, can be read.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Closure {
    /// The receipt is [`DurabilityClass::LocalJournal`]: every block is in
    /// this node's block store, was checked against its CID, and the trees
    /// and files are structurally valid. `copied_blocks` and `copied_bytes`
    /// are what this request copied from the upstream store to make that
    /// so, as this process saw it: the origin's closure on the first local
    /// request of a workspace, nothing after.
    Local {
        /// Blocks copied into the local store by this commit.
        copied_blocks: u64,
        /// Their total length in bytes.
        copied_bytes: u64,
    },
    /// The receipt is [`DurabilityClass::LocalDeltaOnRetainedBasis`]: the
    /// blocks this workspace wrote, and every attached object, are in this
    /// node's block store and were checked. Unchanged blocks of the origin
    /// may be only upstream, where the retention claim `claim` (a seal or
    /// pin of the origin, named at creation) keeps them.
    RetainedBasis {
        /// The upstream retention claim on the origin's closure.
        claim: String,
    },
    /// The hosted authority's seal covers the closure.
    Hosted,
}

/// The immutable result of a committed snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// The workspace the snapshot was taken of.
    pub workspace: WorkspaceId,
    /// The request that took it.
    pub request_id: RequestId,
    /// The profile of `tree` and of both overlays.
    pub profile: Profile,
    /// The complete, directly mountable tree at the cut.
    pub tree: Cid<Bdasl>,
    /// The overlay from the origin, if requested.
    pub origin: Option<Overlay>,
    /// The overlay from the previous snapshot (the origin before the first),
    /// if requested.
    pub previous: Option<Overlay>,
    /// The last workspace revision the snapshot includes.
    pub cut: u64,
    /// The cursor version of the previous basis.
    pub previous_version: u64,
    /// The cursor version this snapshot committed: `previous_version + 1`.
    pub version: u64,
    /// What the receipt attests.
    pub durability: DurabilityClass,
    /// The name of the pin that retains the tree and overlays. A local pin
    /// is `local/` and the 32 hex digits of the request ID, which is its
    /// 16-byte handle.
    pub pin: String,
    /// Where the closure of the tree and overlays can be read.
    pub closure: Closure,
}

/// Where one snapshot request is in its state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CutState {
    /// The cut is durable: its frozen layer, cut revision and bases are
    /// recorded, and later edits go to the successor layer.
    Captured,
    /// The tree and overlays are built and synced to the block store. They
    /// are a function of the captured cut, so building again gives the same
    /// CIDs.
    Built,
    /// The receipt, its pin and the advanced cursor are committed.
    Committed,
}

impl CutState {
    pub(crate) fn code(self) -> i64 {
        match self {
            CutState::Captured => 0,
            CutState::Built => 1,
            CutState::Committed => 2,
        }
    }

    pub(crate) fn from_code(code: i64) -> Option<Self> {
        [CutState::Captured, CutState::Built, CutState::Committed]
            .into_iter()
            .find(|state| state.code() == code)
    }
}

/// The persistent record of one snapshot request: what a restarted daemon,
/// or the hosted finalizer, resumes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    /// The request's options.
    pub request: SnapshotRequest,
    /// The last workspace revision the cut includes.
    pub revision: u64,
    /// The layer frozen by the cut.
    pub frozen_layer: u64,
    /// The successor layer that took every later edit.
    pub next_layer: u64,
    /// The workspace's origin tree.
    pub origin: Cid<Bdasl>,
    /// The previous-snapshot tree at the cut: the PREVIOUS basis.
    pub previous: Cid<Bdasl>,
    /// The cursor version of `previous`.
    pub previous_version: u64,
    /// Where the request is.
    pub state: CutState,
    /// The tree, once built.
    pub tree: Option<Cid<Bdasl>>,
    /// The origin overlay, once built, if requested.
    pub origin_overlay: Option<Overlay>,
    /// The previous overlay, once built, if requested.
    pub previous_overlay: Option<Overlay>,
    /// What the receipt's closure will rest on, once built for a local
    /// request.
    pub closure: Option<Closure>,
    /// The receipt, once committed.
    pub receipt: Option<Receipt>,
}

/// The state of a workspace's local closure; see
/// [`Workspace::local_closure`](crate::Workspace::local_closure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalClosure {
    /// The origin's closure is in the local block store and was checked,
    /// so a [`Durability::Local`] request copies and checks nothing more.
    pub verified: bool,
    /// The store has an upstream store a [`Durability::Local`] request can
    /// copy the origin's closure from. Without one, the request checks the
    /// local store and fails if a block is missing.
    pub upstream: bool,
    /// The retention claim on the origin, if one was named: what a
    /// [`Durability::LocalDeltaOnRetainedBasis`] request rests on.
    pub retention: Option<String>,
}

/// The result of a snapshot request.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    /// The requested durability is met.
    Committed(Receipt),
    /// The cut is captured, and built if `cut.tree` is set, but the
    /// requested durability is not met yet. Retry the same request.
    Pending(Cut),
}

/// How a built cut is finalized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Commit {
    /// By this node's block store and journal.
    Local,
    /// By the hosted authority, which has committed the cut's receipt and
    /// the cursor advance from `previous_version` to `previous_version + 1`.
    Hosted {
        /// The name of the hosted pin or lease.
        pin: String,
        /// The cursor version the hosted authority committed. It must be
        /// the cut's `previous_version + 1`, else the commit fails with
        /// [`Error::Conflict`](crate::Error::Conflict) and changes nothing.
        version: u64,
    },
}

/// One edit of an [`ApplyRequest`]. Paths are relative to the workspace
/// root.
///
/// Setting an entry replaces whatever is at its path, directories included,
/// and creates missing parent directories, as `covalence_cas_vfs::Tree::edit`
/// does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyEdit {
    /// A file whose content is the existing content link `link`. No bytes
    /// are copied.
    Attach {
        /// Where.
        path: Path,
        /// The content link: a raw chunk or a file index root.
        link: Cid<Bdasl>,
        /// Whether the file is executable.
        executable: bool,
    },
    /// A directory whose content is the existing tree `root`.
    AttachDirectory {
        /// Where.
        path: Path,
        /// The directory's root.
        root: Cid<Bdasl>,
    },
    /// An empty directory.
    Mkdir {
        /// Where.
        path: Path,
    },
    /// A symbolic link.
    Symlink {
        /// Where.
        path: Path,
        /// The link's target bytes.
        target: Bytes,
    },
    /// Set or clear the executable bit of the file at `path`.
    SetExecutable {
        /// Which file.
        path: Path,
        /// Whether it is executable.
        executable: bool,
    },
    /// Move the entry at `from`, with everything under it, to `to`.
    Rename {
        /// The entry to move.
        from: Path,
        /// Its new path.
        to: Path,
    },
    /// Remove the entry at `path` and everything under it.
    Remove {
        /// Which entry.
        path: Path,
    },
}

/// An atomic, idempotent batch of edits: all apply as one revision, or none
/// does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyRequest {
    /// The idempotency key.
    pub request_id: RequestId,
    /// The revision the batch was prepared against.
    pub expected_revision: u64,
    /// The edits, applied in order.
    pub edits: Vec<ApplyEdit>,
}

/// One entry of the ordered operation log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Op {
    /// The revision the operation took.
    pub revision: u64,
    /// The layer it was recorded in.
    pub layer: u64,
    /// What it did: `create`, `write`, `truncate`, `chmod`, `rename`,
    /// `unlink` or `apply`.
    pub op: String,
    /// The inode it changed, if one.
    pub ino: Option<Ino>,
    /// The offset of a write, or the new size of a truncate.
    pub offset: Option<u64>,
    /// The length of a write.
    pub len: Option<u64>,
}
