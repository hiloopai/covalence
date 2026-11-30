//! A publication barrier shared by the socket, ioctl and cache-filling replies.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use fuser::{Errno, FopenFlags, INodeNo, Notifier};

use crate::backend::{Backend, Inode, KernelCache};

const LIMIT: usize = 131_072;
const SWEEPS: usize = 4;
const TICKS: Duration = Duration::from_millis(20);
mod pages;
pub(crate) mod probe;
#[cfg(test)]
pub(crate) use pages::PAGE_INODES;

#[derive(Default, Clone)]
struct Lines {
    attrs: HashMap<Inode, Instant>,
    pages: HashSet<Inode>,
}

pub(super) struct Fill<'a> {
    cache: &'a Cache,
    _guard: Option<RwLockReadGuard<'a, ()>>,
    returned: Cell<Option<(Inode, Duration)>>,
}

impl<'a> Fill<'a> {
    /// Admit a page-cache fill of `size` bytes at `offset` of `ino` before its backend read.
    ///
    /// Publish the result after the final live check and keep the publication
    /// until the reply is sent: a sweep's drain then sees the record and the
    /// page together or neither, and waits for no backend work. `cancel` ends
    /// the fill early with `EIO` when fills close. Refused with `EIO` with
    /// caching on, with no kernel notifier to invalidate the page, once fills
    /// are closed, or when no sweeper runs or no slot frees up in time.
    pub(super) fn admit_page(
        &self,
        ino: Inode,
        offset: u64,
        size: u32,
        cancel: pages::Cancel,
    ) -> Result<pages::Flight<'a>, Errno> {
        let cache = self.cache;
        if !cache.sweeps_pages() || cache.notifier.get().is_none() {
            return Err(Errno::EIO);
        }
        let end = offset.saturating_add(u64::from(size.max(1)));
        cache.pages.admit(ino, offset, end, Some(cancel))
    }

    #[cfg(test)]
    pub(super) fn ttl(&self, start: Instant, ino: Inode) -> Duration {
        self.ttl_until(start, ino, || Duration::ZERO)
    }

    pub(super) fn metadata_ttl(
        &self,
        backend: &dyn Backend,
        start: Instant,
        ino: Inode,
    ) -> Duration {
        self.ttl_until(start, ino, || backend.metadata_window())
    }

    fn ttl_until(
        &self,
        start: Instant,
        ino: Inode,
        remaining: impl FnOnce() -> Duration,
    ) -> Duration {
        let cache = self.cache;
        if cache.revoked.load(Ordering::Acquire)
            || cache.degraded.load(Ordering::Acquire)
            || cache.sweeping.load(Ordering::Acquire)
            || (matches!(cache.policy, KernelCache::Delegated(_))
                && !cache.metadata_verified.load(Ordering::Acquire))
        {
            return Duration::ZERO;
        }
        let bound = match cache.policy {
            KernelCache::Off => return Duration::ZERO,
            KernelCache::Immutable => return Duration::from_secs(3600),
            KernelCache::Workspace(bound) => bound,
            KernelCache::Delegated(bound) => bound.min(remaining()),
        };
        let ttl = reply_ttl(bound, start.elapsed());
        if ino != 0 && !ttl.is_zero() {
            let mut lines = cache.lines.lock().unwrap();
            if lines.attrs.len() == LIMIT && !lines.attrs.contains_key(&ino) {
                return Duration::ZERO;
            }
            lines.attrs.entry(ino).or_insert(start);
            self.returned.set(Some((ino, ttl)));
        }
        ttl
    }
}

impl Drop for Fill<'_> {
    fn drop(&mut self) {
        if let Some((ino, ttl)) = self.returned.get() {
            // Start the pruning clock *after* the reply syscall, still under the fill guard.
            let end = Instant::now() + ttl + TICKS;
            self.cache
                .lines
                .lock()
                .unwrap()
                .attrs
                .entry(ino)
                .and_modify(|t| *t = (*t).max(end));
        }
    }
}

pub(crate) struct Cache {
    policy: KernelCache,
    notifier: OnceLock<Notifier>,
    revoked: AtomicBool,
    degraded: AtomicBool,
    epoch: AtomicBool,
    metadata_verified: AtomicBool,
    sweeping: AtomicBool,
    page_fill: AtomicBool,
    pages: pages::Pages,
    abort: OnceLock<PathBuf>,
    fills: RwLock<()>,
    lines: Mutex<Lines>,
}

