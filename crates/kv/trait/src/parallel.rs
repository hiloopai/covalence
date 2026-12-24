#[cfg(not(target_arch = "wasm32"))]
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

use covalence_lib_data::{MaybeSend, MaybeSync};

/// Run `work` on every item, on this thread and up to `threads - 1` others.
///
/// The results are in the order of the items. After an error no more items
/// start, and one error of those that occurred is returned. Use
/// [`Kv::parallelism`](crate::Kv::parallelism) for calls to a store. On
/// `wasm32` the work runs on this thread alone.
///
/// ```
/// use covalence_kv_trait::parallel;
///
/// let halve = |n: &u32| if n % 2 == 0 { Ok(n / 2) } else { Err(*n) };
/// assert_eq!(parallel(&[2, 4, 6], 8, halve), Ok(vec![1, 2, 3]));
/// assert_eq!(parallel(&[2, 3, 6], 8, halve), Err(3));
/// ```
pub fn parallel<T: MaybeSync, R: MaybeSend, E: MaybeSend>(
    items: &[T],
    threads: usize,
    work: impl Fn(&T) -> Result<R, E> + MaybeSync,
) -> Result<Vec<R>, E> {
    #[cfg(not(target_arch = "wasm32"))]
    if threads.min(items.len()) > 1 {
        return on_threads(items, threads.min(items.len()), work);
    }
    let _ = threads;
    items.iter().map(work).collect()
}

#[cfg(not(target_arch = "wasm32"))]
fn on_threads<T: Sync, R: Send, E: Send>(
    items: &[T],
    threads: usize,
    work: impl Fn(&T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let run = || {
        let mut done = Vec::new();
        while !stop.load(Ordering::Relaxed)
            && let index = next.fetch_add(1, Ordering::Relaxed)
            && let Some(item) = items.get(index)
        {
            let result = work(item);
            stop.fetch_or(result.is_err(), Ordering::Relaxed);
            done.push((index, result));
        }
        done
    };
    let mut done = thread::scope(|scope| {
        // Without more threads, the work takes longer but still gets done.
        let others: Vec<_> = (1..threads)
            .map_while(|_| thread::Builder::new().spawn_scoped(scope, run).ok())
            .collect();
        let mut done = run();
        for other in others {
            match other.join() {
                Ok(more) => done.extend(more),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        done
    });
    done.sort_unstable_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}
