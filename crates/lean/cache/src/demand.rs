//! One optional diagnostic for a targeted restore's socket server. A stand-in
//! running alone has no server: omit measurements rather than claim zero traffic.
use std::{
    io::{self, Write},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

static SERVER: OnceLock<(Instant, Mutex<Demand>)> = OnceLock::new();

#[derive(Clone, Copy, Default)]
struct Demand {
    lookups: u64,
    lookup: Duration,
    records: u64,
    multi: u64,
    local: u64,
    gets: u64,
    hits: u64,
    bytes: u64,
    active: u64,
    peak: u64,
    get: Duration,
    busy: Duration,
    since: Duration,
    last: Duration,
}

pub(crate) fn start() {
    SERVER.get_or_init(|| (Instant::now(), Mutex::default()));
}

fn update<T>(f: impl FnOnce(&mut Demand, Duration) -> T) -> Option<T> {
    let (start, stats) = SERVER.get()?;
    let mut stats = stats.lock().ok()?;
    Some(f(&mut stats, start.elapsed()))
}

pub(crate) fn lookup(elapsed: Duration) {
    update(|d, _| {
        d.lookups += 1;
        d.lookup += elapsed;
    });
}

/// Count installed records by fanout and the files already present for them.
pub(crate) fn installed(files: usize, local: usize) {
    update(|d, _| {
        d.records += 1;
        d.multi += u64::from(files > 1);
        d.local += local as u64;
    });
}

impl Demand {
    fn begin(&mut self, now: Duration) -> Duration {
        if self.active == 0 {
            self.since = now;
        }
        self.active += 1;
        self.peak = self.peak.max(self.active);
        now
    }

    fn end(&mut self, start: Duration, now: Duration, bytes: Option<u64>) {
        self.active -= 1;
        if self.active == 0 {
            self.busy += now - self.since;
        }
        self.gets += 1;
        self.get += now - start;
        self.last = now;
        if let Some(n) = bytes {
            self.hits += 1;
            self.bytes = self.bytes.saturating_add(n);
        }
    }
}

/// Include decoding, CID verification and writing. Count decoded bytes only
/// for completed bodies. Never hold the statistics lock over a store read.
pub(crate) fn body<E>(fetch: impl FnOnce() -> Result<Option<u64>, E>) -> Result<Option<u64>, E> {
    let start = update(Demand::begin);
    let result = fetch();
    if let Some(start) = start {
        update(|d, now| d.end(start, now, result.as_ref().ok().copied().flatten()));
    }
    result
}

pub(crate) fn report() {
    let Some(d) = update(|d, _| *d) else { return };
    if d.active == 0 && (d.lookups > 0 || d.gets > 0) {
        let _ = writeln!(
            io::stderr(),
            "Lake cache: demand v1 lookups={} lookup_ms={} records={} multi={} local={} gets={} hits={} bytes={} peak={} get_ms={} busy_ms={} last_ms={}",
            d.lookups,
            d.lookup.as_millis(),
            d.records,
            d.multi,
            d.local,
            d.gets,
            d.hits,
            d.bytes,
            d.peak,
            d.get.as_millis(),
            d.busy.as_millis(),
            d.last.as_millis()
        );
    }
}

#[test]
fn overlapping_reads_count_busy_time_once_and_exclude_idle_gaps() {
    let ms = Duration::from_millis;
    let mut d = Demand::default();
    let a = d.begin(ms(10));
    let b = d.begin(ms(12));
    d.end(b, ms(15), None);
    d.end(a, ms(18), Some(100));
    let c = d.begin(ms(20));
    d.end(c, ms(23), Some(50));
    assert_eq!((d.gets, d.hits, d.bytes, d.peak), (3, 2, 150, 2));
    assert_eq!((d.get, d.busy, d.last), (ms(14), ms(11), ms(23)));
}
