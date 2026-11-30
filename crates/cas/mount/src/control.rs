//! Fixed-width Linux control frames shared by directory ioctls and the socket.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use covalence_lib_cid::Cid32;
use libc::{
    E2BIG, EACCES, EALREADY, EDQUOT, EINVAL, EIO, ENOTDIR, ENOTTY, EOPNOTSUPP, EOVERFLOW, EROFS,
    ETIMEDOUT,
};

use crate::backend::{
    Apply, Backend, Basis, ControlError, Durability, Edit, ForkAt, Info, MEMORY_PROFILE, Outcome,
    Receipt, RequestId, Retention, SOURCE_PROFILE, Snapshot, TIMESTAMP_PROFILE,
};

/// Size of either direction of every v1 control.
pub const FRAME_SIZE: usize = 512;
/// Socket service verb to register an edit batch (not an ioctl).
pub const REGISTER_BATCH: u32 = 1;
/// Socket service verb to register a directory right (not an ioctl).
pub const REGISTER_DIRECTORY: u32 = 2;
/// A control request or successful reply, with no native-width fields.
pub type Frame = [u8; FRAME_SIZE];
/// Query mode, origin, profile, revision and permitted controls.
pub const GET_INFO: u32 = libc::_IOWR::<Frame>(0xc7, 1) as u32;
/// Create a private workspace from an authorized pinned tree.
pub const FORK: u32 = libc::_IOWR::<Frame>(0xc7, 2) as u32;
/// Apply one registered batch at a required revision.
pub const APPLY: u32 = libc::_IOWR::<Frame>(0xc7, 3) as u32;
/// Capture a cut with explicitly selected overlays and durability.
pub const SNAPSHOT: u32 = libc::_IOWR::<Frame>(0xc7, 4) as u32;
/// Discover v2 controls and read the canonical 16-byte workspace identity.
pub const INFO_V2: u32 = libc::_IOWR::<Frame>(0xc7, 5) as u32;
/// Place or recover a mounted independent workspace using durable replay.
pub const FORK_V2: u32 = libc::_IOWR::<Frame>(0xc7, 6) as u32;
/// Capture or recover a local cut using durable replay.
pub const SNAPSHOT_V2: u32 = libc::_IOWR::<Frame>(0xc7, 7) as u32;
/// Gracefully unmount a direct child using its full workspace identity.
pub const RELEASE_CHILD_V2: u32 = libc::_IOWR::<Frame>(0xc7, 8) as u32;
/// Redeem a mounted child root descriptor over the authenticated socket.
pub const REDEEM_CHILD: u32 = 3;
/// End a mounted child session by its 16-byte workspace ID on the parent socket.
pub const RELEASE_CHILD: u32 = 4;
/// Permission to fork, including from an immutable origin.
pub const CAP_FORK: u64 = 1;
/// Permission to submit private edits.
pub const CAP_APPLY: u64 = 2;
/// Permission to request a snapshot, subject to backend durability policy.
pub const CAP_SNAPSHOT: u64 = 4;
/// Maximum size of a v1 edit batch, including its headers.
pub const MAX_BATCH_BYTES: usize = 65536;

const TICKET_TTL: Duration = Duration::from_secs(60);
const MAX_TICKETS: usize = 64;
const MAX_REQUESTS: usize = 4096;
static NEXT: AtomicU64 = AtomicU64::new(1);
static TICKET_SALT: OnceLock<u64> = OnceLock::new();

fn next() -> Result<u64, i32> {
    if TICKET_SALT.get().is_none() {
        let mut bytes = [0; 8];
        File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut bytes))
            .map_err(errno)?;
        let _ = TICKET_SALT.set(u64::from_le_bytes(bytes));
    }
    loop {
        let seq = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| EOVERFLOW)?;
        let handle = seq ^ TICKET_SALT.get().unwrap();
        if handle != 0 {
            return Ok(handle);
        }
    }
}

fn errno(error: io::Error) -> i32 {
    error.raw_os_error().filter(|code| *code > 0).unwrap_or(EIO)
}

