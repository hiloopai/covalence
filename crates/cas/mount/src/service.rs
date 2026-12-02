//! Run both control transports against a single mount-bound backend.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fuser::{Config, MountOption, SessionACL};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use crate::backend::{Backend, KernelCache, MAX_MOUNT_THREADS, SessionConfig};
use crate::control::{CAP_FORK, Engine, FRAME_SIZE};
use crate::fs::MountFs;
use crate::socket::Server;

const MOUNT_THREADS_ENV: &str = "COVALENCE_CAS_MOUNT_THREADS";
const DEFAULT_UNCACHED_THREADS: usize = 8;
const OWNER_THREADS: usize = 4;

/// Block termination signals on the calling thread and expose them as a pollable descriptor.
///
/// Daemon entrypoints call this before starting any threads. Embedders may
/// pass a pipe or another shutdown descriptor to [`serve`] instead.
pub fn stop_fd() -> io::Result<nix::sys::signalfd::SignalFd> {
    use nix::sys::{
        signal::{SigSet, Signal},
        signalfd::SignalFd,
    };
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGTERM);
    signals.add(Signal::SIGINT);
    signals.thread_block()?;
    Ok(SignalFd::new(&signals)?)
}

/// Mount a backend for one principal until `stop` becomes readable or closes.
///
/// Both locations must be under daemon-controlled ancestors. The socket parent
/// must permit traversal by `uid`, but not modification. The caller supplies
/// a backend already bound to the current writer fence, including on replay.
/// A backend with a revocable read grant must leave kernel caching off.
/// Removing the grant need not change the writer fence.
/// See [`Backend::session_config`] for dispatcher settings and their bounds.
///
/// Ordinary writes skip the extra file sync only on a recognized native
/// Linux FUSE connection: the mounted root must match a connection under
/// `/sys/fs/fuse/connections` on the FUSE control filesystem. On gVisor,
/// or if this check is unavailable, sync every write before replying.
/// A timestamp profile mount requires native Linux. A kernel release
/// identifying itself as gVisor is refused before mounting.
///
/// Shutdown releases the listener and registered descriptors before unmounting.
/// A direct mount uses a non-lazy unmount, then wakes and joins its reader.
/// A delegated mount closes publication and drains private page fills before
/// verified detach and callback join, even if a descriptor is still open.
/// Other busy direct mounts report `EBUSY`. A helper-mounted session retains
/// upstream cleanup and its connection check.
/// Delegated mounts and durable forks require direct mount and unmount authority.
pub fn serve(
    backend: Arc<dyn Backend>,
    mount: &Path,
    socket: &Path,
    uid: u32,
    gid: u32,
    fence: u64,
    stop: BorrowedFd<'_>,
) -> io::Result<()> {
    let policy = backend.kernel_cache();
    let config = backend_dispatch_config(backend.as_ref(), policy)?;
    if matches!(policy, KernelCache::Immutable | KernelCache::Workspace(_))
        && backend.grant_can_be_revoked()
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kernel caching requires a mount-long read grant",
        ));
    }
    serve_inner(
        backend,
        (policy, config),
        mount,
        socket,
        (uid, gid, fence),
        stop,
        (None, None),
    )
}

/// Serve a local probe only if INIT negotiates the attested directory-ioctl ABI.
///
/// A trusted launcher must verify the support record before supplying this expectation.
/// Refusal happens before handling requests or publishing the control socket.
/// The probe uses the dispatcher settings for [`KernelCache::Off`].
pub fn serve_pinned_probe(
    backend: Arc<dyn Backend>,
    mount: &Path,
    socket: &Path,
    (uid, gid): (u32, u32),
    fence: u64,
    stop: BorrowedFd<'_>,
    expected_abi: (u32, u32),
) -> io::Result<()> {
    let policy = KernelCache::Off;
    let config = backend_dispatch_config(backend.as_ref(), policy)?;
    serve_inner(
        backend,
        (policy, config),
        mount,
        socket,
        (uid, gid, fence),
        stop,
        (None, Some(fuser::Version(expected_abi.0, expected_abi.1))),
    )
}