impl Cache {
    pub(crate) fn new(policy: KernelCache) -> Self {
        Self {
            policy,
            notifier: OnceLock::new(),
            revoked: AtomicBool::new(false),
            degraded: AtomicBool::new(false),
            epoch: AtomicBool::new(false),
            metadata_verified: AtomicBool::new(false),
            sweeping: AtomicBool::new(false),
            page_fill: AtomicBool::new(false),
            pages: pages::Pages::default(),
            abort: OnceLock::new(),
            fills: RwLock::new(()),
            lines: Mutex::default(),
        }
    }

    pub(crate) fn attach(&self, notify: Notifier) -> io::Result<()> {
        // Also covers names introduced by a kernel-side rename and not looked up again.
        if self.caches_metadata() {
            match notify.inc_epoch() {
                Ok(()) => self.epoch.store(true, Ordering::Release),
                Err(err) => self.degrade(&err),
            }
        }
        self.notifier
            .set(notify)
            .map_err(|_| io::Error::other("cache already attached"))
    }

    pub(crate) fn verify_metadata(&self, mount: &std::path::Path, probe: &probe::Probe) {
        if self.degraded.load(Ordering::Acquire) {
            return;
        }
        let result = self
            .notifier
            .get()
            .ok_or_else(|| io::Error::other("cache not attached"))
            .and_then(|notify| probe.run(mount, notify));
        match result {
            Ok(()) => self.metadata_verified.store(true, Ordering::Release),
            Err(error) => self.degrade(&error),
        }
    }

    /// Whether page-cache fills must be recorded for the page sweep.
    ///
    /// Native Linux marks direct reads with a lock owner; a fill has none. On
    /// a mount without kernel caching and with a revocable grant, a fill is
    /// released only after the live check and is invalidated by the next sweep.
    pub(super) fn guards_page_fills(&self, revocable: bool, native: bool) -> bool {
        self.sweeps_pages() && revocable && native
    }

    pub(crate) fn sweeps_pages(&self) -> bool {
        matches!(self.policy, KernelCache::Off | KernelCache::Delegated(_))
    }

    fn caches_metadata(&self) -> bool {
        matches!(
            self.policy,
            KernelCache::Workspace(_) | KernelCache::Delegated(_)
        )
    }

