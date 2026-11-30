//! Page-cache fills on a revocable mount with kernel caching off, and the sweep
//! that evicts them.
//!
//! A fill is a READ without the lock-owner marker of Linux direct I/O: an mmap
//! fault or readahead. Its reply puts pages in the kernel page cache, which a
//! later access can read without FUSE. Availability comes first: a healthy
//! mount never stops because a backend read was slow. Rules:
//!
//! - A fill is admitted before its backend read. It waits, at most one period
//!   plus the deadline, until the sweeper runs and one of [`PAGE_INODES`]
//!   record slots is free; then it is refused with `EIO`. All waiting thus
//!   comes before the final live check.
//! - After that check the fill is published: it holds the publication gate
//!   until its reply is sent, and never waits for room. The gate covers no
//!   backend work, so a drain waits only for replies being sent.
//! - A drain takes every published extent at most [`PAGE_SWEEP`] after the
//!   oldest one, and its invalidations are due [`SWEEP_DEADLINE`] later. A
//!   fill still in flight is not drained; it gets its own clock when it
//!   publishes. Extents are kept apart, so a cold page between two filled
//!   ranges is not invalidated.
//! - An extent being refilled is skipped. Linux reads only pages it does not
//!   cache, so the old page is gone, and its invalidation would wait for the
//!   refill's backend read.
//! - A missed deadline alone does not stop the mount: the sweep keeps
//!   waiting. Only when a grant change has been observed and a published page
//!   missed its deadline does the mount fail closed. It refuses fills, ends
//!   fills in flight with `EIO`, invalidates every recorded inode whole, waits
//!   up to the deadline, then aborts the FUSE connection.
//! - Stopping or revoking closes fills the same way, and aborts only when the
//!   final invalidations miss the deadline.
//!
//! Limit: Linux 7.3 rejects notifications once the connection is aborted, and
//! the abort does not evict cached pages. A page whose invalidation the kernel
//! has not applied by the abort may stay readable through an existing mapping.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::thread::Scope;
use std::time::{Duration, Instant};

use fuser::{Errno, INodeNo, Notifier};

use crate::backend::Inode;

/// Longest time from a fill's publication to the drain that takes it.
///
/// With [`SWEEP_DEADLINE`], a page filled on a guarded mount stays readable
/// without another READ for at most this period plus the deadline, unless
/// the kernel applies the invalidation late.
pub(crate) const PAGE_SWEEP: Duration = Duration::from_millis(100);
/// Time the kernel has to apply one drain's invalidations.
pub(crate) const SWEEP_DEADLINE: Duration = Duration::from_millis(100);
/// Most distinct inodes in flight or recorded between two drains.
pub(crate) const PAGE_INODES: usize = 1024;
/// Threads started per drain to send its invalidations.
const NOTIFIERS: usize = 4;
/// Most separate extents kept for one inode; more are merged into one.
const EXTENTS: usize = 64;

/// A filled byte range `[start, end)` of an inode, or all of its pages.
pub(crate) type Range = Option<(u64, u64)>;

/// Ends a fill in flight early, with `EIO`.
pub(crate) type Cancel = Box<dyn FnOnce() + Send>;

/// The kernel side of a sweep.
pub(crate) trait Kernel: Sync {
    /// Invalidate the cached pages of `ino` in `[start, end)`, or all of them.
    ///
    /// The kernel reports `ENOENT` for an evicted inode, which has no pages;
    /// that counts as success.
    fn invalidate(&self, ino: Inode, range: Range) -> io::Result<()>;

    /// Abort the FUSE connection: pending requests end and later ones fail.
    fn abort(&self) -> io::Result<()>;
}

/// The kernel side of a mounted session.
pub(crate) struct Fuse<'a> {
    pub(crate) notifier: &'a Notifier,
    /// The connection's `abort` file in the FUSE control filesystem.
    pub(crate) abort: Option<&'a Path>,
}

impl Kernel for Fuse<'_> {
    fn invalidate(&self, ino: Inode, range: Range) -> io::Result<()> {
        let (offset, len) = match range {
            // A zero length would mean every page from `offset` on.
            Some((start, end)) => (start, end.saturating_sub(start).max(1)),
            None => (0, 0),
        };
        let wide =
            |n: u64| i64::try_from(n).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput));
        self.notifier
            .inval_inode(INodeNo(ino), wide(offset)?, wide(len)?)
    }

    fn abort(&self) -> io::Result<()> {
        let file = self
            .abort
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no FUSE control file"))?;
        std::fs::write(file, b"1")
    }
}

/// A fill admitted and not yet published.
struct Flying {
    ino: Inode,
    extent: (u64, u64),
    cancel: Option<Cancel>,
}

/// An invalidation to send: listed extents, or the whole inode.
struct Job {
    key: u64,
    ino: Inode,
    extents: Option<Vec<(u64, u64)>>,
}

/// An invalidation sent or queued and not yet applied.
struct Pending {
    ino: Inode,
    due: Instant,
    /// After a kernel error: when to send it again, whole.
    retry: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// The sweeper runs; fills wait for it.
    armed: bool,
    stopping: bool,
    /// A live check has observed a grant change.
    changed: bool,
    /// An invalidation missed its deadline.
    late: bool,
    /// Times an invalidation was first seen late.
    lates: u64,
    next: u64,
    flying: HashMap<u64, Flying>,
    /// In-flight fills plus one if recorded, per inode: the record slots.
    slots: HashMap<Inode, usize>,
    /// Published extents of each inode since the last drain.
    recorded: HashMap<Inode, Vec<(u64, u64)>>,
    /// When the oldest extent in `recorded` was published.
    since: Option<Instant>,
    queue: VecDeque<Job>,
    pending: HashMap<u64, Pending>,
}

