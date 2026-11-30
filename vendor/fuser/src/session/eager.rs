use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::mount::{MntFlags, umount2};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::eventfd::{EfdFlags, EventFd};

use super::{CURRENT_SESSION, NEXT_SESSION_ID, Session, SessionEventLoop, UNMOUNT_WAIT};
use crate::{Filesystem, MountOption};

fn mount_id(path: &Path) -> io::Result<u64> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    fd_mount_id(&fd)
}

fn fd_mount_id(fd: &File) -> io::Result<u64> {
    std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| io::Error::other("missing mount ID"))
}

/// A direct mount at its original, daemon-controlled path. Does not pin the mounted root.
#[derive(Clone, Debug)]
pub struct EagerMount(Arc<MountState>);

#[derive(Debug)]
struct MountState {
    path: PathBuf,
    expected: u64,
    detached: parking_lot::Mutex<bool>,
}

impl EagerMount {
    /// Open the original root, rejecting a descriptor from a replacement mount.
    pub fn open_root(&self) -> io::Result<File> {
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&self.0.path)?;
        if fd_mount_id(&fd)? != self.0.expected || *self.0.detached.lock() {
            return Err(Errno::ESTALE.into());
        }
        Ok(fd)
    }

    /// Attempt a non-lazy unmount. On `EBUSY` the reader and mount remain live.
    pub fn try_unmount(&self) -> io::Result<()> {
        self.unmount(MntFlags::empty())
    }

    fn unmount(&self, flags: MntFlags) -> io::Result<()> {
        let mut detached = self.0.detached.lock();
        if !*detached {
            unmount(&self.0.path, self.0.expected, flags)?;
            *detached = true;
        }
        Ok(())
    }
}

fn unmount(path: &Path, expected: u64, flags: MntFlags) -> io::Result<()> {
    if mount_id(path)? != expected {
        return Err(Errno::ESTALE.into());
    }
    Ok(umount2(path, flags | MntFlags::UMOUNT_NOFOLLOW)?)
}