// Authority checks can themselves hit a contended journal. Only the release
// operation may report a live child with a committed retry acknowledgement.
pub(crate) fn release_preflight_errno(code: i32) -> i32 {
    if code == libc::EBUSY {
        libc::EAGAIN
    } else {
        code
    }
}

fn control_errno(error: ControlError) -> i32 {
    match error {
        ControlError::RequestMismatch => EALREADY,
        ControlError::Busy { .. } => libc::EBUSY,
        ControlError::Conflict { .. } => libc::EAGAIN,
        ControlError::InvalidLink(_) => libc::ENOLINK,
        ControlError::Fenced => libc::ESTALE,
        ControlError::Budget => EDQUOT,
        ControlError::Expired => ETIMEDOUT,
        ControlError::NoSpace => libc::ENOSPC,
        ControlError::Unsupported => EOPNOTSUPP,
        ControlError::Io(error) => errno(error),
    }
}

fn zero(bytes: &[u8]) -> Result<(), i32> {
    if bytes.iter().any(|&byte| byte != 0) {
        Err(EINVAL)
    } else {
        Ok(())
    }
}

fn cid(bytes: &[u8]) -> Result<Cid32, i32> {
    let value = Cid32::from_bytes(bytes).map_err(|_| EINVAL)?;
    if value.to_bytes() != bytes {
        return Err(EINVAL);
    }
    Ok(value)
}

fn read_cid(slot: &[u8]) -> Result<Cid32, i32> {
    let len = usize::from(slot[0]);
    let (bytes, padding) = slot[1..].split_at_checked(len).ok_or(EINVAL)?;
    zero(padding)?;
    cid(bytes)
}

fn put_cid(frame: &mut Frame, pos: usize, value: Cid32) {
    let bytes = value.to_bytes();
    frame[pos] = bytes.len() as u8;
    frame[pos + 1..pos + 1 + bytes.len()].copy_from_slice(&bytes);
}

fn get<const N: usize>(frame: &Frame, pos: usize) -> [u8; N] {
    frame[pos..pos + N].try_into().expect("fixed frame field")
}

fn put(frame: &mut Frame, pos: usize, bytes: &[u8]) {
    frame[pos..pos + bytes.len()].copy_from_slice(bytes);
}

fn put_profile(frame: &mut Frame, code: usize, text: usize, profile: &str) -> Result<(), i32> {
    if profile.is_empty()
        || profile.len() > 63
        || !profile.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(EIO);
    }
    let short: u32 = match profile {
        SOURCE_PROFILE => 1,
        MEMORY_PROFILE => 2,
        TIMESTAMP_PROFILE => 3,
        crate::backend::TIMESTAMP_32K_PROFILE => 5,
        crate::backend::WORKER_PROFILE => 4,
        _ => 0,
    };
    put(frame, code, &short.to_le_bytes());
    frame[text] = profile.len() as u8;
    put(frame, text + 1, profile.as_bytes());
    Ok(())
}

fn sealed(
    out: &mut Frame,
    request: Snapshot,
    receipt: &Receipt,
    info: &Info,
    pending: Option<(u64, u64)>,
) -> Result<(), i32> {
    if receipt.origin.is_some() != (request.basis != Basis::Previous)
        || receipt.previous.is_some() != (request.basis != Basis::Origin)
        || receipt.origin.is_some_and(|pair| pair.basis != info.origin)
        || receipt.request_id != request.request_id
        || receipt.profile != info.profile
        || receipt.durability != request.durability
        || receipt.version <= receipt.previous_version
        || pending.is_some_and(|(cut, _)| cut != receipt.cut)
    {
        return Err(EIO);
    }
    put(out, 40, &1u32.to_le_bytes());
    put(out, 48, &receipt.cut.to_le_bytes());
    put_cid(out, 56, receipt.tree);
    for (offset, pair) in [(120, receipt.origin), (248, receipt.previous)] {
        if let Some(pair) = pair {
            put_cid(out, offset, pair.basis);
            put_cid(out, offset + 64, pair.delta);
        }
    }
    put(out, 376, &receipt.version.to_le_bytes());
    put(out, 384, &receipt.previous_version.to_le_bytes());
    put_profile(out, 392, 424, receipt.profile)?;
    let retention = match receipt.retention {
        Retention::Pin(id) => {
            put(out, 400, &id);
            1u32
        }
        Retention::Lease(expiry) => {
            put(out, 400, &expiry.to_le_bytes());
            2u32
        }
    };
    put(out, 396, &retention.to_le_bytes());
    let achieved: u32 = match receipt.durability {
        Durability::Synthetic => 0,
        Durability::Local => 1,
        Durability::Hosted => 2,
    };
    put(out, 416, &achieved.to_le_bytes());
    Ok(())
}

