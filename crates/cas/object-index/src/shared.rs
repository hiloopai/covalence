//! A shared head that numbers attachments in arrival order and group-commits them.

use std::{
    collections::{BTreeMap, VecDeque},
    num::NonZeroU64,
    ops::{Deref, DerefMut},
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Blake3, Cid};
use covalence_lib_data::Bytes;

use crate::{DomainId, Error, ObjectId, ObjectIndex};

/// The most reservations one group commit carries.
const MAX_GROUP: usize = 1024;

/// Makes one group commit durable before its numbers are acknowledged.
///
/// Closures with the same signature implement this trait.
pub trait GroupStore: Send + Sync {
    /// Store `blocks` durably, then record `root` as head `generation`.
    ///
    /// - Return only once every block is durable. Blocks are content
    ///   addressed, so storing one twice or across transactions is safe.
    /// - Recording the head is up to the store. A head kept only in memory is
    ///   lost on restart; a durable record lets a new process continue.
    /// - An error publishes nothing, and the group's attachments fail.
    fn commit(&self, blocks: &[Bytes], generation: u64, root: Cid<Bdasl>) -> Result<(), Error>;
}

impl<F> GroupStore for F
where
    F: Fn(&[Bytes], u64, Cid<Bdasl>) -> Result<(), Error> + Send + Sync,
{
    fn commit(&self, blocks: &[Bytes], generation: u64, root: Cid<Bdasl>) -> Result<(), Error> {
        self(blocks, generation, root)
    }
}

/// A number that [`SharedHead::attach`] has made durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attached {
    /// The object's number in the domain.
    pub number: NonZeroU64,
    /// A published generation whose head binds the number.
    pub generation: u64,
    /// Time spent waiting for the reservation lock, zero for an existing number.
    pub lock_wait: Duration,
    /// Time spent holding the reservation lock, zero for an existing number.
    pub lock_hold: Duration,
}

/// A head shared by concurrent writers that number objects in its domains.
///
/// [`SharedHead::attach`] gives the same results as attaching each object to
/// the head in turn and publishing every successor, in the order the writers
/// took the reservation lock. The lock is first-come, first-served, and
/// writers hold it only to reserve a number in memory. One writer then
/// stores the waiting reservations as a single successor:
///
/// - Numbers in each domain stay dense: a group extends the counter by its
///   own numbers, and groups publish in reservation order.
/// - An object already bound, or already reserved, keeps its first number.
/// - A bound number is never assigned again. As with [`ObjectIndex::attach`],
///   a domain whose stored counter is below one of its bound numbers is
///   refused with [`Error::InconsistentCounter`]. A group also checks all of
///   its numbers against the published head before storing anything.
/// - `attach` returns only after [`GroupStore::commit`] has stored the group
///   and its head is published. Until then no head binds the number.
/// - If a group fails, it and every later reservation fail with nothing
///   published. Retrying renumbers from the published head, so no gap opens.
///
/// A writer that built a successor on its own uses [`SharedHead::publish`],
/// which applies only if the head is unchanged and no group is pending.
/// After a conflict, attach the object again to get its committed number.
///
/// The head keeps each reservation in memory until it is idle. To recover
/// after a crash, open a new head from the last head the store recorded.
pub struct SharedHead {
    store: Box<dyn GroupStore>,
    head: RwLock<Head>,
    queue: Fifo<Queue>,
    // Callers between reading a head and reserving; see `Queue::reserved`.
    reading: AtomicUsize,
    // Refuse domains whose counter is below a bound number. Tests turn this
    // off to exercise the group's own destination check.
    check_counters: bool,
}

#[derive(Clone)]
struct Head {
    index: ObjectIndex,
    generation: u64,
    // Changes when `publish` replaces the head with an outside successor.
    epoch: u64,
}

#[derive(Default)]
struct Queue {
    generation: u64,
    epoch: u64,
    // One caller at a time stores groups or publishes.
    leader: bool,
    // Reservations no group has taken yet, in reservation order.
    open: VecDeque<Arc<Ticket>>,
    // Every reservation since the head was last idle: callers may have read
    // a head that predates some of them. Cleared only with no pending
    // reservation and no caller between reading a head and reserving.
    reserved: BTreeMap<(DomainId, ObjectId), Arc<Ticket>>,
    // Highest reserved and highest published number per domain, for the
    // same period. Other domains take their counter from the caller's head.
    next: BTreeMap<DomainId, u64>,
    durable: BTreeMap<DomainId, u64>,
}

