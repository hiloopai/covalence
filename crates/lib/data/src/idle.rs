//! Bounded scratch shared between synchronous workers.

use std::sync::{Condvar, Mutex};

/// A bounded cache of spare values. Contention is a cache miss.
pub struct Idle<T> {
    values: Mutex<Vec<T>>,
    limit: usize,
}

impl<T> Idle<T> {
    /// Start empty and retain at most `limit` values.
    pub const fn new(limit: usize) -> Self {
        Self {
            values: Mutex::new(Vec::new()),
            limit,
        }
    }

    /// Take one spare without waiting for another worker.
    pub fn take(&self) -> Option<T> {
        self.values.try_lock().ok()?.pop()
    }

    /// Return whether the cache accepted `value` without waiting.
    pub fn offer(&self, value: T) -> bool {
        if let Ok(mut values) = self.values.try_lock()
            && values.len() < self.limit
        {
            values.push(value);
            return true;
        }
        false
    }
}

/// A counting semaphore whose permits can carry reusable scratch.
///
/// Unlike [`Idle`], this bounds active work, not just spare allocations.
pub struct Semaphore<T = ()> {
    slots: Mutex<Vec<T>>,
    ready: Condvar,
}

/// A slot returned to its semaphore on drop, including on early return.
#[must_use]
pub struct Permit<'a, T: Default = ()> {
    pool: &'a Semaphore<T>,
    /// Scratch owned exclusively by this permit. Clear it before reuse.
    pub value: T,
}

impl<T: Default> Semaphore<T> {
    /// Create `width` permits. Panics if `width` is zero.
    pub fn new(width: usize) -> Self {
        assert!(width > 0);
        Self {
            slots: Mutex::new((0..width).map(|_| T::default()).collect()),
            ready: Condvar::new(),
        }
    }

    /// Wait for an available permit. No lock is held by the caller.
    pub fn acquire(&self) -> Permit<'_, T> {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut slots = self
            .ready
            .wait_while(slots, |v| v.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        Permit {
            pool: self,
            value: slots.pop().expect("waited for a slot"),
        }
    }

    /// Take an available permit, or return `None` if all are in use.
    pub fn try_acquire(&self) -> Option<Permit<'_, T>> {
        let value = self.slots.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
        Some(Permit { pool: self, value })
    }
}

impl<T: Default> Drop for Permit<'_, T> {
    fn drop(&mut self) {
        let value = std::mem::take(&mut self.value);
        self.pool
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(value);
        self.pool.ready.notify_one();
    }
}

#[test]
fn contention_and_capacity_are_misses() {
    let spare = Idle::new(1);
    assert!(spare.offer(1));
    assert!(!spare.offer(2));
    let busy = spare.values.lock().unwrap();
    assert_eq!(spare.take(), None);
    assert!(!spare.offer(3));
    drop(busy);
    assert_eq!(spare.take(), Some(1));
    assert_eq!(spare.take(), None);
}
