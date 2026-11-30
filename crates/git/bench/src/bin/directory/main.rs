//! Measure construction and order statistics of one flat Prolly directory.

mod store;

use std::{fs, path::PathBuf, sync::Arc, time::Instant};

use covalence_cas_prolly::Map;
use covalence_cas_vfs::{Content, Entry};
use covalence_lib_cid::Blake3;
use covalence_lib_cli::clap::{self, Parser, ValueEnum};
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use serde_json::json;
use store::Store;

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Bulk,
    Incremental,
}

#[derive(Parser)]
struct Args {
    mode: Mode,
    /// Directory for a temporary append-only block file (use disk, not tmpfs).
    scratch: PathBuf,
    #[arg(long, default_value_t = 1_000_000, value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
    entries: u64,
}

fn name(index: u64) -> Bytes {
    format!("file-{index:07}").into()
}

fn peak_kib() -> Result<u64, BoxError> {
    let status = fs::read_to_string("/proc/self/status")?;
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .ok_or("VmHWM unavailable")?
        .trim()
        .strip_suffix(" kB")
        .ok_or("unexpected VmHWM unit")?;
    Ok(value.trim().parse()?)
}

fn main() -> Result<(), BoxError> {
    let args = Args::parse();
    let store = Arc::new(Store::new(&args.scratch)?);
    let file = Entry::file(Content {
        link: Blake3::of(b"").into(),
        size: 0,
    })
    .to_value();
    let start = Instant::now();
    let entries = (0..args.entries).map(|index| (name(index), file.clone()));
    let map = match args.mode {
        Mode::Bulk => Map::build(store.clone(), entries)?,
        Mode::Incremental => {
            let mut map = Map::empty(store.clone())?;
            for (index, (key, value)) in entries.enumerate() {
                map = map.insert(key, value)?;
                if (index + 1) % 50_000 == 0 {
                    eprintln!(
                        "inserted {} in {:.2}s",
                        index + 1,
                        start.elapsed().as_secs_f64()
                    );
                }
            }
            map
        }
    };
    let (blocks, bytes) = store.finish()?;
    let build_seconds = start.elapsed().as_secs_f64();
    let build_peak_kib = peak_kib()?;
    let root = map.root();
    drop(map);
    let start = Instant::now();
    let map = Map::open(store, root);
    assert_eq!(map.len()?, args.entries);
    for index in 0..args.entries {
        let expected = name(index);
        assert_eq!(map.rank(&expected)?, index);
        let (key, value) = map.nth(index)?.ok_or("missing nth entry")?;
        assert_eq!(key, expected);
        assert_eq!(value, file);
    }
    assert_eq!(map.nth(args.entries)?, None);
    assert_eq!(map.rank(b"")?, 0);
    assert_eq!(map.rank(b"z")?, args.entries);
    println!(
        "{}",
        json!({
            "mode": args.mode.to_possible_value().unwrap().get_name(), "entries": args.entries,
            "root": root.to_string(), "blocks": blocks, "bytes": bytes,
            "rank_nth_pairs_checked": args.entries, "build_seconds": build_seconds,
            "check_seconds": start.elapsed().as_secs_f64(), "build_peak_rss_kib": build_peak_kib,
            "peak_rss_kib": peak_kib()?,
        })
    );
    Ok(())
}
