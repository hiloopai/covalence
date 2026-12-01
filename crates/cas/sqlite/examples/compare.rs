//! Compare the original and compressed SQLite stores on deterministic blobs.
//!
//! Run `cargo run --release -p covalence-cas-sqlite --example compare --
//! 10000 4096`, or pass `--help` for usage.
//!
//! CSV output records one run per store and pattern. Blob generation, expected
//! CID computation, opening databases, duplicate writes and connection closing
//! are outside the timed loops. Gets use `get_fact`, which checks every blob.
//! Reads follow writes on the same connection and may use SQLite and OS caches.
//! Disk bytes sum file lengths after closing the connection, including any
//! remaining SQLite sidecars. Writes use each store's normal durability settings.
//!
//! Related blobs repeat one text with a unique counter; pseudorandom blobs use
//! a fixed SplitMix64 sequence and a unique counter. The stores receive identical
//! bytes, in the same order. Every blob is written again outside the timed loop
//! to assert deduplication. This is a baseline, without repeated trials or cache
//! eviction; compare measurements under the same build and machine conditions.

use std::{fs, hint::black_box, path::Path, time::Instant};

use covalence_cas_sqlite::{FossilCas, SimpleSqliteCas};
use covalence_cas_trait::{Cas, Error, GetExt};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;

struct Args {
    count: usize,
    blob_size: usize,
}

impl Args {
    fn parse() -> Result<Option<Self>, BoxError> {
        let mut args = std::env::args().skip(1);
        let count = match args.next().as_deref() {
            Some("--help" | "-h") => {
                println!(
                    "Compare simple and compressed SQLite CAS stores on deterministic blobs.\n\n\
                     Usage: compare [COUNT [BLOB_SIZE]]\n\
                     Defaults: COUNT=10000, BLOB_SIZE=4096 bytes.\n\
                     COUNT must be positive; BLOB_SIZE must be 8..67108864.\n\n\
                     Example: cargo run --release -p covalence-cas-sqlite --example compare -- 10000 4096\n\n\
                     Outputs CSV. Reads are checked and follow writes with warm caches.\n\
                     Duplicate writes and connection closing are untimed. Disk bytes include\n\
                     remaining sidecars after closing. Run repeated trials under the same\n\
                     conditions before drawing performance conclusions."
                );
                return Ok(None);
            }
            Some(count) => positive_count(count)?,
            None => 10_000,
        };
        let blob_size = args.next().map_or(Ok(4096), |size| blob_size(&size))?;
        if args.next().is_some() {
            return Err("expected at most COUNT and BLOB_SIZE; see --help".into());
        }
        Ok(Some(Self { count, blob_size }))
    }
}

fn positive_count(text: &str) -> Result<usize, String> {
    let count: usize = text.parse().map_err(|_| "expected a positive integer")?;
    if count == 0 {
        return Err("count must be positive".into());
    }
    Ok(count)
}

fn blob_size(text: &str) -> Result<usize, String> {
    let size: usize = text.parse().map_err(|_| "expected an integer byte count")?;
    if !(8..=64 * 1024 * 1024).contains(&size) {
        return Err("blob size must be between 8 and 67108864 bytes".into());
    }
    Ok(size)
}

#[derive(Clone, Copy)]
enum Pattern {
    Related,
    Pseudorandom,
}

impl Pattern {
    fn name(self) -> &'static str {
        match self {
            Self::Related => "related",
            Self::Pseudorandom => "pseudorandom",
        }
    }

    fn blobs(self, count: usize, size: usize) -> Vec<Bytes> {
        let text = b"Covalence stores content-addressed bytes.\n";
        let mut state = 0x434f_5641_4c45_4e43u64;
        (0..count)
            .map(|index| {
                let mut data = vec![0; size];
                match self {
                    Self::Related => {
                        for (byte, source) in data.iter_mut().zip(text.iter().cycle()) {
                            *byte = *source;
                        }
                    }
                    Self::Pseudorandom => {
                        for chunk in data.chunks_mut(8) {
                            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                            let mut word = state;
                            word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                            word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                            let bytes = (word ^ (word >> 31)).to_le_bytes();
                            chunk.copy_from_slice(&bytes[..chunk.len()]);
                        }
                    }
                }
                data[..8].copy_from_slice(&(index as u64).to_le_bytes());
                data.into()
            })
            .collect()
    }
}

fn assert_counts(store: &dyn Cas, count: usize, bytes: usize) -> Result<(), BoxError> {
    let Value::Map(stats) = store.stats()? else {
        panic!("SQLite stores must report their block and byte counts");
    };
    assert_eq!(
        stats.get("blocks"),
        Some(&Value::Integer(count.try_into()?))
    );
    assert_eq!(stats.get("bytes"), Some(&Value::Integer(bytes.try_into()?)));
    Ok(())
}

fn measure<S: Cas>(
    name: &str,
    pattern: Pattern,
    blobs: &[Bytes],
    keys: &[Cid],
    open: impl FnOnce(&Path) -> Result<S, Error>,
) -> Result<(), BoxError> {
    let directory = tempfile::tempdir()?;
    let store = open(&directory.path().join("store.sqlite"))?;
    let total_bytes = blobs.len() * blobs[0].len();

    let start = Instant::now();
    for (bytes, expected) in blobs.iter().zip(keys) {
        assert_eq!(store.put(bytes.clone())?, *expected);
    }
    let put = start.elapsed();

    let start = Instant::now();
    for key in keys {
        let fact = store.get_fact(key)?.expect("a written blob must exist");
        black_box(fact.bytes());
    }
    let get = start.elapsed();

    assert_counts(&store, blobs.len(), total_bytes)?;
    for (bytes, expected) in blobs.iter().zip(keys) {
        assert_eq!(store.put(bytes.clone())?, *expected);
    }
    assert_counts(&store, blobs.len(), total_bytes)?;
    drop(store);

    let mut disk_bytes = 0;
    for entry in fs::read_dir(directory.path())? {
        disk_bytes += entry?.metadata()?.len();
    }
    println!(
        "{},{name},{},{},{:.6},{:.2},{:.6},{:.2},{disk_bytes}",
        pattern.name(),
        blobs.len(),
        blobs[0].len(),
        put.as_secs_f64(),
        blobs.len() as f64 / put.as_secs_f64(),
        get.as_secs_f64(),
        blobs.len() as f64 / get.as_secs_f64(),
    );
    Ok(())
}

fn main() -> Result<(), BoxError> {
    let Some(args) = Args::parse()? else {
        return Ok(());
    };
    args.count
        .checked_mul(args.blob_size)
        .ok_or("count times blob size exceeds the address space")?;
    println!(
        "pattern,backend,count,blob_bytes,put_seconds,put_per_second,checked_get_seconds,checked_get_per_second,disk_bytes"
    );
    for pattern in [Pattern::Related, Pattern::Pseudorandom] {
        let blobs = pattern.blobs(args.count, args.blob_size);
        let keys: Vec<Cid> = blobs.iter().map(|bytes| Blake3::of(bytes).into()).collect();
        measure("simple", pattern, &blobs, &keys, |path| {
            SimpleSqliteCas::open(path)
        })?;
        measure("fossil", pattern, &blobs, &keys, |path| {
            FossilCas::open(path)
        })?;
    }
    Ok(())
}