impl State {
    fn key(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn release(&mut self, ino: Inode) {
        if let Some(count) = self.slots.get_mut(&ino) {
            *count -= 1;
            if *count == 0 {
                self.slots.remove(&ino);
            }
        }
    }

    /// Queue an invalidation due by `due`.
    fn queue(&mut self, ino: Inode, extents: Option<Vec<(u64, u64)>>, due: Instant) {
        let key = self.key();
        self.pending.insert(
            key,
            Pending {
                ino,
                due,
                retry: None,
            },
        );
        self.queue.push_back(Job { key, ino, extents });
    }
}

/// Page-cache fills of one mount.
pub(crate) struct Pages {
    publish: RwLock<()>,
    state: Mutex<State>,
    wake: Condvar,
    closed: AtomicBool,
    capacity: usize,
}

impl Default for Pages {
    fn default() -> Self {
        Self::with_capacity(PAGE_INODES)
    }
}

/// Proof that a fill is published; keep it until the reply is sent.
pub(crate) type Published<'a> = RwLockReadGuard<'a, ()>;

/// A fill admitted before its backend read. Dropping it abandons the fill.
pub(crate) struct Flight<'a> {
    pages: &'a Pages,
    id: u64,
}

impl<'a> Flight<'a> {
    /// Publish the fill after its final live check.
    ///
    /// Never waits for room: the slot was reserved on admission. Refused with
    /// `EIO` once fills are closed or the fill was ended early.
    pub(crate) fn publish(self) -> Result<Published<'a>, Errno> {
        let pages = self.pages;
        let gate = pages.publish.read().unwrap_or_else(|e| e.into_inner());
        // Read under the gate, which closing holds exclusively.
        if pages.closed() {
            return Err(Errno::EIO);
        }
        let mut state = pages.state();
        let fill = state.flying.remove(&self.id).ok_or(Errno::EIO)?;
        let extents = state.recorded.entry(fill.ino).or_default();
        let fresh = extents.is_empty();
        add_extent(extents, fill.extent);
        if !fresh {
            // The record already holds a slot for this inode.
            state.release(fill.ino);
        }
        if state.since.is_none() {
            state.since = Some(Instant::now());
            pages.wake.notify_all();
        }
        Ok(gate)
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut state = self.pages.state();
        if let Some(fill) = state.flying.remove(&self.id) {
            state.release(fill.ino);
            self.pages.wake.notify_all();
        }
    }
}