/// A running child service. Its root was opened after mount and socket startup.
pub struct ChildMount {
    backend: Arc<dyn Backend>,
    mount: fuser::EagerMount,
    identity: (u64, u64),
    stop: Option<std::os::unix::net::UnixStream>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

type Ready = std::sync::mpsc::SyncSender<(fuser::EagerMount, (u64, u64))>;

impl ChildMount {
    /// Start a private service and wait for a usable root or startup error.
    ///
    /// Requires direct Linux mount and unmount authority (`CAP_SYS_ADMIN`).
    /// A child may lose its broker grant independently of its writer fence.
    /// Returns `Unsupported` before mounting if its backend requests kernel caching.
    /// Invalid dispatcher settings return `InvalidInput` before mounting.
    pub fn start(
        backend: Arc<dyn Backend>,
        mount: &Path,
        socket: &Path,
        uid: u32,
        gid: u32,
        fence: u64,
    ) -> io::Result<Self> {
        use std::{os::unix::net::UnixStream, sync::mpsc};
        let policy = backend.kernel_cache();
        policy.require_broker_off()?;
        let config = backend_dispatch_config(backend.as_ref(), policy)?;
        let (stop, reader) = UnixStream::pair()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let (mount, socket) = (mount.to_owned(), socket.to_owned());
        let serving = backend.clone();
        let thread = std::thread::Builder::new()
            .name("cas-child".into())
            .spawn(move || {
                serve_inner(
                    serving,
                    (policy, config),
                    &mount,
                    &socket,
                    (uid, gid, fence),
                    reader.as_fd(),
                    (Some(tx), None),
                )
            })?;
        match rx.recv() {
            Ok((mount, identity)) => Ok(Self {
                backend,
                mount,
                identity,
                stop: Some(stop),
                thread: Some(thread),
            }),
            Err(_) => {
                drop(stop);
                thread
                    .join()
                    .map_err(|_| io::Error::other("child service panicked"))??;
                Err(io::Error::other("child stopped before ready"))
            }
        }
    }
    /// Device and inode of the root bound to the child's control socket at startup.
    pub fn identity(&self) -> (u64, u64) {
        self.identity
    }
    /// Open the verified root of the served mount.
    pub fn root(&self) -> io::Result<File> {
        self.root_opener()()
    }

    /// Prepare a root handoff that can call into FUSE after releasing placement locks.
    pub fn root_opener(&self) -> impl FnOnce() -> io::Result<File> + use<> {
        let mount = self.mount.clone();
        let backend = self.backend.clone();
        move || {
            backend.authorize_handoff()?;
            mount.open_root()
        }
    }

    /// Unmount only if the kernel accepts a graceful release. Join separately after success.
    pub fn try_unmount(&self) -> io::Result<()> {
        self.mount.try_unmount()
    }

    /// Recheck the child backend before returning a previously opened root.
    pub fn authorize_handoff(&self) -> io::Result<()> {
        self.backend.authorize_handoff()
    }

    fn stop(&mut self) -> io::Result<()> {
        self.stop.take();
        self.thread.take().map_or(Ok(()), |t| {
            t.join()
                .map_err(|_| io::Error::other("child service panicked"))?
        })
    }
    /// Drain this service, close its root descriptor and report any unmount error.
    pub fn shutdown(mut self) -> io::Result<()> {
        self.stop()
    }
}
impl Drop for ChildMount {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn dispatch_config(
    policy: KernelCache,
    requested: SessionConfig,
    env: Option<&OsStr>,
) -> io::Result<Config> {
    let env_threads = env.map(parse_mount_threads).transpose()?;
    let threads = requested.n_threads.or(env_threads);
    let threads = match (policy, threads) {
        (KernelCache::Off, None) => DEFAULT_UNCACHED_THREADS,
        (KernelCache::Off, Some(threads)) if (1..=MAX_MOUNT_THREADS).contains(&threads) => threads,
        (KernelCache::Off, Some(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("FUSE dispatcher threads must be in 1..={MAX_MOUNT_THREADS}"),
            ));
        }
        (_, None | Some(OWNER_THREADS)) => OWNER_THREADS,
        (_, Some(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("kernel caching requires {OWNER_THREADS} FUSE dispatcher threads"),
            ));
        }
    };
    let mut config = Config::default();
    // Both session paths share the FUSE device and allocate a request buffer per worker.
    config.n_threads = Some(threads);
    Ok(config)
}

fn parse_mount_threads(value: &OsStr) -> io::Result<usize> {
    value
        .to_str()
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|threads| (1..=MAX_MOUNT_THREADS).contains(threads))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{MOUNT_THREADS_ENV} must be a decimal integer in 1..={MAX_MOUNT_THREADS}"),
            )
        })
}

fn backend_dispatch_config(backend: &dyn Backend, policy: KernelCache) -> io::Result<Config> {
    dispatch_config(
        policy,
        backend.session_config(),
        std::env::var_os(MOUNT_THREADS_ENV).as_deref(),
    )
}