fn path(bytes: &[u8]) -> Result<&[u8], i32> {
    if bytes.len() > 4095
        || bytes.contains(&0)
        || bytes
            .split(|&byte| byte == b'/')
            .any(|part| part.is_empty() || part.len() > 255 || part == b"." || part == b"..")
    {
        return Err(EINVAL);
    }
    Ok(bytes)
}

/// Decode a complete bounded batch without resolving paths or granting access to linked CIDs.
pub fn decode_batch(bytes: &[u8]) -> Result<Vec<Edit<'_>>, i32> {
    if bytes.len() > MAX_BATCH_BYTES {
        return Err(E2BIG);
    }
    let (header, mut rest) = bytes.split_first_chunk::<4>().ok_or(EINVAL)?;
    if header[..2] != [1, 0] {
        return Err(EOPNOTSUPP);
    }
    let count = u16::from_le_bytes([header[2], header[3]]);
    if !(1..=256).contains(&count) {
        return Err(EINVAL);
    }
    let mut edits = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let (head, body) = rest.split_first_chunk::<8>().ok_or(EINVAL)?;
        if head[1] != 0 && !(head[0] == 7 && head[1] == 1) {
            return Err(EINVAL);
        }
        let path_len = usize::from(u16::from_le_bytes([head[2], head[3]]));
        let value_len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
        let (name, body) = body.split_at_checked(path_len).ok_or(EINVAL)?;
        let (value, tail) = body.split_at_checked(value_len).ok_or(EINVAL)?;
        let name = path(name)?;
        edits.push(match head[0] {
            1 => Edit::Put(name, value),
            2 if value.is_empty() => Edit::Remove(name),
            3 => Edit::Rename(name, path(value)?),
            4 if matches!(value, [0] | [1]) => Edit::SetExecutable(name, value[0] != 0),
            5 if !value.is_empty() && value.len() <= 4095 && !value.contains(&0) => {
                Edit::Symlink(name, value)
            }
            6 if value.is_empty() => Edit::Mkdir(name),
            7 => Edit::Attach(name, cid(value)?, head[1] != 0),
            2 | 4 | 5 | 6 => return Err(EINVAL),
            _ => return Err(EOPNOTSUPP),
        });
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(EINVAL);
    }
    Ok(edits)
}

/// Backend-issued workspace identifier and caller-registered mountpoint.
pub type ForkMount = (u64, OwnedFd);

enum Resource {
    Batch(Vec<u8>),
    Destination(File, (u64, u64)),
    Mounted(u128, File),
    Fork(ForkMount),
}

enum Mutation {
    Fork(u64, ForkAt),
    Apply(u64, u64),
    Snapshot(Snapshot),
}

