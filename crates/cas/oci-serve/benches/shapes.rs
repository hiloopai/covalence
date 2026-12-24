//! End-to-end loopback workloads. Times are descriptive, not test thresholds.
use std::{ops::Range, sync::Arc};

use covalence_cas_bench::{
    CountingCas, Shape, Suite, config,
    criterion::{Criterion, criterion_group, criterion_main},
};

#[path = "../tests/support/mod.rs"]
mod support;
use support::Fixture;

/// A server that holds one blob, and the path to that blob.
fn serving(data: &[u8]) -> (Arc<CountingCas>, (Fixture, String)) {
    let (registry, store) = Fixture::counted().unwrap();
    let digest = registry.upload("bench", data, &[]);
    (store, (registry, format!("/v2/bench/blobs/{digest}")))
}

fn read(registry: &Fixture, path: &str, data: &[u8], windows: &[Range<usize>]) {
    for window in windows {
        if window.len() < data.len() {
            registry.check_range(path, data, window.clone());
            continue;
        }
        let mut reply = registry.call("GET", path, &[], b"");
        assert_eq!(reply.status(), 200);
        let body = reply
            .body_mut()
            .with_config()
            .limit(data.len() as u64 + 1)
            .read_to_vec()
            .unwrap();
        assert!(body == data);
    }
}

fn shapes(criterion: &mut Criterion) {
    let mut suite = Suite::new(criterion, "oci_serve");
    for shape in Shape::ALL {
        let (data, windows) = (shape.payload(), shape.windows());
        let empty = || {
            let (registry, store) = Fixture::counted().unwrap();
            (store, registry)
        };
        suite.cold(shape.write("upload"), empty, |registry| {
            registry.upload("bench", &data, &[])
        });
        suite.cold(
            shape.read("read_cold"),
            || serving(&data),
            |(registry, path)| read(registry, path, &data, &windows),
        );
        suite.warm(
            shape.read("read_warm"),
            || serving(&data),
            |(registry, path)| read(registry, path, &data, &windows),
        );
    }
}

criterion_group! {
    name = benches;
    config = config();
    targets = shapes
}
criterion_main!(benches);
