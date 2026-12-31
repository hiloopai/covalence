//! Thread-safe caches with a shared weight budget and optional expiration.
//!
//! [`MemoryLruCache`] evicts the least recently used entries first. Costs
//! are caller-supplied units, for example the number of bytes in each value.
//!
//! ```
//! use covalence_lib_cache::{Cache, MemoryLruCache};
//! use std::time::Duration;
//!
//! let cache = MemoryLruCache::new(5, Some(Duration::from_secs(60)));
//! cache.set(1, "bird", 4, None);
//! assert_eq!(cache.get(&1), Some("bird"));
//! cache.set(2, "ox", 2, None);
//! assert_eq!(cache.get(&1), None);
//! assert_eq!(cache.stats().evictions, 1);
//! ```

#![deny(missing_docs)]

use std::{
    collections::BTreeMap,
    hash::Hash,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use hashlink::LinkedHashMap;
use web_time::Instant;

/// A key-value cache that may discard entries at any time.
pub trait Cache<K, V> {
    /// Return a cached value, or `None` on a miss.
    fn get(&self, key: &K) -> Option<V>;

    /// Replace an entry, using the default lifetime when `ttl` is `None`.
    fn set(&self, key: K, value: V, cost: usize, ttl: Option<Duration>);
}

/// A cache that discards all writes and always misses.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopCache;

impl<K, V> Cache<K, V> for NoopCache {
    fn get(&self, _: &K) -> Option<V> {
        None
    }

    fn set(&self, _: K, _: V, _: usize, _: Option<Duration>) {}
}

/// Live usage and cumulative counters at one point in time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Successful reads.
    pub hits: u64,
    /// Unsuccessful reads.
    pub misses: u64,
    /// Entries discarded to make room for a write.
    pub evictions: u64,
    /// Number of live entries.
    pub entries: usize,
    /// Total cost of live entries.
    pub weight: usize,
    /// Maximum combined entry cost.
    pub budget: usize,
}

type Deadline = (Instant, u64);

struct Entry<V> {
    value: V,
    cost: usize,
    deadline: Option<Deadline>,
}

struct State<K, V> {
    entries: LinkedHashMap<K, Entry<V>>,
    deadlines: BTreeMap<Deadline, K>,
    serial: u64,
    stats: CacheStats,
}

// Retain both index keys and the value until after releasing the lock.
// Their destructors can call back into the cache.
type Removed<K, V> = (K, Option<K>, V);

impl<K: Eq + Hash, V> State<K, V> {
    fn refund(&mut self, (key, entry): (K, Entry<V>)) -> Removed<K, V> {
        self.stats.weight -= entry.cost;
        let timed_key = entry.deadline.and_then(|d| self.deadlines.remove(&d));
        (key, timed_key, entry.value)
    }

    fn expire(&mut self, now: Instant, removed: &mut Vec<Removed<K, V>>) {
        while let Some((&(time, _), key)) = self.deadlines.first_key_value()
            && time <= now
        {
            let pair = self.entries.remove_entry(key).expect("indexed deadline");
            removed.push(self.refund(pair));
        }
    }
}

/// A weighted, least-recently-used cache shared by concurrent callers.
///
/// Each entry costs at least one unit. An oversized replacement removes
/// the previous value and leaves other live entries alone. Lifetimes start
/// on insertion. Reads refresh recency without extending the lifetime.
///
/// Index operations call `Hash`, `Eq` and `Clone` under the cache lock.
/// Those implementations must not reenter the cache.
pub struct MemoryLruCache<K, V> {
    state: Mutex<State<K, V>>,
    ttl: Option<Duration>,
}

impl<K: Eq + Hash + Clone, V: Clone> MemoryLruCache<K, V> {
    /// Set the weight budget and default lifetime.
    ///
    /// A zero budget disables storage. `None` means no default expiration.
    /// A zero lifetime expires immediately. Lifetimes past the range of the
    /// monotonic clock have no deadline.
    pub fn new(budget: usize, ttl: Option<Duration>) -> Self {
        Self {
            state: Mutex::new(State {
                entries: LinkedHashMap::new(),
                deadlines: BTreeMap::new(),
                serial: 0,
                stats: CacheStats {
                    budget,
                    ..CacheStats::default()
                },
            }),
            ttl,
        }
    }