impl Mutation {
    fn parse(cmd: u32, input: &Frame, request_id: RequestId) -> Result<Self, i32> {
        match cmd {
            FORK | FORK_V2 => {
                zero(&input[108..112])?;
                let at = match u32::from_le_bytes(get(input, 104)) {
                    0 => {
                        zero(&input[112..128])?;
                        ForkAt::Tree(read_cid(&input[40..104])?)
                    }
                    1 => {
                        zero(&input[40..104])?;
                        let id = get(input, 112);
                        if id == [0; 16] {
                            return Err(EINVAL);
                        }
                        ForkAt::Receipt(id)
                    }
                    2 if cmd == FORK_V2 => {
                        zero(&input[40..104])?;
                        zero(&input[112..128])?;
                        ForkAt::Current
                    }
                    _ => return Err(EINVAL),
                };
                Ok(Self::Fork(u64::from_le_bytes(get(input, 32)), at))
            }
            APPLY => Ok(Self::Apply(
                u64::from_le_bytes(get(input, 32)),
                u64::from_le_bytes(get(input, 40)),
            )),
            SNAPSHOT | SNAPSHOT_V2 => {
                let basis = match u32::from_le_bytes(get(input, 32)) {
                    1 => Basis::Origin,
                    2 => Basis::Previous,
                    3 => Basis::Both,
                    _ => return Err(EINVAL),
                };
                let durability = match u32::from_le_bytes(get(input, 36)) {
                    0 => Durability::Synthetic,
                    1 => Durability::Local,
                    2 => Durability::Hosted,
                    _ => return Err(EOPNOTSUPP),
                };
                Ok(Self::Snapshot(Snapshot {
                    request_id,
                    basis,
                    durability,
                }))
            }
            _ => Err(ENOTTY),
        }
    }
}

struct Record {
    cmd: u32,
    input: Frame,
    result: Option<Result<Frame, i32>>,
    pending: Option<(u64, u64)>,
}

impl Record {
    fn replay(&mut self, now: impl FnOnce() -> Result<u64, i32>) -> Result<Option<Frame>, i32> {
        if self.result.is_none()
            && let Some((_, deadline)) = self.pending
            && now()? >= deadline
        {
            self.result = Some(Err(ETIMEDOUT));
        }
        self.result.transpose()
    }
}

fn bind_request(records: &mut HashMap<RequestId, Record>, cmd: u32, input: &Frame) {
    records.entry(get(input, 8)).or_insert_with(|| Record {
        cmd,
        input: *input,
        result: None,
        pending: None,
    });
}

#[derive(Default)]
struct State {
    identity: Option<(u128, Cid32, &'static str)>,
    tickets: HashMap<u64, (Instant, Resource)>,
    requests: HashMap<RequestId, Record>,
}

impl State {
    fn expire(&mut self, now: Instant) {
        self.tickets.retain(|_, (expires, _)| *expires > now);
    }

    // One engine lock covers validation, the live decision and one-shot consumption.
    // A denied attempt must not remove a valid ticket or hand out any right.
    fn take_authorized(
        &mut self,
        ticket: u64,
        authorize: impl FnOnce(&Resource) -> Result<(), i32>,
        now: impl FnOnce() -> Instant,
    ) -> Result<Resource, i32> {
        let (deadline, resource) = self.tickets.get(&ticket).ok_or(ETIMEDOUT)?;
        authorize(resource)?;
        let expired = *deadline <= now();
        let resource = self.tickets.remove(&ticket).unwrap().1;
        if expired {
            return Err(ETIMEDOUT);
        }
        Ok(resource)
    }

    fn take_fork(
        &mut self,
        ticket: u64,
        authorize: impl FnOnce() -> Result<(), i32>,
        now: impl FnOnce() -> Instant,
    ) -> Result<ForkMount, i32> {
        let Resource::Fork(result) = self.take_authorized(
            ticket,
            |resource| match resource {
                Resource::Fork(_) => authorize(),
                _ => Err(EINVAL),
            },
            now,
        )?
        else {
            unreachable!()
        };
        Ok(result)
    }
}

/// Control state for one authenticated principal, workspace and writer-fence incarnation.
pub struct Engine {
    pub(crate) cache: Option<Arc<crate::fs::kernel::Cache>>,
    pub(super) uid: u32,
    pub(super) mount: u64,
    backend: Arc<dyn Backend>,
    state: Mutex<State>,
}

impl Engine {
    /// Bind both transports to the same backend and replay table.
    pub fn new(uid: u32, mount: u64, backend: Arc<dyn Backend>) -> Self {
        Self {
            uid,
            cache: None,
            mount,
            backend,
            state: Mutex::default(),
        }
    }

