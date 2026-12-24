#![forbid(unsafe_code)]

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard, PoisonError, mpsc},
};

/// The most changes in a group.
const CHANGES: usize = 64;
/// The most weight in a group with more than one change.
const WEIGHT: usize = 4 << 20;

/// Commits the changes of many threads together.
///
/// A commit that waits for the disk takes milliseconds, however little it
/// writes. Without this, every thread waits for its own commit and for those
/// of all threads before it. Here the changes that arrive during one commit
/// share the next one, in the order in which they came.
///
/// ```
/// use covalence_lib_sqlite::GroupCommit;
///
/// let group = GroupCommit::new(|_: &u32| 1);
/// // `commit` gets a group of changes and returns a result for each.
/// let double = group.run(4, |changes| changes.iter().map(|n| n * 2).collect());
/// assert_eq!(double, 8);
/// ```
pub struct GroupCommit<T, R> {
    // None while idle. Otherwise exactly one caller has the turn to commit.
    waiting: Mutex<Option<Queue<T, R>>>,
    weight: fn(&T) -> usize,
}

type Queue<T, R> = VecDeque<(T, mpsc::Sender<Turn<T, R>>)>;

enum Turn<T, R> {
    Commit(T),
    Done(R),
}

impl<T, R> GroupCommit<T, R> {
    /// An idle queue. A group has at most 64 changes and, unless it has only
    /// one, 4 Mi of `weight`, such as the bytes that a change writes.
    pub fn new(weight: fn(&T) -> usize) -> Self {
        Self {
            waiting: Mutex::default(),
            weight,
        }
    }

    /// Make `change` part of a commit, and return its result.
    ///
    /// `commit` runs on one of the waiting threads, for its own change and
    /// others. It returns one result for each change, in the same order.
    ///
    /// # Panics
    ///
    /// If `commit` panics, all callers in the group panic. Later changes are
    /// not affected.
    pub fn run(&self, change: T, commit: impl FnOnce(&[T]) -> Vec<R>) -> R {
        let mut waiting = self.waiting();
        let first = if let Some(queue) = waiting.as_mut() {
            let (sender, turn) = mpsc::channel();
            queue.push_back((change, sender));
            drop(waiting);
            match turn.recv().expect("a commit for several callers panicked") {
                Turn::Done(result) => return result,
                Turn::Commit(change) => change,
            }
        } else {
            *waiting = Some(VecDeque::new());
            drop(waiting);
            change
        };
        let turn = PassOn(self);
        let mut weight = (self.weight)(&first);
        let (mut changes, mut senders) = (vec![first], Vec::new());
        if let Some(queue) = self.waiting().as_mut() {
            while changes.len() < CHANGES
                && let Some((next, _)) = queue.front()
            {
                weight = weight.saturating_add((self.weight)(next));
                if weight > WEIGHT {
                    break;
                }
                let (next, sender) = queue.pop_front().expect("the front was there");
                changes.push(next);
                senders.push(sender);
            }
        }
        let mut results = commit(&changes).into_iter();
        // The next group can commit while this one is told its results.
        drop(turn);
        let first = results.next().expect("a result for each change");
        for (sender, result) in senders.into_iter().zip(results) {
            let _ = sender.send(Turn::Done(result));
        }
        first
    }

    fn waiting(&self) -> MutexGuard<'_, Option<Queue<T, R>>> {
        // Nothing panics while it holds the lock.
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Gives the turn to the next caller when dropped, also by a panic.
struct PassOn<'a, T, R>(&'a GroupCommit<T, R>);

impl<T, R> Drop for PassOn<'_, T, R> {
    fn drop(&mut self) {
        let mut waiting = self.0.waiting();
        match waiting.as_mut().and_then(VecDeque::pop_front) {
            Some((change, sender)) => {
                let _ = sender.send(Turn::Commit(change));
            }
            None => *waiting = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{panic, sync::mpsc::channel, thread, time::Duration};

    use super::*;

    /// Start a commit of 0 that waits, let `count` more queue up behind it,
    /// and return the groups that were committed.
    fn groups(count: usize, weight: fn(&usize) -> usize, fail: bool) -> (Vec<Vec<usize>>, usize) {
        let (group, seen) = (GroupCommit::new(weight), Mutex::new(Vec::new()));
        let (started, wait) = channel();
        let (go, gate) = channel::<()>();
        let commit = |changes: &[usize]| {
            seen.lock().unwrap().push(changes.to_vec());
            assert!(!(fail && changes[0] == 1), "synthetic failure");
            changes.iter().map(|n| n * 10).collect()
        };
        let done = thread::scope(|scope| {
            let (group, commit) = (&group, &commit);
            scope.spawn(move || {
                group.run(0, |changes| {
                    started.send(()).unwrap();
                    gate.recv().unwrap();
                    commit(changes)
                })
            });
            wait.recv().unwrap();
            let callers: Vec<_> = (1..=count)
                .map(|n| {
                    let caller = scope.spawn(move || {
                        let run = || assert_eq!(group.run(n, commit), n * 10);
                        panic::catch_unwind(panic::AssertUnwindSafe(run)).is_ok()
                    });
                    while group.waiting().as_ref().unwrap().len() < n {
                        thread::sleep(Duration::from_millis(1));
                    }
                    caller
                })
                .collect();
            go.send(()).unwrap();
            let done = callers.into_iter().map(|caller| caller.join().unwrap());
            done.filter(|done| *done).count()
        });
        assert!(group.waiting().is_none(), "the queue is idle again");
        (seen.into_inner().unwrap(), done)
    }

    #[test]
    fn waiting_changes_share_commits_in_order_within_the_limits() {
        let (seen, done) = groups(100, |_| 0, false);
        assert_eq!(seen, [vec![0], (1..=64).collect(), (65..=100).collect()]);
        assert_eq!(done, 100);
        // A change over the limit still commits, alone.
        let (seen, _) = groups(3, |n| if *n == 2 { WEIGHT + 1 } else { 1 }, false);
        assert_eq!(seen, [[0], [1], [2], [3]]);
    }

    #[test]
    fn a_panic_fails_its_group_and_passes_the_turn_on() {
        let (seen, done) = groups(66, |_| 0, true);
        assert_eq!(seen.last().unwrap(), &[65, 66]);
        assert_eq!(done, 2);
    }
}