    fn live(&self, removed: &mut Vec<Removed<K, V>>) -> MutexGuard<'_, State<K, V>> {
        let mut state = self.state.lock().expect("cache lock poisoned");
        if !state.deadlines.is_empty() {
            state.expire(Instant::now(), removed);
        }
        state
    }

    /// Read a cached value or compute its value and cost on a miss.
    ///
    /// The loader runs outside the lock. Racing misses may each load and
    /// replace the entry. An error propagates without inserting a value.
    pub fn get_or_try_set<E>(
        &self,
        key: K,
        loader: impl FnOnce() -> Result<(V, usize), E>,
        ttl: Option<Duration>,
    ) -> Result<V, E> {
        if let Some(value) = self.get(&key) {
            return Ok(value);
        }
        let (value, cost) = loader()?;
        self.set(key, value.clone(), cost, ttl);
        Ok(value)
    }

    /// Refresh recency and count a hit if present, leaving misses uncounted.
    ///
    /// Use this before a fallback that performs its own [`Cache::get`].
    pub fn probe(&self, key: &K) -> Option<V> {
        self.lookup(key, false)
    }

    fn lookup(&self, key: &K, count_miss: bool) -> Option<V> {
        let mut removed = Vec::new();
        let mut state = self.live(&mut removed);
        let result = state.entries.to_back(key).map(|entry| entry.value.clone());
        if result.is_some() {
            state.stats.hits = state.stats.hits.saturating_add(1);
        } else if count_miss {
            state.stats.misses = state.stats.misses.saturating_add(1);
        }
        result
    }

    /// Return a live entry without counting a read or refreshing recency.
    pub fn peek(&self, key: &K) -> Option<V> {
        let mut removed = Vec::new();
        let state = self.live(&mut removed);
        state.entries.get(key).map(|entry| entry.value.clone())
    }

    /// Test membership without counting a read or refreshing recency.
    pub fn contains(&self, key: &K) -> bool {
        let mut removed = Vec::new();
        self.live(&mut removed).entries.contains_key(key)
    }

    /// Remove and return a live entry without counting a read.
    pub fn pop(&self, key: &K) -> Option<V> {
        let mut removed = Vec::new();
        let mut state = self.live(&mut removed);
        let pair = state.entries.remove_entry(key)?;
        let entry = state.refund(pair);
        drop(state);
        Some(entry.2)
    }

    /// Remove an entry and report whether it was present.
    pub fn delete(&self, key: &K) -> bool {
        self.pop(key).is_some()
    }

    /// Discard all entries and retain the cumulative counters.
    pub fn clear(&self) {
        let mut state = self.state.lock().expect("cache lock poisoned");
        let entries = std::mem::take(&mut state.entries);
        let deadlines = std::mem::take(&mut state.deadlines);
        state.stats.weight = 0;
        drop(state);
        drop((entries, deadlines));
    }

    /// Return the number of live entries.
    pub fn len(&self) -> usize {
        self.stats().entries
    }

    /// Report whether there are no live entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Snapshot cumulative counters and current usage after pruning.
    pub fn stats(&self) -> CacheStats {
        let mut removed = Vec::new();
        let state = self.live(&mut removed);
        CacheStats {
            entries: state.entries.len(),
            ..state.stats
        }
    }

    /// Visit retained entries without pruning, for tracing object references.
    ///
    /// The visitor holds the lock and must not reenter the cache.
    pub fn try_for_each<E>(&self, mut visit: impl FnMut(&K, &V) -> Result<(), E>) -> Result<(), E> {
        let state = self.state.lock().expect("cache lock poisoned");
        for (key, entry) in &state.entries {
            visit(key, &entry.value)?;
        }
        Ok(())
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Cache<K, V> for MemoryLruCache<K, V> {
    fn get(&self, key: &K) -> Option<V> {
        self.lookup(key, true)
    }

    fn set(&self, key: K, value: V, cost: usize, ttl: Option<Duration>) {
        let mut removed = Vec::new();
        let mut state = self.live(&mut removed);
        if let Some(pair) = state.entries.remove_entry(&key) {
            removed.push(state.refund(pair));
        }
        let cost = cost.max(1);
        let ttl = ttl.or(self.ttl);
        if cost > state.stats.budget || ttl == Some(Duration::ZERO) {
            return;
        }
        while state.stats.weight > state.stats.budget - cost {
            let pair = state.entries.pop_front().expect("positive weight");
            removed.push(state.refund(pair));
            state.stats.evictions = state.stats.evictions.saturating_add(1);
        }
        let deadline = ttl
            .and_then(|ttl| Instant::now().checked_add(ttl))
            .map(|time| {
                state.serial = state.serial.wrapping_add(1);
                let deadline = (time, state.serial);
                state.deadlines.insert(deadline, key.clone());
                deadline
            });
        state.stats.weight += cost;
        state.entries.insert(
            key,
            Entry {
                value,
                cost,
                deadline,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_and_recency_survive_replacements() {
        let cache = MemoryLruCache::new(usize::MAX, None);
        cache.set("old", 1, 0, None);
        cache.set("keep", 2, usize::MAX - 1, None);
        cache.set("new", 3, 1, None);
        assert_eq!(cache.get(&"old"), None);
        assert_eq!(cache.get(&"keep"), Some(2));
        assert!(cache.contains(&"new"));
        assert_eq!(cache.peek(&"new"), Some(3));
        cache.set("other", 4, 1, None);
        assert!(!cache.contains(&"new"));
        cache.set("keep", 5, 2, None);
        assert_eq!(cache.pop(&"keep"), Some(5));
        assert_eq!(
            cache.stats(),
            CacheStats {
                budget: usize::MAX,
                hits: 1,
                misses: 1,
                evictions: 2,
                weight: 1,
                entries: 1,
            }
        );
    }

    #[test]
    fn fixed_deadline_and_override() {
        let ttl = Duration::from_secs(3600);
        let cache = MemoryLruCache::new(2, Some(ttl));
        cache.set(1, 'a', 1, None);
        cache.set(2, 'b', 1, None);
        cache.set(2, 'c', 1, Some(ttl * 2));
        assert_eq!(cache.get(&1), Some('a'));
        // Advance pruning to the first deadline without sleeping.
        {
            let mut retired = Vec::new();
            let mut state = cache.live(&mut retired);
            assert_eq!(state.deadlines.len(), 2);
            let deadline = state.entries[&1].deadline.unwrap().0;
            state.expire(deadline, &mut retired);
            assert_eq!(state.deadlines.len(), 1);
        }
        assert!(!cache.contains(&1));
        assert_eq!(cache.get(&2), Some('c'));
        assert_eq!(cache.stats().weight, 1);
        cache.set(2, 'd', 1, Some(Duration::ZERO));
        assert!(cache.is_empty());
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn concurrent_loaders_can_reenter() {
        let cache = MemoryLruCache::new(8, None);
        std::thread::scope(|scope| {
            for key in 0..16 {
                let shared = &cache;
                scope.spawn(move || {
                    let result = shared.get_or_try_set(
                        key,
                        || {
                            assert!(!shared.contains(&key));
                            Ok::<_, ()>((key, 2))
                        },
                        None,
                    );
                    assert_eq!(result, Ok(key));
                });
            }
        });
        assert_eq!(cache.stats().weight, 8);
        assert_eq!(cache.stats().evictions, 12);
        assert_eq!(
            cache.get_or_try_set(16, || Err("error"), None),
            Err("error")
        );
        assert!(!cache.contains(&16));
        cache.clear();
        assert_eq!(cache.stats().misses, 17);
        assert_eq!(cache.stats().weight, 0);
    }
}