    fn access(
        &self,
        uid: u32,
        mount: u64,
    ) -> Result<(MutexGuard<'_, State>, crate::backend::Info, u64), i32> {
        if (self.uid, self.mount) != (uid, mount) {
            return Err(EACCES);
        }
        if let Some(cache) = &self.cache {
            cache.check_live().map_err(i32::from)?;
        }
        // Leave a FUSE worker available for requests on kernel locks needed by
        // an invalidation on the other worker (including concurrent ioctls).
        let mut state = if self.cache.is_some() {
            self.state.try_lock().map_err(|e| match e {
                std::sync::TryLockError::WouldBlock => libc::EAGAIN,
                std::sync::TryLockError::Poisoned(_) => EIO,
            })?
        } else {
            self.state.lock().map_err(|_| EIO)?
        };
        let info = self.backend.info().map_err(errno)?;
        let current = (info.workspace_id, info.origin, info.profile);
        if *state.identity.get_or_insert(current) != current {
            return Err(libc::ESTALE);
        }
        let mask = if info.writable {
            CAP_FORK | CAP_APPLY | CAP_SNAPSHOT
        } else {
            CAP_FORK
        };
        state.expire(Instant::now());
        Ok((state, info, self.backend.control_caps() & mask))
    }

    fn register(state: &mut State, resource: Resource) -> Result<u64, i32> {
        if state.tickets.len() >= MAX_TICKETS {
            return Err(EDQUOT);
        }
        let handle = next()?;
        state
            .tickets
            .insert(handle, (Instant::now() + TICKET_TTL, resource));
        Ok(handle)
    }

    pub(super) fn authorize_root(&self, uid: u32) -> Result<(), i32> {
        self.access(uid, self.mount).map(drop)?;
        self.authorize_handoff()
    }

    fn authorize_handoff(&self) -> Result<(), i32> {
        self.backend.authorize_handoff().map_err(|error| {
            if error.kind() == io::ErrorKind::Unsupported {
                EOPNOTSUPP
            } else {
                errno(error)
            }
        })
    }

    /// Register a bounded immutable batch for this capability for 60 seconds.
    pub fn register_batch(&self, uid: u32, mount: u64, bytes: Vec<u8>) -> Result<u64, i32> {
        let (mut state, info, caps) = self.access(uid, mount)?;
        if !info.writable {
            return Err(EROFS);
        }
        if caps & CAP_APPLY == 0 {
            return Err(EOPNOTSUPP);
        }
        decode_batch(&bytes)?;
        Self::register(&mut state, Resource::Batch(bytes))
    }

    /// Register a received directory descriptor, not a caller's integer FD number.
    pub fn register_destination(&self, uid: u32, mount: u64, fd: OwnedFd) -> Result<u64, i32> {
        let access = || {
            let (state, _, caps) = self.access(uid, mount)?;
            if (caps | self.backend.durable_controls().0) & CAP_FORK == 0 {
                return Err(EOPNOTSUPP);
            }
            Ok(state)
        };
        drop(access()?);
        let dir = File::from(fd);
        use std::os::unix::fs::MetadataExt;
        // A descriptor on this mount can send GETATTR back to a worker. Release
        // the engine lock during that call and recheck authority before registering.
        let meta = dir.metadata().map_err(errno)?;
        if !meta.is_dir() {
            return Err(ENOTDIR);
        }
        let mut state = access()?;
        Self::register(
            &mut state,
            Resource::Destination(dir, (meta.dev(), meta.ino())),
        )
    }

    pub(super) fn redeem_child(&self, uid: u32, ticket: u64) -> Result<File, i32> {
        let (mut state, _, _) = self.access(uid, self.mount)?;
        if self.backend.durable_controls().0 & CAP_FORK == 0 {
            return Err(EACCES);
        }
        self.authorize_handoff()?;
        state.expire(Instant::now());
        let Resource::Mounted(_, root) = state.take_authorized(
            ticket,
            |resource| {
                let &Resource::Mounted(child, _) = resource else {
                    return Err(EINVAL);
                };
                self.backend
                    .authorize_child_handoff(uid, child)
                    .map_err(errno)?;
                // The child check can block on its own authority. Recheck the
                // parent last; an earlier success is not a delivery permit.
                self.authorize_handoff()
            },
            Instant::now,
        )?
        else {
            unreachable!()
        };
        Ok(root)
    }