impl SharedHead {
    /// Share `head`, published as `generation`, storing groups through `store`.
    ///
    /// ```
    /// use covalence_cas_memory::MemoryCas;
    /// use covalence_cas_object_index::{DomainId, Error, ObjectId, ObjectIndex, SharedHead};
    /// use covalence_cas_trait::Cas;
    /// use covalence_lib_cid::{Bdasl, Cid, O256};
    /// use covalence_lib_dasl::Value;
    /// use covalence_lib_data::Bytes;
    ///
    /// let cas = MemoryCas::default().into_dyn();
    /// let (a, b) = (ObjectId(O256::from_array([1; 32])), ObjectId(O256::from_array([2; 32])));
    /// let repo = DomainId(O256::from_array([9; 32]));
    /// let index = ObjectIndex::empty(cas.clone())?.put(a, &Value::Null)?.put(b, &Value::Null)?;
    /// let store = move |blocks: &[Bytes], _: u64, _: Cid<Bdasl>| -> Result<(), Error> {
    ///     for block in blocks {
    ///         cas.put(block.clone())?;
    ///     }
    ///     Ok(())
    /// };
    /// let shared = SharedHead::new(index, 0, store);
    /// let (first, second) = std::thread::scope(|s| {
    ///     let first = s.spawn(|| shared.attach(repo, a));
    ///     let second = shared.attach(repo, b);
    ///     (first.join().unwrap(), second)
    /// });
    /// let (first, second) = (first?, second?);
    /// let mut numbers = [first.number.get(), second.number.get()];
    /// numbers.sort();
    /// assert_eq!(numbers, [1, 2]);
    /// let (head, generation) = shared.head();
    /// assert!((1..=2).contains(&generation));
    /// assert_eq!(head.slot_for(repo, a)?, Some(first.number));
    /// assert_eq!(shared.attach(repo, a)?.number, first.number);
    /// # Ok::<(), Error>(())
    /// ```
    pub fn new(head: ObjectIndex, generation: u64, store: impl GroupStore + 'static) -> Self {
        Self {
            store: Box::new(store),
            head: RwLock::new(Head {
                index: head,
                generation,
                epoch: 0,
            }),
            queue: Fifo::new(Queue {
                generation,
                ..Queue::default()
            }),
            reading: AtomicUsize::new(0),
            check_counters: true,
        }
    }

    /// The current published head and its generation.
    pub fn head(&self) -> (ObjectIndex, u64) {
        let head = self.read();
        (head.index, head.generation)
    }