fn serve_inner(
    backend: Arc<dyn Backend>,
    (policy, mut config): (KernelCache, Config),
    mount: &Path,
    socket: &Path,
    (uid, gid, fence): (u32, u32, u64),
    stop: BorrowedFd<'_>,
    (ready, pinned_abi): (Option<Ready>, Option<fuser::Version>),
) -> io::Result<()> {
    let info = backend.info()?;
    let delegated = matches!(policy, KernelCache::Delegated(_));
    let direct_required =
        delegated || ready.is_some() || backend.durable_controls().0 & CAP_FORK != 0;
    let worker = info.profile == crate::backend::WORKER_PROFILE;
    let userspace_permissions = !direct_required
        && policy == KernelCache::Off
        && info.profile == crate::backend::SOURCE_PROFILE
        && !info.writable;
    if worker && policy != KernelCache::Off {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let cache = Arc::new(crate::fs::kernel::Cache::new(policy));
    let mut engine = Engine::new(uid, fence, backend.clone());
    let mut probe = None;
    if let KernelCache::Workspace(bound) = policy {
        if !(std::time::Duration::from_millis(50)..=std::time::Duration::from_secs(1))
            .contains(&bound)
            || !info.writable
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        engine.cache = Some(cache.clone());
        let mut check = backend.kernel_fence_probe()?;
        let checked = std::time::Instant::now();
        check()?;
        probe = Some((bound, checked, check));
    } else if let KernelCache::Delegated(bound) = policy {
        if bound.is_zero() || bound > Duration::from_millis(150) || !info.writable {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        engine.cache = Some(cache.clone());
    } else if policy == KernelCache::Immutable && info.writable {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let engine = Arc::new(engine);
    let ioctl = Arc::downgrade(&engine);
    config.acl = if policy == KernelCache::Off {
        SessionACL::All
    } else {
        if rustix::process::geteuid().as_raw() != uid || rustix::process::getegid().as_raw() != gid
        {
            return Err(io::Error::other(
                "kernel caching requires the mount owner's own UID/GID",
            ));
        }
        SessionACL::Owner
    };
    config.mount_options = vec![
        MountOption::FSName("casfs".into()),
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    if !userspace_permissions {
        config.mount_options.push(MountOption::DefaultPermissions);
    }
    if worker
        || matches!(
            info.profile,
            crate::backend::TIMESTAMP_PROFILE | crate::backend::TIMESTAMP_32K_PROFILE
        )
    {
        if !native_kernel_release()? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "timestamp mounts require native Linux",
            ));
        }
        config.mount_options.push(MountOption::NoAtime);
    }
    if !info.writable {
        config.mount_options.push(MountOption::RO);
    }
    let metadata_probe = delegated
        .then(|| crate::fs::kernel::probe::Probe::new(uid, gid).map(Arc::new))
        .transpose()?;
    let mut fs = MountFs::new(
        backend,
        move |principal, fence, cmd, input, out_size| {
            if out_size as usize != FRAME_SIZE {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            ioctl
                .upgrade()
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ESHUTDOWN))?
                .dispatch(principal, fence, cmd, input)
                .map(|frame| frame.to_vec())
                .map_err(io::Error::from_raw_os_error)
        },
        uid,
        gid,
        fence,
    );
    let native_write_flags = fs.native_write_flags.clone();
    fs.service_uid = Some(rustix::process::geteuid().as_raw());
    fs.metadata_probe = metadata_probe.clone();
    fs.cache = cache.clone();
    fs.kernel_mode_readers = worker;
    fs.userspace_permissions = userspace_permissions;
    fs.pinned_abi = pinned_abi;
    fs.forget_summary = std::env::var_os("CASFS_FORGET_STATS").is_some_and(|value| value == "1");
    // Allocate fallible control resources before a session can serve. Fills
    // wait for the page sweeper, which starts below; they are refused if it never does.
    let (failed, failure) = std::os::unix::net::UnixStream::pair()?;
    let session = if direct_required {
        fuser::Session::new_direct(fs, mount, &config)?
    } else {
        fuser::Session::new(fs, mount, &config)?
    };
    cache.attach(session.notifier())?;
    if let Some(file) = fuse_abort_file(mount) {
        cache.set_abort_file(file);
    }
    let mut child = None;
    let finish: Box<dyn FnOnce(bool) -> io::Result<()>> = if session.is_direct_mount() {
        let session = session.spawn_eager()?;
        child = ready.map(|tx| (tx, session.mount().clone()));
        Box::new(move |detach| {
            if detach {
                session.detach_and_join()
            } else {
                session.umount_and_join()
            }
        })
    } else {
        let session = session.spawn()?;
        Box::new(move |_| session.umount_and_join())
    };
    let stopping = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Instant;
        let (shutdown, rx) = channel::<()>();
        let stopping = &stopping;
        let failure = &failure;
        // With caching off, pages filled by mmap faults and readahead live until
        // the next sweep. The FUSE session can outlive this service (a busy or
        // failed unmount), so the sweeper closes fills and evicts every recorded
        // page before it stops, and a sweeper that failed closed stops the service.
        let cache = &cache;
        let sweeper = cache.sweeps_pages().then(|| {
            scope.spawn(move || {
                let result = cache.run_page_sweeps();
                if result.is_err() && !stopping.load(Ordering::Acquire) {
                    failure.shutdown(std::net::Shutdown::Write)?;
                }
                result
            })
        });
        let watch = probe.map(|(bound, initial, mut probe)| {
            let (renew, updates) = channel();
            scope.spawn(move || {
                loop {
                    let checked = Instant::now();
                    match probe() {
                        Ok(()) => {
                            if renew.send(checked).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.raw_os_error() == Some(libc::ESTALE) => break,
                        // A failed observation neither extends nor cancels the last lease.
                        Err(_) => (),
                    }
                    if rx.recv_timeout(bound / 8) != Err(RecvTimeoutError::Timeout) {
                        break;
                    }
                }
            });
            scope.spawn(move || -> io::Result<()> {
                let mut deadline = initial + bound / 2;
                while Instant::now() < deadline {
                    let Ok(checked) =
                        updates.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    else {
                        break;
                    };
                    deadline = checked + bound / 2;
                }
                if !stopping.load(Ordering::Acquire)
                    && let Err(error) = cache.revoke()
                {
                    failure.shutdown(std::net::Shutdown::Write)?;
                    return Err(error);
                }
                Ok(())
            })
        });
        if let Some(probe) = &metadata_probe {
            cache.verify_metadata(mount, probe);
        }
        let result = serve_control(
            &engine,
            mount,
            socket,
            stop,
            &native_write_flags,
            failed.as_fd(),
            child,
        );
        let result = result.and_then(|()| {
            if delegated {
                cache.revoke()?;
            }
            Ok(())
        });
        stopping.store(true, Ordering::Release);
        drop(shutdown);
        cache.stop_page_sweeps();
        if let Some(sweeper) = sweeper {
            sweeper
                .join()
                .map_err(|_| io::Error::other("page sweeper panicked"))??;
        }
        if let Some(watch) = watch {
            watch
                .join()
                .map_err(|_| io::Error::other("fence observer panicked"))??;
        }
        result
    });
    drop(engine);
    let unmount = finish(delegated && result.is_ok());
    // The joined worker and cache notifier are the remaining FUSE device
    // handles. Closing both keeps a detached descriptor from getting a reply.
    drop(cache);
    match (result, unmount) {
        (Err(service), Err(unmount)) => Err(io::Error::new(
            unmount.kind(),
            format!("control service failed: {service}; FUSE teardown also failed: {unmount}"),
        )),
        (result, Ok(())) | (Ok(()), result) => result,
    }
}