    pub(super) fn collect_tickets(&self) -> io::Result<()> {
        if let Ok(mut state) = self.state.try_lock() {
            state.expire(Instant::now());
        }
        self.backend.collect_replay()
    }

    pub(super) fn release_child(&self, uid: u32, child: u128) -> Result<(), i32> {
        let (_state, _, _) = self
            .access(uid, self.mount)
            .map_err(release_preflight_errno)?;
        self.release_authorized(uid, child)
    }

    // The caller holds the same engine lock as fork and ticket redemption. Tickets
    // pin their own root FDs: the kernel sees them as busy until redeemed or expired.
    fn release_authorized(&self, uid: u32, child: u128) -> Result<(), i32> {
        if self.backend.durable_controls().0 & CAP_FORK == 0 {
            return Err(EOPNOTSUPP);
        }
        self.authorize_handoff().map_err(release_preflight_errno)?;
        self.backend.release_child(uid, child).map_err(errno)
    }

    /// Redeem a one-shot ticket to mount a private backend on its registered directory.
    pub fn take_fork(&self, uid: u32, mount: u64, ticket: u64) -> Result<ForkMount, i32> {
        let (mut state, _, caps) = self.access(uid, mount)?;
        if caps & CAP_FORK == 0 {
            return Err(EOPNOTSUPP);
        }
        state.take_fork(ticket, || self.authorize_handoff(), Instant::now)
    }