    pub(super) fn fill(&self) -> Result<Fill<'_>, Errno> {
        self.check_live()?;
        // Only a workspace TTL publication drains this gate. Page fills use
        // their own publication gate, which covers no backend work.
        let guard = if self.caches_metadata() {
            Some(self.fills.read().map_err(|_| Errno::EIO)?)
        } else {
            None
        };
        self.check_live()?;
        Ok(Fill {
            cache: self,
            _guard: guard,
            returned: Cell::new(None),
        })
    }

    pub(crate) fn check_live(&self) -> Result<(), Errno> {
        if self.revoked.load(Ordering::Acquire) {
            Err(Errno::ESTALE)
        } else {
            Ok(())
        }
    }

    fn degrade(&self, error: &io::Error) {
        if !self.degraded.swap(true, Ordering::AcqRel) {
            eprintln!("casfs: kernel metadata cache disabled (zero TTL, direct I/O): {error}");
        }
    }

    pub(super) fn reading(&self) {
        if self.sweeping.load(Ordering::Acquire) {
            self.page_fill.store(true, Ordering::Release);
        }
    }

    pub(super) fn flags(&self, ino: Inode, write: bool) -> FopenFlags {
        if self.policy == KernelCache::Immutable && !write {
            return FopenFlags::FOPEN_KEEP_CACHE;
        }
        if matches!(self.policy, KernelCache::Workspace(_)) {
            self.reading();
            // Direct I/O does not preclude clean, file-backed private mappings.
            self.lines.lock().unwrap().pages.insert(ino);
        }
        FopenFlags::FOPEN_DIRECT_IO
    }

    pub(super) fn last_close(&self, ino: Inode) {
        if matches!(self.policy, KernelCache::Workspace(_)) {
            // Linux retains a handle while its mapping is live. The next OPEN
            // has no KEEP_CACHE, so closed pages cannot be reused by a reader.
            self.lines.lock().unwrap().pages.remove(&ino);
        }
    }

    fn drain(&self) -> io::Result<RwLockWriteGuard<'_, ()>> {
        self.fills
            .write()
            .map_err(|_| io::Error::other("cache gate poisoned"))
    }

    fn live_lines(&self) -> Lines {
        let mut lines = self.lines.lock().unwrap();
        let now = Instant::now();
        lines.attrs.retain(|_, end| *end >= now);
        lines.clone()
    }

    fn invalidate(&self, lines: &Lines) -> io::Result<()> {
        let notify = self
            .notifier
            .get()
            .ok_or_else(|| io::Error::other("cache not attached"))?;
        // A live private mapping can refill without a new OPEN.
        for &ino in &lines.pages {
            notify.inval_inode(INodeNo(ino), 0, 0)?;
        }
        for &ino in lines.attrs.keys() {
            if !lines.pages.contains(&ino) {
                notify.inval_inode(INodeNo(ino), -1, 0)?;
            }
        }
        if self.epoch.load(Ordering::Acquire) {
            notify.inc_epoch()?;
        }
        Ok(())
    }

    /// Remember the FUSE control file that aborts this mount's connection.
    pub(crate) fn set_abort_file(&self, file: PathBuf) {
        let _ = self.abort.set(file);
    }

    fn kernel(&self) -> io::Result<pages::Fuse<'_>> {
        let notifier = self
            .notifier
            .get()
            .ok_or_else(|| io::Error::other("cache not attached"))?;
        Ok(pages::Fuse {
            notifier,
            abort: self.abort.get().map(PathBuf::as_path),
        })
    }

    /// Drain and invalidate every page-cache fill published since the previous sweep.
    #[cfg(test)]
    pub(crate) fn sweep_pages(&self) -> io::Result<usize> {
        if !self.sweeps_pages() {
            return Ok(0);
        }
        self.pages.sweep(&self.kernel()?)
    }

    /// Admit page fills as if the sweeper ran.
    #[cfg(test)]
    pub(crate) fn arm_pages(&self) {
        self.pages.arm_for_test();
    }

    /// Sweep page-cache fills until [`Cache::stop_page_sweeps`]; fills are
    /// admitted only while this runs.
    ///
    /// Before returning, refuses every later fill and invalidates every
    /// recorded inode, since the FUSE session can outlive the sweeps. Returns
    /// the error that failed the mount closed (see [`pages`]).
    pub(crate) fn run_page_sweeps(&self) -> io::Result<()> {
        let kernel = self.kernel()?;
        self.pages.run(&kernel)
    }

    /// Make [`Cache::run_page_sweeps`] close fills and return.
    pub(crate) fn stop_page_sweeps(&self) {
        self.pages.stop();
    }

    /// A live check saw the grant change (`ESTALE` or `EACCES`).
    ///
    /// From then on a page that misses its sweep deadline fails page fills closed.
    pub(crate) fn observe_grant_change(&self) {
        self.pages.observe_change();
    }

    pub(crate) fn publishing(&self) -> io::Result<RwLockWriteGuard<'_, ()>> {
        self.prepare_with(|lines| self.invalidate(lines))
    }

    fn prepare_with(
        &self,
        mut notify: impl FnMut(&Lines) -> io::Result<()>,
    ) -> io::Result<RwLockWriteGuard<'_, ()>> {
        let mut guard = self.drain()?;
        for _ in 0..SWEEPS {
            if self.revoked.load(Ordering::Acquire) {
                return Err(io::Error::from_raw_os_error(libc::ESTALE));
            }
            self.page_fill.store(false, Ordering::Release);
            self.sweeping.store(true, Ordering::Release);
            let lines = self.live_lines();
            drop(guard);
            // Kernel notification can await a FUSE request. Run it with no fill gate held.
            let ack = notify(&lines);
            guard = self.drain()?;
            self.sweeping.store(false, Ordering::Release);
            if let Err(e) = ack {
                self.degrade(&e);
                return Err(e);
            }
            if self.revoked.load(Ordering::Acquire) {
                return Err(io::Error::from_raw_os_error(libc::ESTALE));
            }
            if !self.page_fill.load(Ordering::Acquire) {
                self.lines.lock().unwrap().attrs.clear();
                return Ok(guard);
            }
        }
        let e = io::Error::from_raw_os_error(libc::EBUSY);
        self.degrade(&e);
        Err(e)
    }

    pub(crate) fn revoke(&self) -> io::Result<()> {
        let start = Instant::now();
        self.revoked.store(true, Ordering::Release);
        let guard = self.drain()?;
        let lines = self.live_lines();
        drop(guard);
        let drained = Instant::now();
        if self.sweeps_pages() {
            // Refuse later fills now; the sweeper ends those in flight and evicts the recorded ones.
            self.pages.revoke();
        }
        self.invalidate(&lines)?;
        let ack = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        eprintln!(
            "casfs: fence invalidated ack_ns={} drain_us={} notify_us={} attrs={} files={}",
            i128::from(ack.tv_sec) * 1_000_000_000 + i128::from(ack.tv_nsec),
            (drained - start).as_micros(),
            drained.elapsed().as_micros(),
            lines.attrs.len(),
            lines.pages.len()
        );
        Ok(())
    }
}