fn next_request(
    device: &impl AsFd,
    wake: &EventFd,
    buffer: &mut [u8],
) -> nix::Result<Option<usize>> {
    loop {
        let mut fds = [
            PollFd::new(wake.as_fd(), PollFlags::POLLIN),
            PollFd::new(device.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, PollTimeout::NONE) {
            Err(Errno::EINTR) => continue,
            result => result?,
        };
        if fds[0]
            .revents()
            .is_some_and(|flags| flags.contains(PollFlags::POLLIN))
        {
            return Ok(None);
        }
        match nix::unistd::read(device, buffer) {
            Err(Errno::EINTR | Errno::EAGAIN | Errno::ENOENT) => continue,
            result => return result.map(Some),
        }
    }
}

/// An explicitly stoppable Linux mount.
#[derive(Debug)]
pub struct EagerSession {
    mount: EagerMount,
    id: u64,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
    shutdown: mpsc::Sender<(thread::JoinHandle<io::Result<()>>, bool)>,
    finished: mpsc::Receiver<io::Result<()>>,
}

impl<FS: Filesystem> Session<FS> {
    /// Mount directly on Linux without invoking a mount helper.
    ///
    /// An `EPERM` mount error or an option that needs a helper returns `EOPNOTSUPP`.
    pub fn new_direct(
        filesystem: FS,
        mountpoint: impl AsRef<Path>,
        options: &crate::Config,
    ) -> io::Result<Self> {
        Self::new_inner(filesystem, mountpoint.as_ref(), options, true)
    }

    /// Return whether the session owns a mount created by a successful direct mount syscall.
    ///
    /// Helper mounts (including fallback after `EPERM`) and borrowed devices return false.
    pub fn is_direct_mount(&self) -> bool {
        self.mount
            .mount
            .lock()
            .as_ref()
            .is_some_and(|mount| mount.eager_path().is_ok())
    }

    /// Serve a directly mounted Linux filesystem with an interruptible reader.
    ///
    /// Requires mount and unmount authority in the same mount namespace,
    /// a private mountpoint under trusted ancestors,
    /// no concurrent changes to the mount topology at that path, shared device FD,
    /// readable `/proc/self/fdinfo` mount IDs, and no `AutoUnmount`.
    /// Helper mounts and sessions made with `from_fd` are not supported.
    pub fn spawn_eager(self) -> io::Result<EagerSession> {
        let threads = self.config.n_threads.unwrap_or(1);
        if threads == 0
            || self.config.clone_fd
            || self
                .config
                .mount_options
                .contains(&MountOption::AutoUnmount)
        {
            return Err(Errno::EOPNOTSUPP.into());
        }
        let mount = self.mount.mount.lock().take().ok_or(Errno::EOPNOTSUPP)?;
        let path = mount.eager_path()?.to_owned();
        let expected = mount_id(&path)?;
        let control = EagerMount(Arc::new(MountState {
            path,
            expected,
            detached: Default::default(),
        }));
        let cleanup = control.clone();
        let wake = Arc::new(EventFd::from_flags(
            EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK,
        )?);
        let stop = wake.clone();
        let flags = OFlag::from_bits_retain(fcntl(&self.ch, FcntlArg::F_GETFL)?);
        fcntl(&self.ch, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let reader = SessionEventLoop {
            thread_name: "fuser-eager".into(),
            filesystem: Arc::new(self.filesystem),
            ch: self.ch,
            allowed: self.allowed,
            session_owner: self.session_owner,
            negotiated: self.negotiated,
            kernel_capabilities: self.kernel_capabilities,
            kernel_abi: self.proto_version,
        };
        let (shutdown, requested) = mpsc::channel::<(thread::JoinHandle<io::Result<()>>, bool)>();
        let (done, finished) = mpsc::channel();
        thread::Builder::new()
            .name("fuser-unmount".into())
            .spawn(move || {
                let Ok((worker, allow_detach)) = requested.recv() else {
                    return;
                };
                mount.disarm();
                let result = (|| {
                    let eager = cleanup.try_unmount();
                    if let Err(err) = &eager {
                        if err.raw_os_error() != Some(libc::EBUSY) {
                            return eager;
                        }
                        cleanup.unmount(MntFlags::MNT_DETACH)?;
                    }
                    if allow_detach && mount_id(&cleanup.0.path)? == cleanup.0.expected {
                        return Err(Errno::EBUSY.into());
                    }
                    loop {
                        match stop.write(1) {
                            Ok(_) => break,
                            Err(Errno::EINTR) => continue,
                            Err(err) => return Err(err.into()),
                        }
                    }
                    worker
                        .join()
                        .map_err(|_| io::Error::other("filesystem reader panicked"))??;
                    if allow_detach { Ok(()) } else { eager }
                })();
                let _ = done.send(result);
            })?;
        let worker = thread::Builder::new()
            .name(reader.thread_name.clone())
            .spawn(move || {
                let serve = || {
                    CURRENT_SESSION.set(id);
                    reader.event_loop_with(|buffer| next_request(&reader.ch, &wake, buffer))
                };
                thread::scope(|s| {
                    let workers = (1..threads).map(|_| s.spawn(serve)).collect::<Vec<_>>();
                    let result = serve();
                    for worker in workers {
                        worker
                            .join()
                            .map_err(|_| io::Error::other("filesystem reader panicked"))??;
                    }
                    result
                })
            })?;
        Ok(EagerSession {
            mount: control,
            id,
            worker: Some(worker),
            shutdown,
            finished,
        })
    }
}

impl EagerSession {
    /// Borrow the graceful unmount and verified root handle for this session.
    pub fn mount(&self) -> &EagerMount {
        &self.mount
    }

    /// Eagerly unmount, wake the reader, and wait for it and `destroy` to finish.
    ///
    /// If the kernel returns `EBUSY`, detach the busy mount and stop serving it,
    /// but return `EBUSY`, not success. A failed unmount never wakes a reader
    /// serving an attached mount. A wait longer than five seconds returns
    /// `ETIMEDOUT`; cleanup continues, and success is never inferred from detach.
    /// Dropping this handle requests the same bounded cleanup.
    pub fn umount_and_join(mut self) -> io::Result<()> {
        self.finish(false)
    }

    /// Unmount or detach this mount, then join every filesystem callback.
    ///
    /// A held reference can outlive detach. Before calling this method, the
    /// caller must close admission, invalidate any cached responses that must
    /// no longer be served, and account for every other device handle.
    pub fn detach_and_join(mut self) -> io::Result<()> {
        self.finish(true)
    }

    fn finish(&mut self, allow_detach: bool) -> io::Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        self.shutdown
            .send((worker, allow_detach))
            .map_err(|_| io::Error::other("shutdown worker exited"))?;
        if CURRENT_SESSION.get() == self.id {
            return Err(Errno::EDEADLK.into());
        }
        self.finished
            .recv_timeout(UNMOUNT_WAIT)
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => io::Error::from(Errno::ETIMEDOUT),
                mpsc::RecvTimeoutError::Disconnected => io::Error::other("shutdown worker exited"),
            })?
    }
}

impl Drop for EagerSession {
    fn drop(&mut self) {
        if let Err(err) = self.finish(false) {
            log::warn!("Eager FUSE shutdown failed: {err}");
        }
    }
}

#[cfg(test)]
#[test]
fn mismatched_mount_id_never_unmounts_by_path() {
    let tmp = tempfile::tempdir().unwrap();
    let expected = mount_id(tmp.path()).unwrap();
    assert_eq!(
        unmount(tmp.path(), !expected, MntFlags::empty())
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ESTALE)
    );
}
