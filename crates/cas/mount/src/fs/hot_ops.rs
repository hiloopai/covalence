//! Fixed-size callback histograms, scoped to one FUSE session.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;
use tracing::{Span, field::Empty};

// Keep the declared tracing fields and the cumulative counters in the same order.
macro_rules! operations {
    ($($op:ident => $name:ident),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub(super) enum Op { $($op),+ }

        const NAMES: &[&str] = &[$(stringify!($name)),+];
        const FIELDS: &[[&str; 4]] = &[$([
            concat!(stringify!($name), ".le_100us"), concat!(stringify!($name), ".le_1ms"),
            concat!(stringify!($name), ".le_10ms"), concat!(stringify!($name), ".calls"),
        ]),+];

        pub(super) fn session() -> Span {
            tracing::info_span!(target: "covalence_cas", "cas.fuse.session", $(
                $name.le_100us = Empty, $name.le_1ms = Empty,
                $name.le_10ms = Empty, $name.calls = Empty,
            )+)
        }
    }
}

operations!(Lookup => lookup, Getattr => getattr, Read => read, Open => open, Flush => flush,
    Release => release, Opendir => opendir, Readdir => readdir, Releasedir => releasedir);

#[derive(Default)]
pub(super) struct HotOps([[AtomicU64; 4]; NAMES.len()]);

impl HotOps {
    pub(super) fn time(&self, op: Op) -> Timer<'_> {
        Timer {
            start: Instant::now(),
            buckets: &self.0[op as usize],
            op,
        }
    }

    pub(super) fn record(&self, session: &Span) {
        for (buckets, fields) in self.0.iter().zip(FIELDS) {
            let mut total = 0;
            for (bucket, &field) in buckets.iter().zip(fields) {
                total += bucket.load(Relaxed);
                session.record(field, total);
            }
        }
    }
}

pub(super) struct Timer<'a> {
    start: Instant,
    buckets: &'a [AtomicU64; 4],
    op: Op,
}

impl Drop for Timer<'_> {
    fn drop(&mut self) {
        let ns = self.start.elapsed().as_nanos();
        let bucket = match ns {
            ..=100_000 => 0,
            100_001..=1_000_000 => 1,
            1_000_001..=10_000_000 => 2,
            _ => 3,
        };
        self.buckets[bucket].fetch_add(1, Relaxed);
        if bucket == 3 {
            let op = NAMES[self.op as usize];
            // Retrospective marker: the measured duration is the attribute, not the marker width.
            tracing::info_span!(target: "covalence_cas", "cas.fuse.slow", op, cas.duration_ns = u64::try_from(ns).unwrap_or(u64::MAX));
        }
    }
}