    fn read(&self) -> Head {
        self.head
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Return an object's number in a domain, assigning the next one if needed.
    ///
    /// Blocks until a published head binds the number. Errors:
    ///
    /// - [`Error::UnknownObject`] if the head does not bind the object.
    /// - [`Error::InconsistentCounter`] if the domain binds a number above its
    ///   stored counter. Nothing is reserved in such a domain.
    /// - [`Error::Exhausted`] if the domain has no numbers left.
    /// - The store's or the index's error for a failed group, to the caller
    ///   that stored it; [`Error::Aborted`] to every other caller in it. A
    ///   group fails, and publishes nothing, if any of its numbers is bound.
    pub fn attach(&self, domain: DomainId, id: ObjectId) -> Result<Attached, Error> {
        loop {
            let reading = Reading::enter(&self.reading);
            let head = self.read();
            head.index
                .content_cid(id)?
                .ok_or(Error::UnknownObject { id })?;
            if let Some(number) = head.index.slot_for(domain, id)? {
                return Ok(Attached {
                    number,
                    generation: head.generation,
                    lock_wait: Duration::ZERO,
                    lock_hold: Duration::ZERO,
                });
            }
            let cursor = if self.check_counters {
                head.index.counter(domain)?
            } else {
                head.index.cursor(domain)?
            };

            let asked = Instant::now();
            let mut queue = self.queue.lock();
            let held = Instant::now();
            if queue.epoch != head.epoch {
                continue;
            }
            let (ticket, owner) = match queue.reserved.get(&(domain, id)) {
                Some(ticket) => (ticket.clone(), false),
                None => {
                    let last = queue.next.entry(domain).or_insert(cursor);
                    let number = last
                        .checked_add(1)
                        .and_then(NonZeroU64::new)
                        .ok_or(Error::Exhausted)?;
                    *last = number.get();
                    let ticket = Arc::new(Ticket::new(domain, id, number));
                    queue.reserved.insert((domain, id), ticket.clone());
                    queue.open.push_back(ticket.clone());
                    (ticket, true)
                }
            };
            let lead = owner && !std::mem::replace(&mut queue.leader, true);
            let lock_hold = held.elapsed();
            drop(queue);
            drop(reading);

            let mut failure = if lead { self.lead().err() } else { None };
            let turn = loop {
                match ticket.wait(owner) {
                    Turn::Lead => failure = self.lead().err().or(failure),
                    turn => break turn,
                }
            };
            match turn {
                Turn::Durable(generation) => {
                    return Ok(Attached {
                        number: ticket.number,
                        generation,
                        lock_wait: held - asked,
                        lock_hold,
                    });
                }
                Turn::Retry => {}
                _ => return Err(failure.unwrap_or(Error::Aborted)),
            }
        }
    }

    /// Store and publish the oldest waiting reservations as one group.
    fn lead(&self) -> Result<(), Error> {
        let (group, generation) = {
            let mut queue = self.queue.lock();
            let take = queue.open.len().min(MAX_GROUP);
            let group: Vec<_> = queue.open.drain(..take).collect();
            (group, queue.generation)
        };
        // Only the leader publishes, so the head is at `generation`.
        let base = self.read().index;
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            let generation = generation.checked_add(1).ok_or(Error::Exhausted)?;
            // The CAS trait uses Arc on all targets and permits local stores on WASM.
            #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
            let staging = Arc::new(Staging::new(base.cas.clone()));
            let rows: Vec<_> = group.iter().map(|t| (t.domain, t.id, t.number)).collect();
            let next = base.bind_all(staging.clone(), &rows)?;
            self.store
                .commit(&staging.take(), generation, next.root())?;
            Ok((next.rebase(base.cas.clone()), generation))
        }));

        let mut queue = self.queue.lock();
        let result = match outcome {
            Ok(Ok((index, generation))) => {
                let epoch = queue.epoch;
                *self.head.write().unwrap_or_else(PoisonError::into_inner) = Head {
                    index,
                    generation,
                    epoch,
                };
                queue.generation = generation;
                for ticket in &group {
                    let durable = queue.durable.entry(ticket.domain).or_default();
                    *durable = (*durable).max(ticket.number.get());
                    ticket.set(Turn::Durable(generation));
                }
                Ok(Ok(()))
            }
            failed => {
                // Later reservations were numbered after this group.
                let later: Vec<_> = queue.open.drain(..).collect();
                for ticket in group.iter().chain(&later) {
                    queue.reserved.remove(&(ticket.domain, ticket.id));
                    ticket.set(Turn::Failed);
                }
                queue.next = queue.durable.clone();
                failed.map(|result| result.map(drop))
            }
        };
        self.pass_lead(&mut queue);
        drop(queue);
        result.unwrap_or_else(|panic| panic::resume_unwind(panic))
    }

    fn pass_lead(&self, queue: &mut Queue) {
        if let Some(next) = queue.open.front() {
            next.set(Turn::Lead);
            return;
        }
        queue.leader = false;
        if self.reading.load(Ordering::SeqCst) == 0 {
            queue.reserved.clear();
            queue.next.clear();
            queue.durable.clear();
        }
    }

    /// Publish a successor built elsewhere if the head is still `expected`.
    ///
    /// The store must already hold the successor's blocks; its head is
    /// recorded through [`GroupStore::commit`] with no blocks. Returns the new
    /// generation, or `None` without change if the generation moved or a
    /// group is pending: the earlier writer wins. Attach a losing writer's
    /// objects again to obtain their committed numbers.
    pub fn publish(&self, expected: u64, root: Cid<Bdasl>) -> Result<Option<u64>, Error> {
        let index = ObjectIndex::open(self.read().index.cas, root)?;
        let generation = expected.checked_add(1).ok_or(Error::Exhausted)?;
        {
            let mut queue = self.queue.lock();
            if queue.generation != expected || queue.leader || !queue.open.is_empty() {
                return Ok(None);
            }
            queue.leader = true;
        }
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            self.store.commit(&[], generation, root)
        }));

        let mut queue = self.queue.lock();
        if let Ok(Ok(())) = outcome {
            let epoch = queue.epoch + 1;
            *self.head.write().unwrap_or_else(PoisonError::into_inner) = Head {
                index,
                generation,
                epoch,
            };
            queue.generation = generation;
            queue.epoch = epoch;
            queue.reserved.clear();
            queue.next.clear();
            queue.durable.clear();
            // Numbered against the replaced head: start again.
            for ticket in queue.open.drain(..) {
                ticket.set(Turn::Retry);
            }
        }
        self.pass_lead(&mut queue);
        drop(queue);
        match outcome {
            Ok(result) => result.map(|()| Some(generation)),
            Err(panic) => panic::resume_unwind(panic),
        }
    }
}

