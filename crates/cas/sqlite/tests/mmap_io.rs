//! What a whole-block read costs the process, with and without
//! `set_mmap_size`, on a disk-backed and on a tmpfs database. One test,
//! alone in its binary, so the counters are its own.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Get, Put};
use covalence_lib_cid::Cid;

const SIZE: u64 = 32 << 20;
/// Kernel fault-around beyond the block's own pages.
const SLACK: u64 = 8 << 20;

/// Bytes this process has read through system calls, cached or not.
fn read_bytes() -> u64 {
    let io = std::fs::read_to_string("/proc/self/io").unwrap();
    let line = io.lines().find(|line| line.starts_with("rchar:")).unwrap();
    line["rchar:".len()..].trim().parse().unwrap()
}

/// Resident bytes of this process's mappings of `file`, whatever filesystem
/// holds it, summed over every mapping (`Rss` in `/proc/self/smaps`).
fn mapped(file: &Path) -> u64 {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let mut current = false;
    let mut kib = 0;
    for line in smaps.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let header = fields.first().is_some_and(|range| {
            range.split_once('-').is_some_and(|(a, b)| {
                u64::from_str_radix(a, 16).is_ok() && u64::from_str_radix(b, 16).is_ok()
            })
        });
        if header {
            current = fields.len() > 5 && Path::new(&fields[5..].join(" ")) == file;
        } else if current && fields.first() == Some(&"Rss:") {
            kib += fields[1].parse::<u64>().unwrap();
        }
    }
    kib * 1024
}

/// Read the block once with a fresh store and check it. Returns the syscall
/// bytes the read took and the resident bytes of the database's mappings.
fn read_once(file: &Path, cid: &Cid, data: &[u8], mmap: Option<u64>) -> (u64, u64) {
    let store = SqliteCas::open(file).unwrap();
    if let Some(size) = mmap {
        store.set_mmap_size(size).unwrap();
    }
    let before = read_bytes();
    let bytes = store.get_unchecked(cid).unwrap().unwrap();
    let read = read_bytes() - before;
    let resident = mapped(file);
    assert!(&bytes[..] == data);
    (read, resident)
}

/// A store at `dir/store` holding `data`, checkpointed into the main file.
/// None if the filesystem could not take it, for example a small tmpfs where
/// the checkpoint at close fails and the block stays in the WAL.
fn setup(dir: &Path, data: &[u8]) -> Option<(PathBuf, Cid)> {
    let file = dir.join("store");
    // Dropping the only writer checkpoints the WAL into the main file.
    let cid: Cid = SqliteCas::open(&file)
        .ok()?
        .put(data.to_vec().into())
        .ok()?;
    let wal = std::fs::metadata(dir.join("store-wal")).map_or(0, |m| m.len());
    let main = std::fs::metadata(&file).ok()?.len();
    (main >= SIZE && wal == 0).then(|| (file.canonicalize().unwrap(), cid))
}

/// Whether `path` lies on tmpfs, by its longest mount point in mountinfo.
fn on_tmpfs(path: &Path) -> bool {
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut best: Option<(usize, bool)> = None;
    for line in info.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let (Some(point), Some(dash)) = (fields.get(4), fields.iter().position(|f| *f == "-"))
        else {
            continue;
        };
        if path.starts_with(point) && best.is_none_or(|(len, _)| point.len() > len) {
            best = Some((point.len(), fields.get(dash + 1) == Some(&"tmpfs")));
        }
    }
    best.is_some_and(|(_, tmpfs)| tmpfs)
}

fn check(file: &Path, cid: &Cid, data: &[u8]) {
    let at = file.display();

    // By default and when explicitly disabled, bytes come through read(2).
    for mmap in [None, Some(0)] {
        let (read, resident) = read_once(file, cid, data, mmap);
        assert!(
            (SIZE..2 * SIZE).contains(&read),
            "{at}: mmap {mmap:?} took {read} syscall bytes"
        );
        assert_eq!(
            resident, 0,
            "{at}: mmap {mmap:?} left {resident} bytes mapped"
        );
    }

    // Opted in: the bytes come from the mapping, not read(2), and the
    // mapping holds about the block's length.
    let (read, resident) = read_once(file, cid, data, Some(256 << 20));
    assert!(
        read < SIZE / 8,
        "{at}: mapped read took {read} syscall bytes"
    );
    assert!(
        resident >= SIZE / 2,
        "{at}: mapped read held {resident} bytes"
    );
    assert!(
        resident <= SIZE + SLACK,
        "{at}: mapped read held {resident} bytes"
    );
}

#[test]
fn whole_reads_cost_about_their_own_length() {
    let data: Vec<u8> = (0..SIZE)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    // Cargo's per-target scratch directory, on the build's own filesystem.
    let disk = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (file, cid) = setup(disk.path(), &data).expect("the build directory takes the store");
    check(&file, &cid, &data);
    // tmpfs, where the kernel counts a file mapping as shared memory: the
    // first tmpfs candidate that can hold the store and its WAL.
    let candidates = [std::env::temp_dir(), PathBuf::from("/dev/shm")];
    let tmpfs = candidates
        .iter()
        .filter(|dir| dir.is_dir() && on_tmpfs(dir))
        .find_map(|dir| {
            let temp = tempfile::tempdir_in(dir).ok()?;
            let store = setup(temp.path(), &data)?;
            Some((temp, store))
        });
    match tmpfs {
        Some((_temp, (file, cid))) => check(&file, &cid, &data),
        None => eprintln!("no tmpfs candidate could hold the store; checked disk only"),
    }
}