impl Pages {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            publish: RwLock::default(),
            state: Mutex::default(),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
            capacity,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_until<'s>(
        &'s self,
        state: MutexGuard<'s, State>,
        at: Option<Instant>,
    ) -> MutexGuard<'s, State> {
        match at {
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                let waited = self.wake.wait_timeout(state, left);
                waited.unwrap_or_else(|e| e.into_inner()).0
            }
            None => self.wake.wait(state).unwrap_or_else(|e| e.into_inner()),
        }
    }

    /// Whether the mount refuses fills.
    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Admit a fill of `[start, end)` of `ino` before its backend read.
    ///
    /// Waits until the sweeper runs and a slot is free. Refused with `EIO`
    /// once fills are closed, or when neither happens within one period plus
    /// the deadline. `cancel` ends the fill early when fills close.
    pub(crate) fn admit(
        &self,
        ino: Inode,
        start: u64,
        end: u64,
        cancel: Option<Cancel>,
    ) -> Result<Flight<'_>, Errno> {
        let give_up = Instant::now() + PAGE_SWEEP + SWEEP_DEADLINE;
        let mut state = self.state();
        loop {
            if self.closed() {
                return Err(Errno::EIO);
            }
            if state.armed && (state.slots.contains_key(&ino) || state.slots.len() < self.capacity)
            {
                *state.slots.entry(ino).or_default() += 1;
                let id = state.key();
                let extent = (start, end.max(start.saturating_add(1)));
                state.flying.insert(
                    id,
                    Flying {
                        ino,
                        extent,
                        cancel,
                    },
                );
                return Ok(Flight { pages: self, id });
            }
            if Instant::now() >= give_up {
                return Err(Errno::EIO);
            }
            state = self.wait_until(state, Some(give_up));
        }
    }

    /// A live check observed a grant change: from now on a missed deadline fails closed.
    pub(crate) fn observe_change(&self) {
        self.state().changed = true;
        self.wake.notify_all();
    }

    /// Refuse every later fill; the sweeper then closes them (see [`Pages::run`]).
    pub(crate) fn revoke(&self) {
        self.observe_change();
        self.latch();
        self.wake.notify_all();
    }

    /// Ask [`Pages::run`] to close fills and return.
    pub(crate) fn stop(&self) {
        self.state().stopping = true;
        self.wake.notify_all();
    }

    fn arm(&self) {
        self.state().armed = true;
        self.wake.notify_all();
    }

    fn latch(&self) {
        let _gate = self.publish.write().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::Release);
    }

    /// Take every published extent and queue its invalidation; returns the inodes queued.
    fn drain(&self) -> usize {
        let _gate = self.publish.write().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state();
        state.since = None;
        let due = Instant::now() + SWEEP_DEADLINE;
        let mut batch: Vec<_> = state.recorded.drain().collect();
        batch.sort_unstable_by_key(|&(ino, _)| ino);
        let queued = batch.len();
        for (ino, extents) in batch {
            state.release(ino);
            state.queue(ino, Some(extents), due);
        }
        self.wake.notify_all();
        queued
    }

    /// Take the next queued invalidation and the ranges it must send.
    ///
    /// Extents being refilled are left out.
    fn next_job(&self) -> Option<(u64, Inode, Vec<Range>)> {
        let mut state = self.state();
        let job = state.queue.pop_front()?;
        let ranges = match job.extents {
            None => vec![None],
            Some(extents) => {
                let busy: Vec<_> = state
                    .flying
                    .values()
                    .filter(|fill| fill.ino == job.ino)
                    .map(|fill| fill.extent)
                    .collect();
                subtract(extents, &busy).into_iter().map(Some).collect()
            }
        };
        Some((job.key, job.ino, ranges))
    }

    fn resolve(&self, key: u64, result: io::Result<()>) {
        let mut state = self.state();
        match result {
            Ok(()) => {
                state.pending.remove(&key);
                if state.pending.is_empty() {
                    state.late = false;
                }
            }
            Err(error) => {
                if let Some(pending) = state.pending.get_mut(&key) {
                    eprintln!(
                        "casfs: page invalidation of inode {} failed: {error}",
                        pending.ino
                    );
                    pending.retry = Some(Instant::now() + SWEEP_DEADLINE);
                }
            }
        }
        self.wake.notify_all();
    }

    /// Send queued invalidations until none is left.
    fn work(&self, kernel: &dyn Kernel) {
        while let Some((key, ino, ranges)) = self.next_job() {
            let result = ranges
                .into_iter()
                .try_for_each(|range| kernel.invalidate(ino, range));
            self.resolve(key, result);
        }
    }

    fn spawn<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        kernel: &'scope dyn Kernel,
        jobs: usize,
    ) {
        for _ in 0..jobs.min(NOTIFIERS) {
            scope.spawn(move || self.work(kernel));
        }
    }

    /// Refuse fills, end fills in flight with `EIO`, and queue a whole-inode
    /// invalidation of every recorded or pending inode.
    ///
    /// Returns the inodes of the fills ended and of the invalidations queued.
    fn shut(&self) -> (Vec<Inode>, Vec<Inode>) {
        self.latch();
        let mut state = self.state();
        let flying: Vec<Flying> = state.flying.drain().map(|(_, fill)| fill).collect();
        state.slots.clear();
        state.since = None;
        state.late = false;
        let mut all: Vec<Inode> = state.recorded.drain().map(|(ino, _)| ino).collect();
        all.extend(state.pending.drain().map(|(_, pending)| pending.ino));
        state.queue.clear();
        all.sort_unstable();
        all.dedup();
        let due = Instant::now() + SWEEP_DEADLINE;
        for &ino in &all {
            state.queue(ino, None, due);
        }
        self.wake.notify_all();
        drop(state);
        let mut ended: Vec<Inode> = flying.iter().map(|fill| fill.ino).collect();
        ended.sort_unstable();
        // End fills first, so that no invalidation waits for their backend reads.
        for cancel in flying.into_iter().filter_map(|fill| fill.cancel) {
            cancel();
        }
        (ended, all)
    }

    /// After an abort the kernel rejects notifications: forget what is pending.
    fn aborted(&self) {
        let mut state = self.state();
        state.pending.clear();
        state.queue.clear();
        state.late = false;
    }

    /// Wait until every pending invalidation is applied, or `deadline`.
    fn settle(&self, deadline: Instant) -> bool {
        let mut state = self.state();
        loop {
            if state.pending.is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            state = self.wait_until(state, Some(deadline));
        }
    }

    /// Close fills (see [`Pages::shut`]), wait for the invalidations, then
    /// abort if `abort` or if they missed the deadline.
    fn finish<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        kernel: &'scope dyn Kernel,
        abort: bool,
    ) -> bool {
        let (_, all) = self.shut();
        self.spawn(scope, kernel, all.len());
        let applied = self.settle(Instant::now() + SWEEP_DEADLINE);
        if !applied {
            eprintln!(
                "casfs: the kernel did not apply every final page invalidation within \
                 {SWEEP_DEADLINE:?}; pages of {} inodes may stay cached",
                self.state().pending.len()
            );
        }
        if abort || !applied {
            if let Err(error) = kernel.abort() {
                eprintln!("casfs: FUSE connection abort failed: {error}");
            }
            self.aborted();
        }
        applied
    }

    /// Sweep until [`Pages::stop`] or a revocation, then close fills.
    ///
    /// Fills are admitted only while this runs. An idle mount waits without
    /// waking. Returns the error that failed the mount closed, or that the
    /// final invalidations missed the deadline.
    pub(crate) fn run(&self, kernel: &dyn Kernel) -> io::Result<()> {
        std::thread::scope(|scope| {
            self.arm();
            let mut state = self.state();
            loop {
                let now = Instant::now();
                if state.stopping || self.closed() {
                    drop(state);
                    return if self.finish(scope, kernel, false) {
                        Ok(())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "final page invalidations missed the deadline",
                        ))
                    };
                }
                let overdue = state.pending.values().any(|pending| pending.due <= now);
                if overdue && !state.late {
                    state.lates += 1;
                    if !state.changed {
                        eprintln!(
                            "casfs: a page invalidation is past its {SWEEP_DEADLINE:?} deadline; \
                             waiting, since no grant change was observed"
                        );
                    }
                }
                state.late = overdue;
                if state.changed && state.late {
                    drop(state);
                    self.finish(scope, kernel, true);
                    return Err(io::Error::other(
                        "a grant change was observed and a published page missed its \
                         invalidation deadline: page fills failed closed",
                    ));
                }
                let mut jobs = 0;
                let State { pending, queue, .. } = &mut *state;
                for (&key, entry) in pending.iter_mut() {
                    if entry.retry.is_some_and(|retry| retry <= now) {
                        entry.retry = None;
                        queue.push_back(Job {
                            key,
                            ino: entry.ino,
                            extents: None,
                        });
                        jobs += 1;
                    }
                }
                if state.since.is_some_and(|since| since + PAGE_SWEEP <= now) {
                    drop(state);
                    jobs += self.drain();
                    state = self.state();
                }
                if jobs > 0 {
                    drop(state);
                    self.spawn(scope, kernel, jobs);
                    state = self.state();
                    continue;
                }
                let next = state
                    .pending
                    .values()
                    .flat_map(|pending| [Some(pending.due).filter(|&due| due > now), pending.retry])
                    .chain([state.since.map(|since| since + PAGE_SWEEP)])
                    .flatten()
                    .min();
                state = self.wait_until(state, next);
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn arm_for_test(&self) {
        self.arm();
    }

    /// Drain and send every invalidation on this thread; returns the inodes drained.
    #[cfg(test)]
    pub(crate) fn sweep(&self, kernel: &dyn Kernel) -> io::Result<usize> {
        let drained = self.drain();
        self.work(kernel);
        match self.state().pending.len() {
            0 => Ok(drained),
            _ => Err(io::Error::other("an invalidation failed")),
        }
    }
}

/// Add `[start, end)` to sorted, disjoint `extents`, merging what touches it.
fn add_extent(extents: &mut Vec<(u64, u64)>, (mut start, mut end): (u64, u64)) {
    extents.retain(|&(s, e)| {
        let apart = e < start || end < s;
        if !apart {
            (start, end) = (start.min(s), end.max(e));
        }
        apart
    });
    let at = extents.partition_point(|&(s, _)| s < start);
    extents.insert(at, (start, end));
    if extents.len() > EXTENTS {
        let cover = (
            extents[0].0,
            extents.iter().map(|&(_, e)| e).max().unwrap_or(end),
        );
        *extents = vec![cover];
    }
}

/// `extents` without any byte of `busy`.
fn subtract(extents: Vec<(u64, u64)>, busy: &[(u64, u64)]) -> Vec<(u64, u64)> {
    busy.iter().fold(extents, |extents, &(bs, be)| {
        extents
            .into_iter()
            .flat_map(|(s, e)| {
                if be <= s || e <= bs {
                    vec![(s, e)]
                } else {
                    [(s, bs.max(s)), (be.min(e), e)]
                        .into_iter()
                        .filter(|&(s, e)| s < e)
                        .collect()
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// Records invalidations in the order they start. Can fail range
    /// invalidations of one inode, or hold every invalidation of one inode
    /// until released or aborted, as a fill in flight holds its folio lock.
    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<(Inode, Range)>>,
        aborts: AtomicUsize,
        fail: Option<Inode>,
        hold: Option<Inode>,
        released: AtomicBool,
        abort_at: Mutex<Option<usize>>,
    }

    impl Kernel for Fake {
        fn invalidate(&self, ino: Inode, range: Range) -> io::Result<()> {
            self.log.lock().unwrap().push((ino, range));
            if range.is_some() && self.fail == Some(ino) {
                return Err(io::Error::other("injected invalidation failure"));
            }
            while self.hold == Some(ino)
                && !self.released.load(Ordering::Acquire)
                && self.aborts.load(Ordering::Acquire) == 0
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }

        fn abort(&self) -> io::Result<()> {
            *self.abort_at.lock().unwrap() = Some(self.log.lock().unwrap().len());
            self.aborts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    impl Fake {
        /// Distinct inodes invalidated whole (or by range) since the last call.
        fn take(&self, whole: bool) -> Vec<Inode> {
            let seen = std::mem::take(&mut *self.log.lock().unwrap());
            let mut inodes: Vec<_> = seen
                .into_iter()
                .filter(|(_, range)| range.is_none() == whole)
                .map(|(ino, _)| ino)
                .collect();
            inodes.sort_unstable();
            inodes.dedup();
            inodes
        }

        fn aborted(&self) -> bool {
            self.aborts.load(Ordering::Acquire) > 0
        }
    }

    impl Pages {
        fn take_jobs(&self) -> Vec<(u64, Inode, Vec<Range>)> {
            std::iter::from_fn(|| self.next_job()).collect()
        }

        /// The deadline passed with invalidations pending.
        fn note_late(&self) {
            let mut state = self.state();
            state.late = !state.pending.is_empty();
        }

        fn must_fail_closed(&self) -> bool {
            let state = self.state();
            state.changed && state.late
        }

        fn lates(&self) -> u64 {
            self.state().lates
        }

        fn idle(&self) -> bool {
            let state = self.state();
            state.pending.is_empty() && state.recorded.is_empty()
        }
    }

    fn fill(pages: &Pages, ino: Inode) {
        drop(pages.admit(ino, 0, 4096, None).unwrap().publish().unwrap());
    }

    fn vectors() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../../../../prototypes/cas-provider-laws/vectors/revocation-delivery.json"
        ))
        .unwrap()
    }

    fn numbers(value: &serde_json::Value) -> Vec<u64> {
        let mut list: Vec<u64> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_u64().unwrap())
            .collect();
        list.sort_unstable();
        list
    }

    fn sorted(mut list: Vec<u64>) -> Vec<u64> {
        list.sort_unstable();
        list
    }

    #[test]
    fn sweep_steps_match_revocation_vectors() {
        let v = vectors();
        assert_eq!(
            PAGE_SWEEP.as_millis() as u64,
            v["page_sweep_ms"].as_u64().unwrap()
        );
        assert_eq!(
            SWEEP_DEADLINE.as_millis() as u64,
            v["sweep_deadline_ms"].as_u64().unwrap()
        );
        let capacity = v["page_sweep_capacity"].as_u64().unwrap() as usize;
        for trace in v["page_sweep"].as_array().unwrap() {
            let pages = Pages::with_capacity(capacity);
            let kernel = Fake::default();
            let mut flights: Vec<(Inode, Flight<'_>)> = Vec::new();
            // The kernel's truth: inodes with a published page cached.
            let mut resident: Vec<Inode> = Vec::new();
            // Invalidations sent and not yet applied.
            let mut sent_jobs: Vec<(u64, Inode, Vec<Range>)> = Vec::new();
            for row in trace.as_array().unwrap() {
                let step = &row["step"];
                let ino = step["ino"].as_u64();
                let (mut errno, mut sent, mut whole, mut cancelled) = (0, vec![], vec![], vec![]);
                let shut = |sent_jobs: &mut Vec<_>| {
                    let (ended, all) = pages.shut();
                    *sent_jobs = pages.take_jobs();
                    (ended, all)
                };
                match step["op"].as_str().unwrap() {
                    "arm" => pages.arm(),
                    "admit" => {
                        let ino = ino.unwrap();
                        // Linux reads only a page it does not cache.
                        resident.retain(|&r| r != ino);
                        match pages.admit(ino, 0, 4096, None) {
                            Ok(flight) => flights.push((ino, flight)),
                            Err(e) => errno = e.code(),
                        }
                    }
                    "publish" => {
                        let ino = ino.unwrap();
                        errno = match flights.iter().position(|&(i, _)| i == ino) {
                            Some(at) => match flights.remove(at).1.publish() {
                                Ok(_reply_sent) => {
                                    if !resident.contains(&ino) {
                                        resident.push(ino);
                                    }
                                    0
                                }
                                Err(e) => e.code(),
                            },
                            None => libc::EIO,
                        };
                    }
                    "abandon" => {
                        let at = flights.iter().position(|&(i, _)| i == ino.unwrap());
                        drop(at.map(|at| flights.remove(at)));
                        errno = libc::EIO;
                    }
                    "observe" => {
                        pages.observe_change();
                        if pages.must_fail_closed() {
                            (cancelled, whole) = shut(&mut sent_jobs);
                        }
                    }
                    "drain" => {
                        pages.drain();
                        for (key, ino, ranges) in pages.take_jobs() {
                            if ranges.is_empty() {
                                pages.resolve(key, Ok(()));
                            } else {
                                sent.push(ino);
                                sent_jobs.push((key, ino, ranges));
                            }
                        }
                    }
                    "ack" => {
                        for (key, ino, ranges) in sent_jobs.drain(..) {
                            for range in ranges {
                                kernel.invalidate(ino, range).unwrap();
                            }
                            resident.retain(|&r| r != ino);
                            pages.resolve(key, Ok(()));
                        }
                    }
                    "late" => {
                        pages.note_late();
                        if pages.must_fail_closed() {
                            (cancelled, whole) = shut(&mut sent_jobs);
                        }
                    }
                    "close" => (cancelled, whole) = shut(&mut sent_jobs),
                    "abort" => {
                        kernel.abort().unwrap();
                        pages.aborted();
                        sent_jobs.clear();
                    }
                    op => panic!("unknown operation {op}"),
                }
                assert_eq!(i64::from(errno), row["errno"].as_i64().unwrap(), "{row}");
                assert_eq!(sorted(sent), numbers(&row["sent"]), "{row}");
                assert_eq!(sorted(whole), numbers(&row["whole"]), "{row}");
                assert_eq!(sorted(cancelled), numbers(&row["cancelled"]), "{row}");
                let state = pages.state();
                let flying = sorted(state.flying.values().map(|f| f.ino).collect());
                let recorded = sorted(state.recorded.keys().copied().collect());
                let mut pending: Vec<_> = state.pending.values().map(|p| p.ino).collect();
                pending.sort_unstable();
                pending.dedup();
                let flags = [
                    state.armed,
                    pages.closed(),
                    state.changed,
                    state.late,
                    kernel.aborted(),
                ];
                drop(state);
                let expected = ["armed", "closed", "changed", "late", "aborted"]
                    .map(|key| row[key].as_bool().unwrap());
                assert_eq!(flags, expected, "{row}");
                assert_eq!(flying, numbers(&row["flights"]), "{row}");
                assert_eq!(recorded, numbers(&row["recorded"]), "{row}");
                assert_eq!(pending, numbers(&row["pending"]), "{row}");
                assert_eq!(sorted(resident.clone()), numbers(&row["resident"]), "{row}");
            }
        }
    }

    /// Replay timed ticks: at one instant, drains, then resolutions, then fills.
    fn replay_ticks(scenario: &serde_json::Value) {
        let mut events: Vec<(u64, u8, &serde_json::Value)> = Vec::new();
        for tick in scenario["ticks"].as_array().unwrap() {
            events.push((tick["drain_ms"].as_u64().unwrap(), 0, tick));
            events.push((tick["done_ms"].as_u64().unwrap(), 1, tick));
        }
        for fill in scenario["fills"].as_array().unwrap() {
            events.push((fill["t_ms"].as_u64().unwrap(), 2, fill));
        }
        events.sort_by_key(|&(t, kind, _)| (t, kind));
        for sample in scenario["samples"].as_array().unwrap() {
            let t = sample["t_ms"].as_u64().unwrap();
            let pages = Pages::default();
            pages.arm();
            let kernel = Fake::default();
            let mut resident: Vec<(u64, u64)> = Vec::new();
            let (mut jobs, mut drained_at) = (Vec::new(), 0);
            for &(at, kind, event) in events.iter().filter(|e| e.0 <= t) {
                match kind {
                    0 => {
                        pages.drain();
                        (jobs, drained_at) = (pages.take_jobs(), at);
                    }
                    1 if event["acked"].as_bool().unwrap() => {
                        for (key, ino, ranges) in jobs.drain(..) {
                            for range in ranges {
                                kernel.invalidate(ino, range).unwrap();
                            }
                            resident.retain(|&(i, d)| !(i == ino && d < drained_at));
                            pages.resolve(key, Ok(()));
                        }
                    }
                    1 => {
                        // Failed closed: whole-inode invalidations, then the abort.
                        let (_, whole) = pages.shut();
                        if event["applied"].as_bool().unwrap() {
                            for (key, ino, ranges) in pages.take_jobs() {
                                for range in ranges {
                                    kernel.invalidate(ino, range).unwrap();
                                }
                                pages.resolve(key, Ok(()));
                            }
                            resident.retain(|(ino, _)| !whole.contains(ino));
                        }
                        kernel.abort().unwrap();
                        pages.aborted();
                    }
                    _ => {
                        let ino = event["ino"].as_u64().unwrap();
                        let published = event["live"].as_bool().unwrap()
                            && pages
                                .admit(ino, 0, 4096, None)
                                .and_then(Flight::publish)
                                .is_ok();
                        if published {
                            resident.push((ino, at));
                        }
                    }
                }
            }
            resident.sort_unstable();
            let expected: Vec<(u64, u64)> = sample["resident"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p[0].as_u64().unwrap(), p[1].as_u64().unwrap()))
                .collect();
            assert_eq!(resident, expected, "{sample}");
        }
    }

    #[test]
    fn delayed_residency_matches_revocation_vectors() {
        let v = vectors();
        replay_ticks(&v["page_residency_delayed"]);
        // An abort without applied invalidations evicts nothing.
        replay_ticks(&v["page_residency_abort"]);
    }

    /// A slow refill holds the folio lock of a page whose old copy the sweep
    /// is invalidating. Without a grant change the sweep waits; the mount stays open.
    #[test]
    fn late_invalidation_without_a_grant_change_keeps_the_mount_open() {
        let pages = Pages::default();
        let kernel = Fake {
            hold: Some(7),
            ..Fake::default()
        };
        std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| pages.run(&kernel));
            fill(&pages, 7);
            fill(&pages, 9);
            std::thread::sleep(PAGE_SWEEP + 3 * SWEEP_DEADLINE);
            assert_eq!(pages.lates(), 1);
            assert!(!kernel.aborted() && !pages.closed());
            // Fills are still admitted and swept.
            fill(&pages, 11);
            kernel.released.store(true, Ordering::Release);
            while !pages.idle() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(kernel.take(false), [7, 9, 11]);
            pages.stop();
            sweeper.join().unwrap().unwrap();
        });
        assert!(!kernel.aborted());
    }

    /// After a grant change, a page past its deadline fails the mount closed:
    /// fills are refused and ended, every inode is invalidated whole, then the
    /// connection is aborted.
    #[test]
    fn observed_change_and_missed_deadline_invalidate_every_inode_before_abort() {
        let pages = Pages::default();
        let kernel = Fake {
            hold: Some(7),
            ..Fake::default()
        };
        let ended = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| pages.run(&kernel));
            fill(&pages, 7);
            std::thread::sleep(PAGE_SWEEP + 2 * SWEEP_DEADLINE);
            assert!(!kernel.aborted() && !pages.closed());
            // 7 is pending past its deadline, 9 recorded, 11 in flight.
            fill(&pages, 9);
            let flag = ended.clone();
            let cancel: Cancel = Box::new(move || flag.store(true, Ordering::Release));
            let in_flight = pages.admit(11, 0, 4096, Some(cancel)).unwrap();
            pages.observe_change();
            let error = sweeper.join().unwrap().unwrap_err();
            assert!(error.to_string().contains("failed closed"), "{error}");
            assert_eq!(in_flight.publish().err(), Some(Errno::EIO));
        });
        assert!(ended.load(Ordering::Acquire));
        assert_eq!(kernel.aborts.load(Ordering::Acquire), 1);
        let abort_at = kernel.abort_at.lock().unwrap().unwrap();
        let log = kernel.log.lock().unwrap().clone();
        let whole: Vec<_> = log[..abort_at]
            .iter()
            .filter(|(_, range)| range.is_none())
            .map(|&(ino, _)| ino)
            .collect();
        assert_eq!(sorted(whole), [7, 9], "{log:?}");
        assert_eq!(pages.admit(7, 0, 4096, None).err(), Some(Errno::EIO));
    }

    /// Capacity is reserved on admission, before the final live check;
    /// publication never waits for room.
    #[test]
    fn capacity_waits_come_before_the_live_check() {
        let pages = Pages::with_capacity(1);
        pages.arm();
        let flight = pages.admit(7, 0, 4096, None).unwrap();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| pages.admit(9, 0, 4096, None).map(drop));
            std::thread::sleep(Duration::from_millis(20));
            assert!(!waiting.is_finished());
            let start = Instant::now();
            drop(flight.publish().unwrap());
            assert!(start.elapsed() < Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(20));
            assert!(!waiting.is_finished());
            pages.drain();
            assert_eq!(waiting.join().unwrap(), Ok(()));
        });
        // With no drain an admission is refused after one period and the deadline.
        fill(&pages, 9);
        let start = Instant::now();
        assert_eq!(pages.admit(11, 0, 4096, None).err(), Some(Errno::EIO));
        assert!(start.elapsed() >= PAGE_SWEEP + SWEEP_DEADLINE);
    }

    /// No fill is admitted until the sweeper runs.
    #[test]
    fn fills_wait_for_the_sweeper() {
        let pages = Pages::default();
        let kernel = Fake::default();
        let start = Instant::now();
        assert_eq!(pages.admit(7, 0, 4096, None).err(), Some(Errno::EIO));
        assert!(start.elapsed() >= PAGE_SWEEP + SWEEP_DEADLINE);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| pages.admit(9, 0, 4096, None).map(drop));
            std::thread::sleep(Duration::from_millis(20));
            assert!(!waiting.is_finished());
            let sweeper = scope.spawn(|| pages.run(&kernel));
            assert_eq!(waiting.join().unwrap(), Ok(()));
            pages.stop();
            sweeper.join().unwrap().unwrap();
        });
    }

    #[test]
    fn extents_stay_apart_and_refilled_extents_are_skipped() {
        let pages = Pages::default();
        pages.arm();
        let kernel = Fake::default();
        for start in [0, 8192] {
            drop(pages.admit(7, start, start + 4096, None).unwrap().publish());
        }
        let refill = pages.admit(7, 8192, 12288, None).unwrap();
        assert_eq!(pages.sweep(&kernel).unwrap(), 1);
        // Neither the cold page between them nor the page being refilled.
        assert_eq!(*kernel.log.lock().unwrap(), [(7, Some((0, 4096)))]);
        drop(refill.publish().unwrap());
        kernel.log.lock().unwrap().clear();
        assert_eq!(pages.sweep(&kernel).unwrap(), 1);
        assert_eq!(*kernel.log.lock().unwrap(), [(7, Some((8192, 12288)))]);
        let mut extents = Vec::new();
        for at in 0..=EXTENTS as u64 {
            add_extent(&mut extents, (at * 8192, at * 8192 + 4096));
        }
        assert_eq!(extents, [(0, EXTENTS as u64 * 8192 + 4096)]);
        assert_eq!(
            subtract(vec![(0, 100)], &[(10, 20), (90, 200)]),
            [(0, 10), (20, 90)]
        );
    }

    #[test]
    fn failed_invalidation_is_retried_whole_without_closing() {
        let pages = Pages::default();
        let kernel = Fake {
            fail: Some(9),
            ..Fake::default()
        };
        std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| pages.run(&kernel));
            fill(&pages, 7);
            fill(&pages, 9);
            while !pages.idle() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!pages.closed());
            pages.stop();
            sweeper.join().unwrap().unwrap();
        });
        let log = kernel.log.lock().unwrap().clone();
        assert!(log.contains(&(9, None)), "{log:?}");
        assert!(!kernel.aborted());
    }

    #[test]
    fn sweeper_drains_within_a_period_and_closes_on_stop() {
        let pages = Pages::default();
        let kernel = Fake::default();
        std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| pages.run(&kernel));
            // Idle without records.
            std::thread::sleep(Duration::from_millis(30));
            assert!(kernel.take(false).is_empty());
            let recorded = Instant::now();
            fill(&pages, 7);
            while kernel.log.lock().unwrap().is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let swept = recorded.elapsed();
            assert!(swept >= PAGE_SWEEP, "{swept:?}");
            assert!(swept < PAGE_SWEEP + SWEEP_DEADLINE, "{swept:?}");
            assert_eq!(kernel.take(false), [7]);
            fill(&pages, 9);
            pages.stop();
            sweeper.join().unwrap().unwrap();
        });
        // Stopping refused later fills and invalidated the recorded inode whole.
        assert_eq!(pages.admit(7, 0, 4096, None).err(), Some(Errno::EIO));
        assert_eq!(kernel.take(true), [9]);
        assert!(!kernel.aborted());
    }

    /// Eviction latency under load: 4000 inodes, eight concurrent fillers and
    /// 20 µs of kernel work per invalidation.
    #[test]
    fn eviction_latency_under_load_stays_within_the_bound() {
        struct Clocked {
            first: Mutex<HashMap<Inode, Instant>>,
            latencies: Mutex<Vec<Duration>>,
        }
        impl Kernel for Clocked {
            fn invalidate(&self, ino: Inode, _: Range) -> io::Result<()> {
                // Kernel work, spun rather than slept to avoid timer granularity.
                let work = Instant::now();
                while work.elapsed() < Duration::from_micros(20) {
                    std::hint::spin_loop();
                }
                if let Some(at) = self.first.lock().unwrap().remove(&ino) {
                    self.latencies.lock().unwrap().push(at.elapsed());
                }
                Ok(())
            }
            fn abort(&self) -> io::Result<()> {
                panic!("the sweep aborted")
            }
        }
        let pages = Pages::default();
        let kernel = Clocked {
            first: Mutex::default(),
            latencies: Mutex::default(),
        };
        std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| pages.run(&kernel));
            let fillers: Vec<_> = (0..8u64)
                .map(|seed| {
                    let (pages, kernel) = (&pages, &kernel);
                    scope.spawn(move || {
                        let mut x = seed * 2_654_435_761 + 1;
                        for _ in 0..1500 {
                            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                            let ino = 2 + (x >> 33) % 4000;
                            let flight = pages.admit(ino, 0, 4096, None).unwrap();
                            let at = Instant::now();
                            // Timed under the publication gate, so no drain falls in between.
                            let published = flight.publish().unwrap();
                            kernel.first.lock().unwrap().entry(ino).or_insert(at);
                            drop(published);
                            std::thread::sleep(Duration::from_micros(200));
                        }
                    })
                })
                .collect();
            for filler in fillers {
                filler.join().unwrap();
            }
            pages.stop();
            sweeper.join().unwrap().unwrap();
        });
        let mut latencies = std::mem::take(&mut *kernel.latencies.lock().unwrap());
        latencies.sort_unstable();
        let at = |q: usize| latencies[(latencies.len() - 1) * q / 100];
        eprintln!(
            "page eviction latency: n={} p50={:?} p99={:?} p100={:?}",
            latencies.len(),
            at(50),
            at(99),
            at(100)
        );
        assert!(latencies.len() > 1000);
        let slack = Duration::from_millis(50);
        assert!(
            at(100) <= PAGE_SWEEP + SWEEP_DEADLINE + slack,
            "{:?}",
            at(100)
        );
    }

    /// One-page files with the folio lock and residency of the Linux page
    /// cache: an invalidation waits for the lock a fill in flight holds.
    struct Folios {
        files: Mutex<Vec<(bool, Option<Instant>)>>,
        unlocked: Condvar,
        aborts: AtomicUsize,
        evictions: Mutex<Vec<Duration>>,
    }

    impl Kernel for Folios {
        fn invalidate(&self, ino: Inode, _: Range) -> io::Result<()> {
            let mut files = self.files.lock().unwrap();
            while files[ino as usize].0 && self.aborts.load(Ordering::Acquire) == 0 {
                files = self.unlocked.wait(files).unwrap();
            }
            if let Some(at) = files[ino as usize].1.take() {
                self.evictions.lock().unwrap().push(at.elapsed());
            }
            Ok(())
        }

        fn abort(&self) -> io::Result<()> {
            self.aborts.fetch_add(1, Ordering::AcqRel);
            self.unlocked.notify_all();
            Ok(())
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // splitmix64
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    #[derive(Default)]
    struct Trials {
        trials: usize,
        aborting: usize,
        refused: usize,
        late_trials: usize,
        failed_stops: usize,
        evictions: Vec<Duration>,
    }

    /// A real-time eviction simulation against [`Pages`]: one serial
    /// reader touches uniformly random one-page files with 20 ms mean
    /// exponential think time. A touch maps the file anew with probability
    /// `remap` %, which drops its cached page; a cached page costs no I/O. A
    /// miss holds the folio lock for 5 ms, or for 50–500 ms with probability
    /// `remote` %. No grant changes.
    fn trial(files: u64, remap: u64, remote: u64, length: Duration, seed: u64) -> Trials {
        let pages = Pages::default();
        let folios = Folios {
            files: Mutex::new(vec![(false, None); files as usize]),
            unlocked: Condvar::new(),
            aborts: AtomicUsize::new(0),
            evictions: Mutex::default(),
        };
        let mut rng = Rng(seed);
        let (refused, stopped) = std::thread::scope(|scope| {
            let sweeper = scope.spawn(|| pages.run(&folios));
            let mut refused = 0;
            let end = Instant::now() + length;
            while Instant::now() < end {
                std::thread::sleep(Duration::from_secs_f64(-0.020 * (1.0 - rng.unit()).ln()));
                let ino = rng.below(files);
                let new_mapping = rng.below(100) < remap;
                {
                    let mut cache = folios.files.lock().unwrap();
                    let page = &mut cache[ino as usize];
                    if new_mapping {
                        // A new private mapping of a direct-I/O file drops its cached pages.
                        page.1 = None;
                    }
                    if page.1.is_some() {
                        continue;
                    }
                    // A miss: Linux locks a new folio and sends the READ.
                    page.0 = true;
                }
                let latency = if rng.below(100) < remote {
                    Duration::from_millis(50 + rng.below(451))
                } else {
                    Duration::from_millis(5)
                };
                let filled = pages.admit(ino, 0, 4096, None).and_then(|flight| {
                    std::thread::sleep(latency);
                    flight.publish()
                });
                let mut cache = folios.files.lock().unwrap();
                match filled {
                    // The reply is sent under the gate.
                    Ok(_) => cache[ino as usize].1 = Some(Instant::now()),
                    Err(_) => refused += 1,
                }
                cache[ino as usize].0 = false;
                folios.unlocked.notify_all();
            }
            pages.stop();
            (refused, sweeper.join().unwrap())
        });
        Trials {
            trials: 1,
            aborting: usize::from(folios.aborts.load(Ordering::Acquire) > 0),
            refused,
            late_trials: usize::from(pages.lates() > 0),
            failed_stops: usize::from(stopped.is_err()),
            evictions: std::mem::take(&mut *folios.evictions.lock().unwrap()),
        }
    }

    fn trials(
        files: u64,
        remap: u64,
        remote: u64,
        count: usize,
        length: Duration,
        parallel: usize,
    ) -> Trials {
        let next = AtomicUsize::new(0);
        let total = Mutex::new(Trials::default());
        std::thread::scope(|scope| {
            for _ in 0..parallel.min(count) {
                scope.spawn(|| {
                    loop {
                        let seed = next.fetch_add(1, Ordering::Relaxed);
                        if seed >= count {
                            break;
                        }
                        let one = trial(files, remap, remote, length, seed as u64 + 1);
                        let mut total = total.lock().unwrap();
                        total.trials += one.trials;
                        total.aborting += one.aborting;
                        total.refused += one.refused;
                        total.late_trials += one.late_trials;
                        total.failed_stops += one.failed_stops;
                        total.evictions.extend(one.evictions);
                    }
                });
            }
        });
        let mut total = total.into_inner().unwrap();
        total.evictions.sort_unstable();
        let at = |q: usize| {
            let list = &total.evictions;
            list.get(list.len().saturating_sub(1) * q / 100)
                .copied()
                .unwrap_or_default()
        };
        let over = total
            .evictions
            .iter()
            .filter(|&&d| d > PAGE_SWEEP + SWEEP_DEADLINE + Duration::from_millis(50))
            .count();
        eprintln!(
            "| {files} | {remap}% | {remote}% | {} × {:?} | {} | {} | {} | {} | {} | {:.1} / {:.1} / {:.1} ms | {over} |",
            total.trials,
            length,
            total.aborting,
            total.late_trials,
            total.refused,
            total.failed_stops,
            total.evictions.len(),
            at(50).as_secs_f64() * 1e3,
            at(99).as_secs_f64() * 1e3,
            at(100).as_secs_f64() * 1e3,
        );
        total
    }

    /// Exercise a mix of local and remote misses with occasional remapping.
    #[test]
    fn remote_latency_never_aborts_without_a_grant_change() {
        let total = trials(64, 10, 10, 8, Duration::from_secs(3), 8);
        assert_eq!(
            (total.aborting, total.refused, total.failed_stops),
            (0, 0, 0)
        );
        assert!(!total.evictions.is_empty());
    }

    /// Measure availability across file counts, remapping rates and remote miss rates. Run with
    /// `cargo test -p covalence-cas-mount --lib availability_table -- --ignored --nocapture`;
    /// `PAGE_SIM_TRIALS`, `PAGE_SIM_SECONDS`, `PAGE_SIM_PARALLEL` and `PAGE_SIM_ROWS` scale it.
    #[test]
    #[ignore = "minutes of wall time"]
    fn availability_table() {
        let env = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let count = env("PAGE_SIM_TRIALS", 1000);
        let length = Duration::from_secs(env("PAGE_SIM_SECONDS", 60) as u64);
        let parallel = env("PAGE_SIM_PARALLEL", 250);
        eprintln!(
            "| files | new mapping | remote misses | trials | aborting | with a late sweep | refused | stop errors | evictions | p50 / p99 / p100 | > P + D + 50 ms |"
        );
        eprintln!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
        // `files:new-mapping-%:remote-%` rows; defaults cover six combinations.
        let rows = std::env::var("PAGE_SIM_ROWS").unwrap_or_else(|_| {
            "16:0:100,16:100:100,64:100:100,16:10:10,64:10:10,256:10:10".into()
        });
        let mut aborting = 0;
        for row in rows.split(',') {
            let row: Vec<u64> = row.split(':').map(|n| n.parse().unwrap()).collect();
            aborting += trials(row[0], row[1], row[2], count, length, parallel).aborting;
        }
        assert_eq!(aborting, 0);
    }
}