struct Reading<'a>(&'a AtomicUsize);

impl<'a> Reading<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Waiting,
    Lead,
    Retry,
    Durable(u64),
    Failed,
}

struct Ticket {
    domain: DomainId,
    id: ObjectId,
    number: NonZeroU64,
    turn: Mutex<Turn>,
    changed: Condvar,
}

impl Ticket {
    fn new(domain: DomainId, id: ObjectId, number: NonZeroU64) -> Self {
        Self {
            domain,
            id,
            number,
            turn: Mutex::new(Turn::Waiting),
            changed: Condvar::new(),
        }
    }

    fn set(&self, turn: Turn) {
        *self.turn.lock().unwrap_or_else(PoisonError::into_inner) = turn;
        self.changed.notify_all();
    }

    /// Wait for an outcome. Only the caller that reserved the ticket leads.
    fn wait(&self, owner: bool) -> Turn {
        let mut turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match *turn {
                Turn::Waiting => {}
                Turn::Lead if !owner => {}
                Turn::Lead => {
                    *turn = Turn::Waiting;
                    return Turn::Lead;
                }
                done => return done,
            }
            turn = self
                .changed
                .wait(turn)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A mutex that admits callers in the order they asked.
struct Fifo<T> {
    tickets: Mutex<(u64, u64)>,
    turn: Condvar,
    value: Mutex<T>,
}

struct FifoGuard<'a, T> {
    fifo: &'a Fifo<T>,
    value: Option<MutexGuard<'a, T>>,
}

impl<T> Fifo<T> {
    fn new(value: T) -> Self {
        Self {
            tickets: Mutex::new((0, 0)),
            turn: Condvar::new(),
            value: Mutex::new(value),
        }
    }

    fn lock(&self) -> FifoGuard<'_, T> {
        let mut tickets = self.tickets.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = tickets.0;
        tickets.0 += 1;
        while tickets.1 != mine {
            tickets = self
                .turn
                .wait(tickets)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(tickets);
        // Admit the next caller even if this one panics while locking.
        let mut guard = FifoGuard {
            fifo: self,
            value: None,
        };
        guard.value = Some(self.value.lock().expect("shared head state"));
        guard
    }
}

impl<T> Deref for FifoGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_ref().expect("locked")
    }
}

impl<T> DerefMut for FifoGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("locked")
    }
}

impl<T> Drop for FifoGuard<'_, T> {
    fn drop(&mut self) {
        self.value.take();
        self.fifo
            .tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .1 += 1;
        self.fifo.turn.notify_all();
    }
}

/// Buffers one group's new blocks in memory over the backing store.
struct Staging {
    backing: Arc<dyn Cas>,
    blocks: Mutex<(Vec<Bytes>, BTreeMap<Blake3, Bytes>)>,
}

impl Staging {
    fn new(backing: Arc<dyn Cas>) -> Self {
        Self {
            backing,
            blocks: Mutex::default(),
        }
    }

    fn take(&self) -> Vec<Bytes> {
        std::mem::take(&mut self.blocks.lock().unwrap_or_else(PoisonError::into_inner).0)
    }
}

impl Get for Staging {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        let staged = key.raw_blake3().and_then(|raw| {
            let blocks = self.blocks.lock().unwrap_or_else(PoisonError::into_inner);
            blocks.1.get(&raw).cloned()
        });
        match staged {
            Some(bytes) => Ok(Some(bytes)),
            None => self.backing.get_unchecked(key),
        }
    }
}

impl AsyncGet for Staging {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Staging {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        let raw = Blake3::of(&bytes);
        let mut blocks = self.blocks.lock().unwrap_or_else(PoisonError::into_inner);
        let (order, index) = &mut *blocks;
        if let std::collections::btree_map::Entry::Vacant(entry) = index.entry(raw) {
            entry.insert(bytes.clone());
            order.push(bytes);
        }
        Ok(raw.into())
    }
}

impl AsyncPut for Staging {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Staging {}

#[cfg(test)]
mod tests;