/// The `abort` file of the FUSE connection mounted at `mount`, if the FUSE
/// control filesystem is mounted.
///
/// Read from `/proc/self/mountinfo` without touching the mount itself, which
/// is not served yet.
fn fuse_abort_file(mount: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let parent = match mount.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let point = parent.canonicalize().ok()?.join(mount.file_name()?);
    let mut escaped = Vec::new();
    for &byte in point.as_os_str().as_bytes() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' => escaped.extend(format!("\\{byte:03o}").bytes()),
            _ => escaped.push(byte),
        }
    }
    let info = std::fs::read("/proc/self/mountinfo").ok()?;
    // The last line for the mount point is the most recent mount there: ours.
    let device = info
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
            (fields.get(4) == Some(&escaped.as_slice())).then(|| fields.get(2).copied())?
        })
        .next_back()?;
    let (major, minor) = std::str::from_utf8(device).ok()?.split_once(':')?;
    let file = Path::new("/sys/fs/fuse/connections")
        .join(minor)
        .join("abort");
    (major == "0" && file.exists()).then_some(file)
}

fn native_fuse_connection(root: &File) -> io::Result<bool> {
    use rustix::fs::{fstat, fstatfs, major, minor, statfs};

    const FUSE_CTL_SUPER_MAGIC: rustix::fs::FsWord = 0x65735543;
    if !native_kernel_release()? {
        return Ok(false);
    }
    let device = fstat(root)?.st_dev;
    if major(device) != 0 || fstatfs(root)?.f_type != libc::FUSE_SUPER_MAGIC as rustix::fs::FsWord {
        return Ok(false);
    }
    let connection = Path::new("/sys/fs/fuse/connections").join(minor(device).to_string());
    Ok(statfs(connection)?.f_type == FUSE_CTL_SUPER_MAGIC)
}