    /// Dispatch an authenticated native ioctl number and its unmodified input frame.
    ///
    /// Errors are positive Linux errno values; neither transport returns a partial frame.
    #[tracing::instrument(target = "covalence_cas", name = "cas.control.dispatch", skip_all)]
    pub fn dispatch(&self, uid: u32, mount: u64, cmd: u32, input: &[u8]) -> Result<Frame, i32> {
        let (mut state, info, caps) = self.access(uid, mount).map_err(|code| {
            if cmd == RELEASE_CHILD_V2 {
                release_preflight_errno(code)
            } else {
                code
            }
        })?;
        let end = match cmd {
            GET_INFO | INFO_V2 => 32,
            FORK | FORK_V2 => 128,
            APPLY | RELEASE_CHILD_V2 => 48,
            SNAPSHOT | SNAPSHOT_V2 => 40,
            _ => return Err(ENOTTY),
        };
        let input: &Frame = input.try_into().map_err(|_| EINVAL)?;
        let v2 = matches!(cmd, INFO_V2 | FORK_V2 | SNAPSHOT_V2 | RELEASE_CHILD_V2);
        if u16::from_le_bytes(get(input, 0)) != if v2 { 2 } else { 1 } {
            return Err(EOPNOTSUPP);
        }
        if usize::from(u16::from_le_bytes(get(input, 2))) != FRAME_SIZE {
            return Err(EINVAL);
        }
        zero(&input[4..8])?;
        zero(&input[24..32])?;
        zero(&input[end..])?;
        let mut out = [0; FRAME_SIZE];
        put(&mut out, 0, &input[..32]);
        if cmd == RELEASE_CHILD_V2 {
            zero(&input[8..24])?;
            self.release_authorized(uid, u128::from_be_bytes(get(input, 32)))?;
            return Ok(out);
        }
        if matches!(cmd, GET_INFO | INFO_V2) {
            put(&mut out, 32, &u32::from(info.writable).to_le_bytes());
            put_profile(&mut out, 36, 128, info.profile)?;
            if v2 {
                put(&mut out, 192, &info.workspace_id.to_be_bytes());
            } else {
                let short = u64::try_from(info.workspace_id).map_err(|_| EOVERFLOW)?;
                put(&mut out, 120, &short.to_le_bytes());
            }
            put(&mut out, 40, &info.revision.to_le_bytes());
            let caps = if v2 {
                let (mut durable, horizon) = self.backend.durable_controls();
                if !info.writable {
                    durable &= CAP_FORK;
                }
                put(&mut out, 208, &horizon.to_le_bytes());
                durable
            } else {
                caps
            };
            put(&mut out, 48, &caps.to_le_bytes());
            put_cid(&mut out, 56, info.origin);
            return Ok(out);
        }
        let request_id: RequestId = get(input, 8);
        if request_id == [0; 16] {
            return Err(EINVAL);
        }
        if !matches!(cmd, FORK | FORK_V2) && !info.writable {
            return Err(EROFS);
        }
        let needed = match cmd {
            FORK | FORK_V2 => CAP_FORK,
            APPLY => CAP_APPLY,
            _ => CAP_SNAPSHOT,
        };
        if (if v2 {
            self.backend.durable_controls().0
        } else {
            caps
        }) & needed
            == 0
        {
            return Err(EOPNOTSUPP);
        }
        let mutation = Mutation::parse(cmd, input, request_id)?;
        if v2 {
            self.authorize_handoff()?;
            state.expire(Instant::now());
            match mutation {
                Mutation::Fork(dest, at) => {
                    let Resource::Destination(_, key) =
                        &state.tickets.get(&dest).ok_or(ETIMEDOUT)?.1
                    else {
                        return Err(EINVAL);
                    };
                    let (child, root) = self
                        .backend
                        .fork_mounted(uid, request_id, at, *key)
                        .map_err(control_errno)?;
                    if child == 0 || child == info.workspace_id {
                        return Err(EIO);
                    }
                    self.authorize_handoff()?;
                    state.tickets.remove(&dest);
                    let ticket = Self::register(&mut state, Resource::Mounted(child, root))?;
                    put(&mut out, 32, &child.to_be_bytes());
                    put(&mut out, 48, &ticket.to_le_bytes());
                }
                Mutation::Snapshot(request) => {
                    let Outcome::Sealed(receipt) = self
                        .backend
                        .durable_snapshot(uid, request)
                        .map_err(control_errno)?
                    else {
                        return Err(EIO);
                    };
                    self.authorize_handoff()?;
                    put(&mut out, 32, &input[32..40]);
                    sealed(&mut out, request, &receipt, &info, None)?;
                }
                Mutation::Apply(..) => return Err(EOPNOTSUPP),
            }
            return Ok(out);
        }
        if let Some(record) = state.requests.get_mut(&request_id) {
            if record.cmd != cmd || &record.input != input {
                return Err(EALREADY);
            }
            if let Some(result) = record.replay(now_unix)? {
                return Ok(result);
            }
        } else if state.requests.len() >= MAX_REQUESTS {
            return Err(EDQUOT);
        }
        let mut pending = None;
        let _publish = self
            .cache
            .as_ref()
            .map(|cache| cache.publishing())
            .transpose()
            .map_err(errno)?;
        let state = &mut *state;
        match mutation {
            Mutation::Fork(dest, at) => {
                if !matches!(
                    state.tickets.get(&dest).ok_or(ETIMEDOUT)?.1,
                    Resource::Destination(..)
                ) {
                    return Err(EINVAL);
                }
                let ticket = next()?;
                bind_request(&mut state.requests, cmd, input);
                let workspace = self.backend.fork(request_id, at).map_err(control_errno)?;
                if workspace == 0 || u128::from(workspace) == info.workspace_id {
                    return Err(EIO);
                }
                let Resource::Destination(fd, _) = state.tickets.remove(&dest).unwrap().1 else {
                    unreachable!()
                };
                state.tickets.insert(
                    ticket,
                    (
                        Instant::now() + TICKET_TTL,
                        Resource::Fork((workspace, fd.into())),
                    ),
                );
                put(&mut out, 32, &workspace.to_le_bytes());
                put(&mut out, 40, &ticket.to_le_bytes());
            }
            Mutation::Apply(expected, handle) => {
                let Resource::Batch(batch) = &state.tickets.get(&handle).ok_or(ETIMEDOUT)?.1 else {
                    return Err(EINVAL);
                };
                bind_request(&mut state.requests, cmd, input);
                let revision = self
                    .backend
                    .apply(Apply {
                        request_id,
                        expected_revision: expected,
                        edits: &decode_batch(batch)?,
                    })
                    .map_err(control_errno)?;
                put(&mut out, 32, &revision.to_le_bytes());
                state.tickets.remove(&handle);
            }
            Mutation::Snapshot(request) => {
                put(&mut out, 32, &input[32..40]);
                bind_request(&mut state.requests, cmd, input);
                let prior = state.requests[&request_id].pending;
                let outcome = self.backend.snapshot(request);
                if let Err(ControlError::Expired) = outcome {
                    state.requests.get_mut(&request_id).unwrap().result = Some(Err(ETIMEDOUT));
                }
                match outcome.map_err(control_errno)? {
                    Outcome::Pending { cut, retry_before } => {
                        if prior.is_some_and(|(prior, _)| prior != cut) {
                            return Err(EIO);
                        }
                        let expires =
                            prior.map_or(retry_before, |(_, prior)| prior.min(retry_before));
                        pending = Some((cut, expires));
                        put(&mut out, 40, &2u32.to_le_bytes());
                        put(&mut out, 48, &expires.to_le_bytes());
                        put(&mut out, 376, &cut.to_le_bytes());
                    }
                    Outcome::Sealed(receipt) => {
                        sealed(&mut out, request, &receipt, &info, prior)?;
                    }
                }
            }
        }
        let record = state.requests.get_mut(&request_id).unwrap();
        record.result = pending.is_none().then_some(Ok(out));
        record.pending = pending;
        if pending.is_some() {
            record.replay(now_unix)?;
        }
        Ok(out)
    }
}

fn now_unix() -> Result<u64, i32> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .map_err(|_| EIO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn mounted_ticket_vectors_keep_denial_and_consumption_atomic() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../prototypes/cas-provider-laws/vectors/revocation-delivery.json"
        ))
        .unwrap();
        for row in vectors["ticket"].as_array().unwrap() {
            let mut state = State::default();
            let ticket = if row["outstanding"] == true {
                Engine::register(&mut state, Resource::Mounted(37, File::open(".").unwrap()))
                    .unwrap()
            } else {
                0
            };
            let result = state.take_authorized(
                ticket,
                |resource| {
                    assert!(matches!(resource, Resource::Mounted(37, _)));
                    if row["child_live"] == true && row["parent_live"] == true {
                        Ok(())
                    } else {
                        Err(EACCES)
                    }
                },
                Instant::now,
            );
            assert_eq!(result.is_ok(), row["released"] == true, "{row}");
            assert_eq!(
                state.tickets.contains_key(&ticket),
                row["remains"] == true,
                "{row}"
            );
        }
    }

    #[test]
    fn fork_ticket_expiring_during_authorization_releases_no_right() {
        let (mut reader, right) = UnixStream::pair().unwrap();
        let mut state = State::default();
        let ticket = Engine::register(&mut state, Resource::Fork((1, right.into()))).unwrap();
        let deadline = state.tickets[&ticket].0;
        let clock = std::cell::Cell::new(deadline - Duration::from_nanos(1));
        let result = state.take_fork(
            ticket,
            || {
                clock.set(deadline);
                Ok(())
            },
            || clock.get(),
        );
        assert_eq!(result.unwrap_err(), ETIMEDOUT);
        assert!(!state.tickets.contains_key(&ticket));
        reader.set_nonblocking(true).unwrap();
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn observed_deadline_is_terminal_after_clock_rollback() {
        let mut record = Record {
            cmd: SNAPSHOT,
            input: [0; FRAME_SIZE],
            pending: Some((9, 100)),
            result: None,
        };
        assert_eq!(record.replay(|| Ok(99)), Ok(None));
        assert_eq!(record.replay(|| Ok(100)), Err(ETIMEDOUT));
        assert_eq!(record.replay(|| Ok(98)), Err(ETIMEDOUT));
    }

    #[test]
    fn expiring_ticket_drops_its_right_at_the_deadline() {
        let (mut reader, right) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut state = State::default();
        let handle = Engine::register(
            &mut state,
            Resource::Destination(OwnedFd::from(right).into(), (0, 0)),
        )
        .unwrap();
        let expires = state.tickets[&handle].0;
        state.expire(expires - Duration::from_nanos(1));
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        state.expire(expires);
        assert!(!state.tickets.contains_key(&handle));
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }
}
