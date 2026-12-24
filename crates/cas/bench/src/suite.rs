use std::{env, fs, hint::black_box, path::Path, sync::Arc, time::Duration};

use criterion::{
    BatchSize, BenchmarkGroup, BenchmarkId, Criterion, Throughput, measurement::WallTime,
};
use serde_json::json;

use crate::{CountingCas, Counts};

/// What one iteration of a benchmark does, as its caller sees it.
///
/// Results are divided by these numbers, so an iteration can replay a whole
/// trace and still report the cost of one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    /// What is measured, such as `read_cold`.
    pub operation: &'static str,
    /// The workload: a [`Shape`](crate::Shape)'s name, or a fixture's.
    pub shape: &'static str,
    /// Logical operations in one iteration.
    pub ops: u64,
    /// Bytes the caller asked to move in one iteration. Amplification is
    /// relative to them, so they must not be zero.
    pub payload_bytes: u64,
}

/// Criterion's settings for these benchmarks. Its command line overrides them.
pub fn config() -> Criterion {
    Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3))
}

/// A Criterion group that also reports what each benchmark asks of its store.
///
/// - Benchmarks are named `suite/operation/shape`. Each part may hold
///   lowercase ASCII letters, digits, `_` and `-`.
/// - `setup` returns the store to count and the state that `run` uses. It is
///   not timed.
/// - Counts come from one untimed run. They are printed. When
///   `CRITERION_HOME` is set, they are also saved as `storage.json` beside
///   Criterion's own results.
pub struct Suite<'a> {
    name: &'static str,
    group: BenchmarkGroup<'a, WallTime>,
}

impl<'a> Suite<'a> {
    /// Start the suite `name`.
    ///
    /// # Panics
    ///
    /// If `name` has other characters than a name may hold.
    pub fn new(criterion: &'a mut Criterion, name: &'static str) -> Self {
        check_name(name);
        Self {
            name,
            group: criterion.benchmark_group(name),
        }
    }

    /// Measure `run` on new state each time.
    ///
    /// # Panics
    ///
    /// If `case` has an invalid name, no operations or no payload.
    pub fn cold<S, T>(
        &mut self,
        case: Case,
        mut setup: impl FnMut() -> (Arc<CountingCas>, S),
        mut run: impl FnMut(&S) -> T,
    ) {
        let mut counts = None;
        self.start(case)
            .bench_function(BenchmarkId::new(case.operation, case.shape), |bencher| {
                counts.get_or_insert_with(|| count(&setup(), &mut run));
                bencher.iter_batched_ref(
                    &mut setup,
                    |(_, state)| run(state),
                    BatchSize::PerIteration,
                );
            });
        self.finish(case, counts);
    }

    /// Measure `run` on state that an earlier `run` has already used.
    ///
    /// # Panics
    ///
    /// If `case` has an invalid name, no operations or no payload.
    pub fn warm<S, T>(
        &mut self,
        case: Case,
        mut setup: impl FnMut() -> (Arc<CountingCas>, S),
        mut run: impl FnMut(&S) -> T,
    ) {
        let mut used = None;
        self.start(case)
            .bench_function(BenchmarkId::new(case.operation, case.shape), |bencher| {
                let (subject, _) = used.get_or_insert_with(|| {
                    let subject = setup();
                    black_box(run(&subject.1));
                    let counts = count(&subject, &mut run);
                    (subject, counts)
                });
                bencher.iter_with_large_drop(|| run(&subject.1));
            });
        self.finish(case, used.map(|(_, counts)| counts));
    }

    fn start(&mut self, case: Case) -> &mut BenchmarkGroup<'a, WallTime> {
        check_name(case.operation);
        check_name(case.shape);
        assert!(case.ops > 0 && case.payload_bytes > 0, "{case:?} is empty");
        self.group.throughput(Throughput::ElementsAndBytes {
            elements: case.ops,
            bytes: case.payload_bytes,
        })
    }

    /// Report the counts, if Criterion ran the case.
    fn finish(&self, case: Case, counts: Option<Counts>) {
        let Some(counts) = counts else { return };
        let Case {
            operation,
            shape,
            ops,
            payload_bytes,
        } = case;
        println!(
            "{}/{operation}/{shape}: {:.3} calls/op, read {:.3}x, wrote {:.3}x",
            self.name,
            counts.calls() as f64 / ops as f64,
            counts.bytes_read as f64 / payload_bytes as f64,
            counts.bytes_written as f64 / payload_bytes as f64,
        );
        let Some(home) = env::var_os("CRITERION_HOME") else {
            return;
        };
        let results = Path::new(&home)
            .join(self.name)
            .join(operation)
            .join(shape)
            .join("new");
        // Criterion saves nothing when it only tests or lists benchmarks.
        if results.join("benchmark.json").exists() {
            let storage = json!({
                "ops": ops,
                "payload_bytes": payload_bytes,
                "calls": counts.calls(),
                "bytes_read": counts.bytes_read,
                "bytes_written": counts.bytes_written,
            });
            fs::write(results.join("storage.json"), storage.to_string())
                .expect("Criterion's results directory is writable");
        }
    }
}

/// What one `run` asks of the store.
fn count<S, T>((store, state): &(Arc<CountingCas>, S), run: &mut impl FnMut(&S) -> T) -> Counts {
    store.take();
    black_box(run(state));
    store.take()
}

fn check_name(name: &str) {
    let plain = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c);
    assert!(
        !name.is_empty() && name.bytes().all(plain),
        "{name:?} is not a benchmark name"
    );
}
