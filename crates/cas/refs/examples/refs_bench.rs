//! Measure the ref stores under contention and with many names.
//!
//! ```text
//! cargo run --release -p covalence-cas-refs --all-features --example refs_bench -- sqlite
//! ```
//!
//! The first argument is `memory`, `sqlite` or `s3`. Then come `names=10000`,
//! `writers=1,8,32` and `seconds=3`, all optional. `sqlite` writes under `dir=.`.
//! `s3` lists with `parallel=16` requests at once. It uses the server that
//! `COVALENCE_TEST_S3_ENDPOINT`, `_BUCKET`, `_ACCESS_KEY` and `_SECRET_KEY`
//! name, writes under a new prefix and leaves its objects there.
//!
//! Every step checks its result, so a lost or repeated write fails the run.

use std::{
    env,
    num::NonZeroUsize,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use covalence_cas_refs::{Error, MemoryRefs, Refs, Root, s3::S3Refs, sqlite::SqliteRefs};
use covalence_kv_s3::{Credentials, S3Kv, S3Location};
use covalence_lib_cid::{Codec, HashFn};

type Open = Box<dyn Fn() -> Arc<dyn Refs + Send + Sync>>;

fn root(value: usize) -> Root {
    Root::of(Codec::Raw, HashFn::Blake3, &value.to_le_bytes())
}

/// Latencies of successful calls, and how many conflicts and errors came with
/// them.
#[derive(Default)]
struct Tally {
    taken: Vec<Duration>,
    conflicts: usize,
    errors: Vec<String>,
}

impl Tally {
    fn merge(tallies: impl IntoIterator<Item = Self>) -> Self {
        tallies.into_iter().fold(Self::default(), |mut all, tally| {
            all.taken.extend(tally.taken);
            all.conflicts += tally.conflicts;
            all.errors.extend(tally.errors);
            all
        })
    }

    fn report(mut self, step: &str, elapsed: Duration) {
        self.taken.sort();
        let at = |part: f64| {
            let index = (self.taken.len() as f64 * part) as usize;
            let taken = self
                .taken
                .get(index.min(self.taken.len().saturating_sub(1)));
            taken.map_or(f64::NAN, |taken| taken.as_secs_f64() * 1e3)
        };
        println!(
            "{step:<34} {:>9.0}/s  p50 {:>8.3} ms  p99 {:>8.3} ms  max {:>8.1} ms  conflicts {:>7}  errors {}{}",
            self.taken.len() as f64 / elapsed.as_secs_f64(),
            at(0.5),
            at(0.99),
            at(1.0),
            self.conflicts,
            self.errors.len(),
            self.errors
                .first()
                .map_or(String::new(), |error| format!("  first: {error}")),
        );
    }
}

/// Run `work` on `count` threads until `seconds` pass. Each gets its number
/// and a flag that tells it to stop.
fn race(
    count: usize,
    seconds: f64,
    work: impl Fn(usize, &AtomicBool) -> Tally + Sync,
) -> (Tally, Duration) {
    let (stop, ready) = (AtomicBool::new(false), Barrier::new(count + 1));
    thread::scope(|scope| {
        let threads: Vec<_> = (0..count)
            .map(|number| {
                let (work, stop, ready) = (&work, &stop, &ready);
                scope.spawn(move || {
                    ready.wait();
                    work(number, stop)
                })
            })
            .collect();
        ready.wait();
        let start = Instant::now();
        thread::sleep(Duration::from_secs_f64(seconds));
        stop.store(true, Ordering::Relaxed);
        let tally = Tally::merge(threads.into_iter().map(|thread| thread.join().unwrap()));
        (tally, start.elapsed())
    })
}

/// Move `name` until told to stop, reading it again after each conflict.
fn advance(refs: &dyn Refs, name: &str, stop: &AtomicBool) -> Tally {
    let mut tally = Tally::default();
    let mut value = 0;
    let mut start = Instant::now();
    let mut head = refs.get(name).unwrap().unwrap();
    while !stop.load(Ordering::Relaxed) {
        value += 1;
        match refs.compare_and_swap(name, head.version, root(value)) {
            Ok(next) => {
                head = next;
                tally.taken.push(start.elapsed());
                start = Instant::now();
            }
            Err(Error::Conflict { current }) => {
                tally.conflicts += 1;
                head = current.unwrap();
            }
            Err(error) => {
                tally.errors.push(format!("{error:?}"));
                head = refs.get(name).unwrap().unwrap();
                start = Instant::now();
            }
        }
    }
    tally
}

fn generation(refs: &dyn Refs, name: &str) -> usize {
    let version = refs.get(name).unwrap().unwrap().version.to_string();
    version.split_once('-').unwrap().1.parse().unwrap()
}

fn timed<T>(step: &str, units: usize, work: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = work();
    let taken = start.elapsed().as_secs_f64();
    println!(
        "{step:<34} {:>9.0}/s  {taken:.3} s for {units}",
        units as f64 / taken
    );
    result
}

/// Every name under `prefix`, in pages of `limit`.
fn scan(refs: &dyn Refs, prefix: &str, limit: usize) -> Vec<String> {
    let limit = NonZeroUsize::new(limit).unwrap();
    let mut names: Vec<String> = Vec::new();
    loop {
        let after = names.last().cloned().unwrap_or_default();
        let page = refs.list(prefix, &after, limit).unwrap();
        if page.is_empty() {
            return names;
        }
        names.extend(page.into_iter().map(|(name, _)| name));
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let option = |name: &str, default: &str| {
        let found = args
            .iter()
            .find_map(|arg| arg.strip_prefix(name)?.strip_prefix('='));
        found.unwrap_or(default).to_owned()
    };
    let names: usize = option("names", "10000").parse().unwrap();
    let seconds: f64 = option("seconds", "3").parse().unwrap();
    let writers = option("writers", "1,8,32");
    let writers: Vec<usize> = writers.split(',').map(|n| n.parse().unwrap()).collect();
    let dir = tempfile::tempdir_in(option("dir", ".")).unwrap();
    let kind = args.first().map_or("memory", String::as_str);
    let open: Open = match kind {
        "memory" => {
            let refs = Arc::new(MemoryRefs::default());
            Box::new(move || refs.clone())
        }
        "sqlite" => {
            let path = dir.path().join("refs.db");
            Box::new(move || Arc::new(SqliteRefs::open(&path).unwrap()))
        }
        "s3" => {
            let var = |name| env::var(format!("COVALENCE_TEST_S3_{name}")).expect(name);
            let prefix = format!("bench-{:016x}", covalence_lib_rand::random::<u64>());
            let parallel: usize = option("parallel", "16").parse().unwrap();
            Box::new(move || {
                let location = S3Location::new(&var("BUCKET"), &prefix).unwrap();
                let credentials = Credentials::new(var("ACCESS_KEY"), var("SECRET_KEY"));
                let store =
                    S3Kv::new(&var("ENDPOINT"), "us-east-1", location, credentials).unwrap();
                let store = store.concurrency(parallel);
                Arc::new(S3Refs::new(store.max_idle_connections(parallel)))
            })
        }
        other => panic!("unknown store {other}"),
    };
    let refs = open();
    println!("{kind}: {names} names, {seconds} s for each race");

    for &count in &writers {
        for (label, handles) in [
            ("one handle", vec![refs.clone(); count]),
            ("a handle each", (0..count).map(|_| open()).collect()),
        ] {
            let name = format!("hot/{count}/{label}");
            refs.create(&name, root(0)).unwrap();
            let (tally, elapsed) = race(count, seconds, |number, stop| {
                advance(&*handles[number], &name, stop)
            });
            // Exactly the writes that were reported as done were done.
            if tally.errors.is_empty() {
                assert_eq!(generation(&*refs, &name), tally.taken.len() + 1);
            }
            tally.report(&format!("1 name, {count} writers, {label}"), elapsed);

            let name = |number| format!("own/{count}/{label}/{number}");
            for number in 0..count {
                refs.create(&name(number), root(0)).unwrap();
            }
            let (tally, elapsed) = race(count, seconds, |number, stop| {
                advance(&*handles[number], &name(number), stop)
            });
            assert_eq!(tally.conflicts, 0);
            tally.report(&format!("{count} names, {count} writers, {label}"), elapsed);
        }
    }

    // Readers of one handle, while another thread writes through it.
    let busy = writers.iter().copied().max().unwrap();
    refs.create("read", root(0)).unwrap();
    refs.create("write", root(0)).unwrap();
    for writing in [false, true] {
        let (tally, elapsed) = race(busy + 1, seconds, |number, stop| {
            if number == 0 {
                while !writing && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1));
                }
                advance(&*refs, "write", stop);
                return Tally::default();
            }
            let mut tally = Tally::default();
            while !stop.load(Ordering::Relaxed) {
                let start = Instant::now();
                assert!(refs.get("read").unwrap().is_some());
                tally.taken.push(start.elapsed());
            }
            tally
        });
        let beside = if writing { ", 1 writer" } else { "" };
        tally.report(&format!("get, {busy} readers{beside}"), elapsed);
    }

    let name = |number: usize| format!("many/{number:08}");
    timed("create, 32 threads", names, || {
        thread::scope(|scope| {
            for first in 0..32 {
                let refs = &refs;
                scope.spawn(move || {
                    for number in (first..names).step_by(32) {
                        refs.create(&name(number), root(number)).unwrap();
                    }
                });
            }
        });
    });
    for limit in [1000, 100] {
        let found = timed(&format!("list, pages of {limit}"), names, || {
            scan(&*refs, "many/", limit)
        });
        assert!(found.iter().cloned().eq((0..names).map(name)));
    }

    // Leave one in a hundred, then list past the deleted ones.
    timed(
        "delete 99%, 32 threads",
        names - names.div_ceil(100),
        || {
            thread::scope(|scope| {
                for first in 0..32 {
                    let refs = &refs;
                    scope.spawn(move || {
                        for number in (first..names).step_by(32).filter(|n| n % 100 != 0) {
                            let head = refs.get(&name(number)).unwrap().unwrap();
                            refs.delete(&name(number), head.version).unwrap();
                        }
                    });
                }
            });
        },
    );
    let left = names.div_ceil(100);
    for limit in [1000, 1] {
        let found = timed(
            &format!("list after deletes, pages of {limit}"),
            left,
            || scan(&*refs, "many/", limit),
        );
        assert_eq!(found.len(), left);
    }
}
