//! End-to-end loopback workloads. Times are descriptive, not test thresholds.
use std::time::Instant;

use covalence_cas_bench::CountingCas;
use covalence_lib_error::BoxError;

#[path = "../tests/support/mod.rs"]
mod support;
use support::{Fixture, RANDOM, Shape, payload, ranges};

const SHAPES: [Shape; 4] = [
    Shape {
        name: "tiny",
        size: 128,
        requests: 1000,
        range: None,
    },
    RANDOM,
    Shape {
        name: "fat",
        size: 16 << 20,
        requests: 1,
        range: None,
    },
    Shape {
        name: "cache",
        size: 1 << 20,
        requests: 1,
        range: Some(4096),
    },
];

fn measure<T>(
    store: &CountingCas,
    name: &str,
    phase: &str,
    requests: usize,
    bytes: usize,
    run: impl FnOnce() -> T,
) -> T {
    let start = Instant::now();
    let result = run();
    let ns = start.elapsed().as_nanos();
    let io = store.take();
    println!(
        "{name},{phase},{requests},{bytes},{},{},{},{},{:.6},{:.6},{:.6}",
        ns / requests as u128,
        io.calls(),
        io.bytes_read,
        io.bytes_written,
        io.calls() as f64 / requests as f64,
        io.bytes_read as f64 / bytes as f64,
        io.bytes_written as f64 / bytes as f64
    );
    result
}

fn main() -> Result<(), BoxError> {
    println!(
        "shape,phase,requests,logical_bytes,ns_per_request,calls,bytes_read,bytes_written,calls_per_request,read_x,write_x"
    );
    for Shape {
        name,
        size,
        requests,
        range,
    } in SHAPES
    {
        let (registry, store) = Fixture::counted()?;
        let data = payload(size);
        let digest = measure(&store, name, "upload", 1, size, || {
            registry.upload("bench", &data, &[])
        });
        let path = format!("/v2/bench/blobs/{digest}");
        if let Some(len) = range {
            let trace: Vec<_> = ranges(size, len, requests).collect();
            for phase in ["cold", "warm"] {
                measure(&store, name, phase, requests, requests * len, || {
                    for window in &trace {
                        registry.check_range(&path, &data, window.clone());
                    }
                });
            }
        } else {
            measure(&store, name, "full", requests, requests * size, || {
                for _ in 0..requests {
                    let mut reply = registry.call("GET", &path, &[], b"");
                    assert_eq!(reply.status(), 200);
                    let body = reply
                        .body_mut()
                        .with_config()
                        .limit(size as u64 + 1)
                        .read_to_vec()
                        .unwrap();
                    assert!(body == data);
                }
            });
        }
    }
    Ok(())
}