fn reply_ttl(bound: Duration, age: Duration) -> Duration {
    bound.saturating_sub(age + TICKS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_drains_a_delayed_reply_and_prunes_expired_attributes() {
        use std::sync::mpsc::channel;
        let cache = Cache::new(KernelCache::Workspace(Duration::from_secs(1)));
        let (entered, waiting) = channel();
        let now = Instant::now();
        cache
            .lines
            .lock()
            .unwrap()
            .attrs
            .extend((2..LIMIT as u64 + 2).map(|ino| (ino, now - Duration::from_secs(3))));
        let fill = cache.fill().unwrap();
        cache.flags(7, true);
        assert!(!fill.ttl(now, 7).is_zero());
        std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                entered.send(()).unwrap();
                drop(
                    cache
                        .prepare_with(|lines| {
                            assert_eq!(lines.attrs.len(), 1);
                            assert!(lines.pages.contains(&7));
                            let ordinary = cache.fill().unwrap();
                            assert!(ordinary.ttl(Instant::now(), 8).is_zero());
                            Ok(())
                        })
                        .unwrap(),
                );
            });
            waiting.recv().unwrap();
            // A reply in progress retains its read guard until submission.
            assert!(cache.fills.try_write().is_err());
            drop(fill);
            task.join().unwrap();
        });
    }

    #[test]
    fn page_fills_need_a_notifier_and_cache_off() {
        let detached = Cache::new(KernelCache::Off);
        assert_eq!(
            detached
                .fill()
                .unwrap()
                .admit_page(2, 0, 4096, Box::new(|| ()))
                .err(),
            Some(Errno::EIO)
        );
        assert!(detached.sweep_pages().is_err());
        for policy in [
            KernelCache::Workspace(Duration::from_millis(250)),
            KernelCache::Immutable,
        ] {
            let cache = Cache::new(policy);
            let (notifier, _peer) = dummy_notifier();
            let _ = cache.notifier.set(notifier);
            cache.arm_pages();
            assert_eq!(
                cache
                    .fill()
                    .unwrap()
                    .admit_page(2, 0, 4096, Box::new(|| ()))
                    .err(),
                Some(Errno::EIO)
            );
            assert_eq!(cache.sweep_pages().unwrap(), 0);
        }
    }

    #[test]
    fn delegated_ttl_requires_observed_kernel_eviction() {
        let bound = Duration::from_millis(125);
        let cache = Cache::new(KernelCache::Delegated(bound));
        let ttl = || cache.fill().unwrap().ttl_until(Instant::now(), 2, || bound);
        assert_eq!(ttl(), Duration::ZERO);
        cache.metadata_verified.store(true, Ordering::Release);
        assert!((Duration::from_millis(1)..=reply_ttl(bound, Duration::ZERO)).contains(&ttl()));
        cache.degrade(&io::Error::other("kernel kept a cached entry"));
        assert_eq!(ttl(), Duration::ZERO);
    }

    #[test]
    fn sweep_waits_for_a_reply_being_sent_but_not_for_backend_work() {
        let cache = Cache::new(KernelCache::Off);
        let (notifier, _peer) = dummy_notifier();
        let _ = cache.notifier.set(notifier);
        cache.arm_pages();
        // An unrelated request admitted and paused in the backend: it holds its `Fill`.
        let paused = cache.fill().unwrap();
        let fill = cache.fill().unwrap();
        let flight = fill.admit_page(5, 0, 4096, Box::new(|| ())).unwrap();
        let published = flight.publish().unwrap();
        std::thread::scope(|scope| {
            let sweep = scope.spawn(|| cache.sweep_pages());
            // A reply is still being sent, so the drain waits for it.
            std::thread::sleep(Duration::from_millis(30));
            assert!(!sweep.is_finished());
            drop(published);
            // Then the sweep completes while the paused request is still running.
            assert_eq!(sweep.join().unwrap().unwrap(), 1);
        });
        drop(paused);
    }

    /// A notifier and the peer that receives its notifications, unread.
    fn dummy_notifier() -> (Notifier, std::os::unix::net::UnixDatagram) {
        // An initialized session over a socket pair. Nothing reads its output.
        let (ours, theirs) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let session = std::thread::spawn(move || {
            struct Nothing;
            impl fuser::Filesystem for Nothing {}
            let acl = fuser::SessionACL::All;
            fuser::Session::from_fd(Nothing, theirs.into(), acl, fuser::Config::default())
                .unwrap()
                .notifier()
        });
        let mut init = [0u8; 104];
        for (at, word) in [(0, 104u32), (4, 26), (8, 1), (40, 7), (44, 38), (48, 65536)] {
            init[at..at + 4].copy_from_slice(&word.to_ne_bytes());
        }
        ours.send(&init).unwrap();
        (session.join().unwrap(), ours)
    }

    #[test]
    fn lean_open_and_lease_vectors() {
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../prototypes/cas-provider-laws/vectors/kernel-lease.json"
        ))
        .unwrap();
        let bound = Duration::from_millis(v["bound_ms"].as_u64().unwrap());
        for row in v["opens"].as_array().unwrap() {
            let mode = match row["mode"].as_str().unwrap() {
                "workspace" => KernelCache::Workspace(bound),
                "immutable" => KernelCache::Immutable,
                "off" => KernelCache::Off,
                _ => panic!("bad vector"),
            };
            let cache = Cache::new(mode);
            assert_eq!(mode.require_broker_off().is_ok(), row["broker_admits"]);
            let flags = cache.flags(2, row["write"].as_bool().unwrap());
            assert_eq!(flags.contains(FopenFlags::FOPEN_DIRECT_IO), row["direct"]);
            assert_eq!(flags.contains(FopenFlags::FOPEN_KEEP_CACHE), row["keep"]);
            assert_eq!(cache.live_lines().pages.contains(&2), row["track_pages"]);
        }
        let cache = Cache::new(KernelCache::Workspace(bound));
        for row in v["hits"].as_array().unwrap() {
            let age = Duration::from_millis(row["age_ms"].as_u64().unwrap());
            assert_eq!(age < bound, row["hit"]);
            assert_eq!(
                reply_ttl(bound, age).as_millis() as u64,
                row["reply_ttl_ms"]
            );
        }
        for row in v["changes"].as_array().unwrap() {
            let cache = Cache::new(KernelCache::Workspace(bound));
            assert!(matches!(
                row["op"].as_str(),
                Some("cut" | "fork" | "remove" | "attach")
            ));
            let notify_failed = cache
                .prepare_with(|_| Err(io::Error::other("not acknowledged")))
                .is_ok();
            assert_eq!(notify_failed, row["before_ack"]);
            assert!(cache.fill().unwrap().ttl(Instant::now(), 2).is_zero());
            assert_eq!(
                cache
                    .prepare_with(|_| {
                        let _ordinary_request = cache.fill().unwrap();
                        cache.reading();
                        Ok(())
                    })
                    .is_ok(),
                row["after_refill"]
            );
            assert_eq!(cache.prepare_with(|_| Ok(())).is_ok(), row["after_ack"]);
        }
        // No kernel acknowledgement: a control must not publish or reopen the
        // gate as if invalidation succeeded. Revocation latches even on failure.
        assert!(cache.publishing().is_err());
        assert!(cache.revoke().is_err());
        assert_eq!(cache.fill().err(), Some(Errno::ESTALE));
    }
}