pub(crate) fn native_kernel_release() -> io::Result<bool> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
    Ok(!release.trim().is_empty() && !release.to_ascii_lowercase().contains("gvisor"))
}

fn serve_control(
    engine: &Engine,
    mount: &Path,
    socket: &Path,
    stop: BorrowedFd<'_>,
    native_write_flags: &AtomicBool,
    failure: BorrowedFd<'_>,
    child: Option<(Ready, fuser::EagerMount)>,
) -> io::Result<()> {
    let root = File::open(mount)?;
    native_write_flags.store(
        native_fuse_connection(&root).unwrap_or(false),
        Ordering::Relaxed,
    );
    let mut listener = Server::bind(socket, root, engine)?;
    let result = (|| -> io::Result<()> {
        if let Some((tx, mount)) = child {
            let identity = listener.serve_child_root(mount.clone());
            tx.send((mount, identity)).map_err(io::Error::other)?;
        }
        let tick = Duration::from_secs(1);
        let mut delay = tick;
        let mut next = Instant::now() + tick;
        loop {
            let mut events = [
                PollFd::new(stop, PollFlags::POLLIN),
                PollFd::new(listener.as_fd(), PollFlags::POLLIN),
                PollFd::new(failure, PollFlags::POLLIN),
            ];
            match poll(&mut events, PollTimeout::from(1000u16)) {
                Err(nix::errno::Errno::EINTR) => continue,
                result => {
                    result?;
                }
            }
            if events[0].revents() != Some(PollFlags::empty())
                || events[2].revents() != Some(PollFlags::empty())
            {
                return Ok(());
            }
            if Instant::now() >= next {
                delay = match engine.collect_tickets() {
                    Ok(()) => tick,
                    Err(err) => {
                        let delay = (delay * 2).min(Duration::from_secs(30));
                        eprintln!(
                            "{}: replay collection: {err}; retry in {}s",
                            mount.display(),
                            delay.as_secs()
                        );
                        delay
                    }
                };
                next = Instant::now() + delay;
            }
            if events[1].revents() != Some(PollFlags::empty()) {
                listener.serve_one()?;
            }
        }
    })();
    drop(listener);
    let unlink = std::fs::remove_file(socket);
    result.and(unlink)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER_POLICIES: [KernelCache; 3] = [
        KernelCache::Workspace(Duration::from_millis(100)),
        KernelCache::Delegated(Duration::from_millis(100)),
        KernelCache::Immutable,
    ];

    #[test]
    fn dispatcher_defaults_follow_kernel_cache_policy() {
        let requested = crate::memory::Memory::new(false).session_config();
        assert_eq!(
            dispatch_config(KernelCache::Off, requested, None)
                .unwrap()
                .n_threads,
            Some(8)
        );
        for policy in OWNER_POLICIES {
            assert_eq!(
                dispatch_config(policy, requested, None).unwrap().n_threads,
                Some(4)
            );
        }
    }

    #[test]
    fn uncached_dispatcher_overrides_reach_fuser_config() {
        let defaults = SessionConfig::default();
        for threads in [1, 8, 16, 32, 64] {
            let env = threads.to_string();
            for (requested, env) in [
                (defaults.with_n_threads(threads), Some(OsStr::new("2"))),
                (defaults, Some(OsStr::new(&env))),
            ] {
                assert_eq!(
                    dispatch_config(KernelCache::Off, requested, env)
                        .unwrap()
                        .n_threads,
                    Some(threads)
                );
            }
        }
        assert_eq!(
            dispatch_config(
                KernelCache::Off,
                defaults.with_n_threads(8),
                Some(OsStr::new("65"))
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn cached_policies_keep_their_dispatcher_budget() {
        let defaults = SessionConfig::default();
        for policy in OWNER_POLICIES {
            for threads in [1, 4, 8, 16, 32, 64] {
                let env = threads.to_string();
                for (requested, env) in [
                    (defaults.with_n_threads(threads), None),
                    (defaults, Some(OsStr::new(&env))),
                ] {
                    let result = dispatch_config(policy, requested, env);
                    if threads == 4 {
                        assert_eq!(result.unwrap().n_threads, Some(4));
                    } else {
                        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
                    }
                }
            }
        }
    }
}
