//! A derived representation, never another manifest. The validated v1 table
//! supplies the order, boundaries and hashes, even for an untrusted pack.

use std::{
    borrow::Borrow,
    fs::File,
    io::{self, Read, Write},
    ops::Range,
    path::Path,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use covalence_cas_fs::materialize::Folder;
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Blake3, Sha256};
use covalence_lib_serde::Serialize;

use super::{Artifact, BuildSnapshot, Hint, Placement, Selection, ZSTD_LEVEL};
use crate::{
    demand,
    error::{Error, IoResult, Result, encode, invalid},
    lake_hash, storage,
};

// Keep even incompressible frames inside one bucket read. Bound the work for
// arbitrarily many tiny (including empty) files independently of byte size.
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_FILES: usize = 512;

// A level-6 workspace for a full pack costs several MiB. Keep all sixteen
// workers for probes and uploads. Share a smaller set of workspaces for
// reading, verifying and compressing missing packs within a publication.
const ENCODERS: usize = 8;
type Compressor = zstd::bulk::Compressor<'static>;

#[derive(Default)]
struct Workspace {
    compressor: Option<Compressor>,
    raw: Vec<u8>,
    frame: Vec<u8>,
}

struct Encoders {
    idle: Mutex<Vec<Workspace>>,
    ready: Condvar,
}

// Always return the slot, even if initialization or compression fails.
struct Slot<'a> {
    pool: &'a Encoders,
    workspace: Workspace,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.pool
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(std::mem::take(&mut self.workspace));
        self.pool.ready.notify_one();
    }
}

impl Encoders {
    fn new(width: usize) -> Self {
        assert!(width > 0);
        Self {
            idle: Mutex::new((0..width).map(|_| Workspace::default()).collect()),
            ready: Condvar::new(),
        }
    }

    fn acquire(&self) -> Result<Slot<'_>> {
        let idle = self.idle.lock().map_err(|_| Error::Worker)?;
        let mut idle = self
            .ready
            .wait_while(idle, |slots| slots.is_empty())
            .map_err(|_| Error::Worker)?;
        Ok(Slot {
            pool: self,
            workspace: idle.pop().ok_or(Error::Worker)?,
        })
    }

    // Never hold the pool mutex across I/O or compression. Only the current
    // pack's prefix is visible to the reader, verifier and compressor.
    fn compress(&self, size: usize, fill: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<Vec<u8>> {
        let mut slot = self.acquire()?;
        let Workspace {
            compressor,
            raw,
            frame,
        } = &mut slot.workspace;
        // Round up within the 1 MiB pack limit so successively larger packs
        // do not reallocate both buffers for each new high-water mark.
        let capacity = size.next_power_of_two();
        if size > raw.len() {
            raw.reserve_exact(capacity - raw.len());
            raw.resize(size, 0);
        }
        let raw = &mut raw[..size];
        fill(raw)?;
        let mut encoder = match compressor.take() {
            Some(encoder) => encoder,
            None => zstd::bulk::Compressor::new(ZSTD_LEVEL)
                .operation("initialize snapshot pack compressor")?,
        };
        frame.clear();
        frame.reserve_exact(zstd::zstd_safe::compress_bound(capacity));
        encoder
            .compress_to_buffer(raw, frame)
            .operation("compress snapshot pack")?;
        *compressor = Some(encoder);
        // Return the slot before the conditional PUT. Copy compact frames,
        // but hand off the buffer itself when copying would save little.
        Ok(if frame.len() > frame.capacity() / 2 {
            std::mem::take(frame)
        } else {
            frame.clone()
        })
    }
}

// One compressed buffer per reader. A missing pack needs no allocation.
// A smaller pack must still enforce its own limit, not the spare capacity.
#[derive(Default)]
struct Frame {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Frame {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let needed = self.bytes.len() + bytes.len();
        if needed > self.bytes.capacity() {
            let capacity = needed.next_power_of_two().min(self.limit);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Decoder {
    context: Option<zstd::bulk::Decompressor<'static>>,
    raw: Vec<u8>,
}

#[derive(Default)]
struct Pack<'a, S> {
    files: Vec<(&'a str, &'a Artifact<S>)>,
    bytes: u64,
}

#[derive(Default)]
pub(super) struct Size {
    files: usize,
    pub(super) bytes: u64,
}

impl Size {
    pub(super) fn eligible(bytes: u64) -> bool {
        bytes <= MAX_BYTES
    }

    // Called only for eligible members, including those outside a selection.
    pub(super) fn push(&mut self, next: u64) -> bool {
        let split = self.files == MAX_FILES || self.bytes + next > MAX_BYTES;
        if split {
            *self = Self::default();
        }
        self.files += 1;
        self.bytes += next;
        split
    }

    pub(super) fn worthwhile(&self, total: u64) -> bool {
        // Keep both budgets monotone in file count and needed bytes: the
        // streaming reader first tests a superset of the missing files.
        let saved = self.files.saturating_sub(1) as u64;
        // Normally credit 1 KiB per saved GET above 2x, capped at 3x.
        let normal = 2 * self.bytes + self.bytes.min(saved * 1024);
        // A quarter-missing pack of small outputs can still cost 128 GETs.
        // For at least 64 saved reads, also accept up to 5x if the *whole*
        // decoded pack costs at most 8 KiB per saved GET.
        saved > 0
            && (total <= normal || (saved >= 64 && total <= (5 * self.bytes).min(saved * 8192)))
    }
}

fn plan<S: Borrow<str> + Default>(artifacts: &[(S, Artifact<S>)]) -> Vec<Pack<'_, S>> {
    let mut packs = Vec::new();
    let mut pack = Pack::default();
    let mut size = Size::default();
    for (name, artifact) in artifacts {
        if !Size::eligible(artifact.bytes) {
            continue;
        }
        if size.push(artifact.bytes) {
            packs.push(std::mem::take(&mut pack));
        }
        pack.files.push((name.borrow(), artifact));
        pack.bytes = size.bytes;
    }
    packs.push(pack);
    packs.retain(|pack| pack.files.len() > 1);
    packs
}

fn store_error(source: covalence_kv_trait::Error) -> Error {
    Error::Store {
        operation: "publish snapshot pack".into(),
        source,
    }
}

impl<'a, S: Borrow<str> + Serialize> Pack<'a, S> {
    fn key(&self, scope: &str) -> Result<String> {
        let id = Blake3::of(&encode(&self.files)?);
        Ok(format!("lake/{scope}/packs/v1/{id}.zst"))
    }

    fn slices<'b>(
        &self,
        mut raw: &'b [u8],
    ) -> impl Iterator<Item = (&'a str, &'a Artifact<S>, &'b [u8])> {
        self.files.iter().map(move |&(name, artifact)| {
            let (file, rest) = raw.split_at(artifact.bytes as usize);
            raw = rest;
            (name, artifact, file)
        })
    }

    fn verify(&self, raw: &[u8]) -> Result<()> {
        if raw.len() as u64 != self.bytes {
            return Err(invalid("wrong-length snapshot pack"));
        }
        for (name, artifact, bytes) in self.slices(raw) {
            if Sha256::of(bytes) != artifact.id()? {
                return Err(invalid("snapshot pack member does not match CID"));
            }
            lake_hash::check(name, bytes)?;
        }
        Ok(())
    }

    fn publish(&self, kv: &dyn Kv, scope: &str, dir: &Path, encoders: &Encoders) -> Result<()> {
        let key = self.key(scope)?;
        if kv.exists(key.as_bytes()).map_err(store_error)? {
            return Ok(());
        }
        let frame = encoders.compress(self.bytes as usize, |raw| {
            let mut rest = &mut *raw;
            for &(name, artifact) in &self.files {
                let (file, tail) = rest.split_at_mut(artifact.bytes as usize);
                File::open(dir.join(name))
                    .and_then(|mut f| f.read_exact(file))
                    .operation("read snapshot pack member")?;
                rest = tail;
            }
            // The shared cache may have changed since publication of the blobs.
            self.verify(raw)
        })?;
        kv.put_new(key.as_bytes(), frame.into())
            .map_err(store_error)?;
        Ok(())
    }

    fn frame<'b>(&self, kv: &dyn Kv, key: &str, frame: &'b mut Frame) -> Option<&'b [u8]> {
        frame.bytes.clear();
        frame.limit = zstd::zstd_safe::compress_bound(self.bytes as usize);
        let len = kv.get_to(key.as_bytes(), frame).ok()??;
        let bytes = frame.bytes.as_slice();
        if bytes.len() as u64 != len
            || zstd::zstd_safe::find_frame_compressed_size(bytes).ok()? != bytes.len()
        {
            return None;
        }
        Some(bytes)
    }

    fn decode<'b>(&self, frame: &[u8], scratch: &'b mut Decoder) -> Option<&'b [u8]> {
        let size = self.bytes as usize;
        if scratch.raw.len() < size {
            scratch
                .raw
                .reserve_exact(size.next_power_of_two() - scratch.raw.len());
            scratch.raw.resize(size, 0);
        }
        // Keep the context only after a successful decode. A bad frame
        // cannot leave decoder state for the next pack on this stripe.
        let mut decoder = scratch.context.take().unwrap_or_default();
        let len = decoder
            .decompress_to_buffer(frame, &mut scratch.raw[..size])
            .ok()?;
        let raw = &scratch.raw[..len];
        self.verify(raw).ok()?;
        scratch.context = Some(decoder);
        Some(raw)
    }
}

// Each retained range describes one complete original pack, possibly
// interspersed with oversized individual files. Budget only eligible rows.
fn wanted<S>(entries: &[(S, Artifact<S>)], hints: &[Hint]) -> Option<u64> {
    let mut total = Size::default();
    let mut missing = Size::default();
    for ((_, artifact), hint) in entries.iter().zip(hints) {
        if !Size::eligible(artifact.bytes) {
            continue;
        }
        if total.push(artifact.bytes) {
            return None;
        }
        if *hint == Hint::Missing {
            missing.push(artifact.bytes);
        }
    }
    missing.worthwhile(total.bytes).then_some(total.bytes)
}

pub(super) fn publish(snapshot: &BuildSnapshot, kv: &dyn Kv, dir: &Path) -> Result<()> {
    let packs = plan(snapshot.artifacts.entries());
    // Taking a slot before reading can start more encoders on short
    // batches. Aim for four packs per workspace, keeping at least four
    // slots so independent reads can still overlap.
    let width = packs.len().div_ceil(4).clamp(4, ENCODERS);
    let encoders = Encoders::new(width);
    storage::parallel(&packs, |_, pack| {
        pack.publish(kv, &snapshot.scope, dir, &encoders)
    })?;
    Ok(())
}

// A scheduled pack's row range and total decoded length.
type Job = (Range<usize>, u64);

// Pack ranges are ordered, disjoint and can span oversized rows. Only
// eligible rows inside a scheduled range can be served by a pack. Fetch
// the others directly without waiting for the last pack to be placed.
fn independent<S>(entries: &[(S, Artifact<S>)], hints: &[Hint], packs: &[Job]) -> Vec<usize> {
    let mut ranges = packs.iter().peekable();
    hints
        .iter()
        .enumerate()
        .filter_map(|(i, &hint)| {
            if hint != Hint::Missing {
                return None;
            }
            while ranges.next_if(|(range, _)| range.end <= i).is_some() {}
            let packed = Size::eligible(entries[i].1.bytes)
                && ranges.peek().is_some_and(|(range, _)| range.contains(&i));
            (!packed).then_some(i)
        })
        // Half as many readers: leave excess work to the normal pass.
        .take(packs.len() / 2)
        .collect()
}

// Return checks of independent files separately so the caller can size
// its remaining worker pool against the original batch of loose files.
pub(super) fn restore<S: Borrow<str> + Serialize + Sync>(
    snapshot: &Selection<S>,
    kv: &dyn Kv,
    dir: &Path,
    hints: &[Hint],
    placements: &mut [Placement],
    check: impl Fn(usize) -> Result<Placement> + Sync,
) -> Result<Vec<(usize, Placement)>> {
    if hints
        .iter()
        .filter(|&&h| h == Hint::Missing)
        .nth(1)
        .is_none()
    {
        return Ok(Vec::new());
    }
    let entries = snapshot.artifacts.entries();
    let packs = snapshot
        .pack_ranges
        .iter()
        .filter_map(|range| {
            let bytes = wanted(&entries[range.clone()], &hints[range.clone()])?;
            Some((range.clone(), bytes))
        })
        .collect::<Vec<_>>();
    if packs.is_empty() {
        return Ok(Vec::new());
    }
    // Stripe the jobs over four reusable 1 MiB buffers only after each
    // GET. Always lock the destination last: concurrent creates in one flat
    // directory contend on its metadata. No lock spans a store read.
    let scratch = std::array::from_fn::<_, 4, _>(|_| Mutex::new(Decoder::default()));
    // Distribute completed frames, not outstanding reads, across stripes.
    let next = AtomicUsize::new(0);
    let folder = Mutex::new((
        Folder::open(dir).operation("open snapshot artifacts")?,
        placements,
    ));
    let install = |input: &mut Frame, (range, bytes): &Job, sample: Option<&AtomicUsize>| {
        // Expand only active jobs. Use the same rows to form the canonical
        // key, verify every slice and record successful atomic creates.
        let rows = range
            .clone()
            .filter(|&j| Size::eligible(entries[j].1.bytes));
        let pack = Pack {
            files: rows
                .clone()
                .map(|j| (entries[j].0.borrow(), &entries[j].1))
                .collect(),
            bytes: *bytes,
        };
        let key = pack.key(&snapshot.scope)?;
        demand::body(|| -> Result<_> {
            // Only a pack failure is a miss. Local errors must propagate.
            let timer = sample.map(|count| (count, Instant::now()));
            let frame = pack.frame(kv, &key, input);
            if let Some((slow, start)) = timer
                && start.elapsed() >= Duration::from_millis(12)
            {
                slow.fetch_add(1, Ordering::Relaxed);
            }
            let Some(frame) = frame else {
                return Ok(None);
            };
            let i = next.fetch_add(1, Ordering::Relaxed);
            let mut buffer = scratch[i % scratch.len()]
                .lock()
                .map_err(|_| Error::Worker)?;
            let Some(raw) = pack.decode(frame, &mut buffer) else {
                return Ok(None);
            };
            let mut guard = folder.lock().map_err(|_| Error::Worker)?;
            let (folder, placed) = &mut *guard;
            for (j, (name, _, bytes)) in rows.zip(pack.slices(raw)) {
                if hints[j] != Hint::Missing {
                    continue;
                }
                // Already missing in the batch scan. Only count a successful
                // atomic create: a race winner still needs individual verification.
                let mut file = folder.stage(name).operation("stage snapshot pack member")?;
                file.writer()
                    .write_all(bytes)
                    .operation("write snapshot pack member")?;
                if file.commit().operation("place snapshot pack member")? {
                    placed[j] = Placement::Downloaded;
                }
            }
            Ok(Some(pack.bytes))
        })?;
        Ok(())
    };
    // Only sample large bucket batches. Use the first wave of real reads,
    // including misses, without counting time waiting to decode or commit.
    // Each pack fits one range; doubling the readers still stays below the
    // individual snapshot download budget and does not widen decoding.
    let directory = std::env::var_os(storage::POOL_DIR).is_some_and(|dir| !dir.is_empty());
    let probe = if !directory && packs.len() >= 8 * storage::WORKERS {
        storage::WORKERS
    } else {
        0
    };
    let (first, rest) = packs.split_at(probe);
    let slow = AtomicUsize::new(0);
    storage::parallel_fold(storage::WORKERS, first, |input, pack| {
        install(input, pack, Some(&slow))
    })?;
    let width = if slow.into_inner() >= storage::WORKERS * 3 / 4 {
        2 * storage::WORKERS
    } else {
        storage::WORKERS
    };
    // Only overlap slow bucket reads. 32 pack readers plus 16 individual
    // readers stay within the large-file budget. Neither group can claim
    // the other's files, and no records are published until both succeed.
    let early = if width > storage::WORKERS {
        independent(entries, hints, &packs)
    } else {
        Vec::new()
    };
    let install = |input: &mut Frame, pack: &Job| install(input, pack, None);
    if early.is_empty() {
        storage::parallel_fold(width, rest, install)?;
        return Ok(Vec::new());
    }
    alongside(&early, check, rest, install)
}

// Join both groups even on an error. Stop issuing work in the other
// group after a failure; no partial result can escape either group.
fn alongside<T: Sync>(
    files: &[usize],
    check: impl Fn(usize) -> Result<Placement> + Sync,
    packs: &[T],
    install: impl Fn(&mut Frame, &T) -> Result<()> + Sync,
) -> Result<Vec<(usize, Placement)>> {
    use std::sync::atomic::AtomicBool;

    let pack_failed = AtomicBool::new(false);
    let file_failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let downloads = std::thread::Builder::new()
            .spawn_scoped(scope, || {
                storage::parallel(files, |_, &i| {
                    if pack_failed.load(Ordering::Relaxed) {
                        // The pack error takes precedence below.
                        return Err(Error::Worker);
                    }
                    let placement =
                        check(i).inspect_err(|_| file_failed.store(true, Ordering::Relaxed))?;
                    Ok((i, placement))
                })
            })
            .operation("start snapshot downloads")?;
        let packed = storage::parallel_fold(2 * storage::WORKERS, packs, |input, pack| {
            if file_failed.load(Ordering::Relaxed) {
                return Ok(());
            }
            install(input, pack).inspect_err(|_| pack_failed.store(true, Ordering::Relaxed))
        });
        let individual = downloads.join().map_err(|_| Error::Worker)?;
        packed.and(individual)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_kv_memory::MemoryKv;
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
    };

    fn artifact(bytes: &[u8]) -> (String, Artifact) {
        let name = format!("{:016x}.art", lake_hash::of(bytes));
        (
            name,
            Artifact {
                cid: Sha256::of(bytes).to_string(),
                bytes: bytes.len() as u64,
            },
        )
    }

    #[test]
    fn overlap_only_selects_missing_rows_without_a_scheduled_pack() {
        let mut entries = (0..22).map(|i| artifact(&[i])).collect::<Vec<_>>();
        let packs = (0..8)
            .map(|i| (2 * i + 1..2 * i + 3, 2))
            .collect::<Vec<_>>();
        let mut hints = [Hint::Missing; 22];
        entries[4].1.bytes = MAX_BYTES + 1;
        entries[5].1.bytes = MAX_BYTES;
        entries[6].1.bytes = MAX_BYTES + 1;
        hints[6] = Hint::Unused;
        hints[17] = Hint::Present;
        // Before, inside and after the pack ranges, capped at four jobs.
        assert_eq!(independent(&entries, &hints, &packs), [0, 4, 18, 19]);
    }

    #[test]
    fn concurrent_downloads_keep_row_identity_and_propagate_either_failure() {
        let files = [9, 11, 17];
        let check = |i| {
            Ok(match i {
                9 => Placement::Local,
                11 => Placement::Missing,
                17 => Placement::Downloaded,
                _ => unreachable!(),
            })
        };
        let result = alongside(&files, check, &[()], |_, _| Ok(())).unwrap();
        assert!(
            result
                == [
                    (9, Placement::Local),
                    (11, Placement::Missing),
                    (17, Placement::Downloaded)
                ]
        );
        let failure = alongside(&files, |_| Err(invalid("bad blob")), &[()], |_, _| Ok(()));
        assert!(failure.err().unwrap().to_string().contains("bad blob"));
        let failure = alongside(&files, check, &[()], |_, _| Err(invalid("bad placement")));
        assert!(failure.err().unwrap().to_string().contains("bad placement"));
    }

    #[test]
    fn planning_bounds_files_and_bytes_and_skips_large_files_and_singletons() {
        let mut artifacts = Vec::new();
        let sizes = [MAX_BYTES, MAX_BYTES + 1, MAX_BYTES - 1, 1]
            .into_iter()
            .chain(std::iter::repeat_n(1, MAX_FILES + 1));
        for (i, bytes) in sizes.enumerate() {
            artifacts.push((
                format!("{i:016x}"),
                Artifact {
                    cid: String::new(),
                    bytes,
                },
            ));
        }
        let packs = plan(&artifacts);
        assert_eq!(packs.len(), 2);
        assert_eq!((packs[0].files.len(), packs[0].bytes), (2, MAX_BYTES));
        assert_eq!(packs[1].files.len(), MAX_FILES);
        let mut hints = vec![Hint::Unused; MAX_FILES];
        let entries = &artifacts[4..4 + MAX_FILES];
        hints[..2].fill(Hint::Missing);
        assert_eq!(wanted(entries, &hints), None);
        hints[..MAX_FILES / 2].fill(Hint::Missing);
        assert_eq!(wanted(entries, &hints), Some(MAX_FILES as u64));
        assert_eq!(
            wanted(&artifacts[2..4], &[Hint::Missing, Hint::Present]),
            None
        );
    }

    #[test]
    fn small_file_savings_are_bounded_by_both_bytes_and_requests() {
        let mut needed = Size::default();
        assert!(!needed.worthwhile(0));
        needed.push(0);
        assert!(!needed.worthwhile(0));
        needed.push(0);
        assert!(needed.worthwhile(0));
        assert!(!needed.worthwhile(1));

        // Below the high-fanout threshold even tiny members stop at 3x.
        let tiny = Size {
            files: 64,
            bytes: 400,
        };
        assert!(tiny.worthwhile(1200));
        assert!(!tiny.worthwhile(1201));

        // With fewer requests to save, the per-request budget binds first.
        let mut larger = Size {
            files: 2,
            bytes: 4096,
        };
        assert!(larger.worthwhile(8192 + 1024));
        assert!(!larger.worthwhile(8192 + 1025));
        larger.push(0);
        assert!(larger.worthwhile(8192 + 1025));
    }

    #[test]
    fn high_fanout_packs_bound_total_work_per_byte_and_per_saved_read() {
        let mut missing = Size {
            files: 64,
            bytes: 100 * 1024,
        };
        assert!(!missing.worthwhile(500 * 1024));
        missing.push(0);
        assert!(missing.worthwhile(500 * 1024));
        assert!(!missing.worthwhile(500 * 1024 + 1));

        missing.bytes = 110 * 1024;
        assert!(missing.worthwhile(512 * 1024));
        assert!(!missing.worthwhile(512 * 1024 + 1));
        missing.push(0);
        assert!(missing.worthwhile(512 * 1024 + 1));

        // The additional budget must not exclude an already worthwhile pack.
        missing.bytes = MAX_BYTES / 2;
        assert!(missing.worthwhile(MAX_BYTES));
    }

    #[test]
    fn partial_pack_checks_unrequested_members_and_leaves_race_winners_for_verification() {
        let kv = MemoryKv::default();
        let dir = tempfile::tempdir().unwrap();
        let mut files = (0..5u8).map(|i| (artifact(&[i]), i)).collect::<Vec<_>>();
        files.sort_by(|((a, _), _), ((b, _), _)| a.cmp(b));
        let (entries, mut raw): (Vec<_>, Vec<_>) = files.into_iter().unzip();
        let snapshot = Selection {
            scope: "a/b".into(),
            records: BTreeMap::new(),
            pack_ranges: std::iter::once(0..entries.len()).collect(),
            artifacts: crate::snapshot::flat::FlatMap(entries.into()),
        };
        let packs = plan(snapshot.artifacts.entries());
        let pack = &packs[0];
        let key = pack.key(&snapshot.scope).unwrap();
        let first = pack.files[0].0;
        let second = pack.files[1].0;
        let mut hints = vec![Hint::Unused; raw.len()];
        hints[..2].fill(Hint::Missing);
        let place = || {
            let mut placed = vec![Placement::Missing; hints.len()];
            restore(
                &snapshot,
                &kv,
                dir.path(),
                &hints,
                &mut placed,
                |_| unreachable!(),
            )
            .unwrap();
            placed
        };
        let store = |bytes: &[u8]| {
            kv.put(
                key.as_bytes(),
                zstd::bulk::compress(bytes, 1).unwrap().into(),
            )
            .unwrap();
        };
        // Two of five bytes qualify. A bad *unrequested* byte must still
        // force both missing members through individual verification.
        raw[4] ^= 1;
        store(&raw);
        assert!(place().iter().all(|&p| p == Placement::Missing));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        raw[4] ^= 1;
        store(&raw);
        fs::write(dir.path().join(second), b"raced").unwrap();
        let placed = place();
        assert!(placed[0] == Placement::Downloaded);
        assert!(placed[1..].iter().all(|&p| p == Placement::Missing));
        assert_eq!(fs::read(dir.path().join(first)).unwrap(), [raw[0]]);
        assert_eq!(fs::read(dir.path().join(second)).unwrap(), b"raced");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn pack_positions_skip_oversized_rows_without_shifting_placements() {
        let kv = MemoryKv::default();
        let dir = tempfile::tempdir().unwrap();
        let mut files = (0..6u8).map(|i| (artifact(&[i]), i)).collect::<Vec<_>>();
        files.sort_by(|((a, _), _), ((b, _), _)| a.cmp(b));
        let (mut entries, bytes): (Vec<_>, Vec<_>) = files.into_iter().unzip();
        entries[2].1.bytes = MAX_BYTES + 1;
        let snapshot = Selection {
            scope: "a/b".into(),
            records: BTreeMap::new(),
            pack_ranges: std::iter::once(1..6).collect(),
            artifacts: crate::snapshot::flat::FlatMap(entries.into()),
        };
        let entries = snapshot.artifacts.entries();
        let packs = plan(&entries[1..]);
        let raw = [bytes[1], bytes[3], bytes[4], bytes[5]];
        kv.put(
            packs[0].key(&snapshot.scope).unwrap().as_bytes(),
            zstd::bulk::compress(&raw, 1).unwrap().into(),
        )
        .unwrap();
        let mut hints = [Hint::Missing; 6];
        hints[3] = Hint::Unused;
        hints[4] = Hint::Present;
        let mut placed = [Placement::Missing; 6];
        restore(
            &snapshot,
            &kv,
            dir.path(),
            &hints,
            &mut placed,
            |_| unreachable!(),
        )
        .unwrap();
        for (i, (name, file)) in entries.iter().enumerate() {
            let path = dir.path().join(name);
            if i == 1 || i == 5 {
                assert!(placed[i] == Placement::Downloaded);
                assert_eq!(Sha256::of(&fs::read(path).unwrap()), file.id().unwrap());
            } else {
                assert!(placed[i] == Placement::Missing);
                assert!(!path.exists());
            }
        }
    }

    #[test]
    fn frame_limit_applies_across_writes_even_with_spare_capacity() {
        let mut frame = Frame {
            bytes: Vec::with_capacity(128),
            limit: 6,
        };
        frame.write_all(b"one").unwrap();
        assert!(frame.write_all(b"four").is_err());
        frame.write_all(b"two").unwrap();
        assert!(frame.write_all(b"!").is_err());
        assert_eq!(frame.bytes, b"onetwo");
    }

    #[test]
    fn a_reader_reuses_storage_but_not_lengths_or_failed_decoder_state() {
        let kv = MemoryKv::default();
        let mut input = Frame::default();
        let mut scratch = Decoder::default();
        let large = (0..=255u8).collect::<Vec<_>>();
        let (a, first) = artifact(&large);
        let (b, last) = artifact(b"x");
        let large_pack = Pack {
            files: vec![(&a, &first), (&b, &last)],
            bytes: first.bytes + last.bytes,
        };
        let small_pack = Pack {
            files: vec![(&b, &last), (&b, &last)],
            bytes: 2,
        };
        assert!(large_pack.frame(&kv, "missing", &mut input).is_none());
        assert_eq!(input.bytes.capacity(), 0);
        let raw = [large.as_slice(), b"x"].concat();
        let put = |data: &[u8]| {
            kv.put(b"key", zstd::bulk::compress(data, 1).unwrap().into())
                .unwrap();
        };
        put(&raw);
        let frame = large_pack.frame(&kv, "key", &mut input).unwrap();
        assert_eq!(large_pack.decode(frame, &mut scratch).unwrap(), raw);
        let capacity = input.bytes.capacity();
        assert!(capacity > zstd::zstd_safe::compress_bound(2));
        // The previous frame fits the allocation but exceeds this pack's bound.
        assert!(small_pack.frame(&kv, "key", &mut input).is_none());
        assert!(input.bytes.is_empty());
        for data in [b"xxx".as_slice(), b"xx", b"x", b"xx"] {
            put(data);
            let frame = small_pack.frame(&kv, "key", &mut input).unwrap();
            let decoded = small_pack.decode(frame, &mut scratch);
            assert_eq!(decoded, (data.len() == 2).then_some(data));
            assert_eq!(scratch.context.is_some(), data.len() == 2);
            assert_eq!(input.bytes.capacity(), capacity);
        }
    }

    #[test]
    fn reused_buffers_keep_concurrent_packs_and_misses_independent() {
        let kv = MemoryKv::default();
        let dir = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        let mut entries = Vec::new();
        for i in 0..260u16 {
            let bytes = i.to_le_bytes().repeat(1 + i as usize);
            let (name, artifact) = artifact(&bytes);
            files.insert(name.clone(), bytes);
            entries.push((name, artifact));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let snapshot = Selection {
            scope: "a/b".into(),
            records: BTreeMap::new(),
            pack_ranges: (0..entries.len()).step_by(2).map(|i| i..i + 2).collect(),
            artifacts: crate::snapshot::flat::FlatMap(entries.into()),
        };
        let mut expected = BTreeSet::new();
        for (i, range) in snapshot.pack_ranges.iter().enumerate() {
            let packs = plan(&snapshot.artifacts.entries()[range.clone()]);
            let pack = &packs[0];
            let mut raw = Vec::new();
            for &(name, _) in &pack.files {
                raw.extend_from_slice(&files[name]);
            }
            match i % 7 {
                0 => continue,
                1 => {
                    raw.pop();
                }
                2 => {
                    raw.push(0);
                }
                3 => {
                    *raw.last_mut().unwrap() ^= 1;
                }
                _ => expected.extend(pack.files.iter().map(|pair| pair.0)),
            }
            kv.put(
                pack.key(&snapshot.scope).unwrap().as_bytes(),
                zstd::bulk::compress(&raw, 1).unwrap().into(),
            )
            .unwrap();
        }
        let hints = vec![Hint::Missing; files.len()];
        let mut placed = vec![Placement::Missing; files.len()];
        restore(
            &snapshot,
            &kv,
            dir.path(),
            &hints,
            &mut placed,
            |_| unreachable!(),
        )
        .unwrap();
        for (name, p) in files.keys().zip(placed) {
            assert_eq!(p == Placement::Downloaded, expected.contains(name.as_str()));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), expected.len());
        for name in expected {
            assert_eq!(fs::read(dir.path().join(name)).unwrap(), files[name]);
        }
    }

    fn initialized(encoders: &Encoders) -> usize {
        let idle = encoders.idle.lock().unwrap();
        assert_eq!(idle.len(), ENCODERS);
        idle.iter().filter(|w| w.compressor.is_some()).count()
    }

    fn compress(encoders: &Encoders, bytes: &[u8]) -> Result<Vec<u8>> {
        encoders.compress(bytes.len(), |raw| {
            raw.copy_from_slice(bytes);
            Ok(())
        })
    }

    #[test]
    fn concurrent_compressions_share_slots_and_keep_independent_frames() {
        let encoders = Encoders::new(ENCODERS);
        let mut slots: Vec<_> = (0..ENCODERS).map(|_| encoders.acquire().unwrap()).collect();
        assert!(encoders.idle.lock().unwrap().is_empty());
        // Returning a slot without a usable context must let another job proceed.
        slots.pop();
        compress(&encoders, b"first").unwrap();
        drop(slots);
        assert_eq!(initialized(&encoders), 1);

        let jobs = [(); storage::WORKERS * 3];
        storage::parallel(&jobs, |i, ()| {
            let raw = vec![i as u8; MAX_BYTES as usize - i];
            let frame = compress(&encoders, &raw)?;
            assert_eq!(frame, zstd::bulk::compress(&raw, ZSTD_LEVEL).unwrap());
            assert_eq!(zstd::bulk::decompress(&frame, raw.len()).unwrap(), raw);
            Ok(())
        })
        .unwrap();
        assert!((1..=ENCODERS).contains(&initialized(&encoders)));
    }

    #[test]
    fn reused_encoder_produces_independent_packs_identical_to_fresh_frames() {
        let encoders = Encoders::new(ENCODERS);
        let raw = b"module".repeat(MAX_BYTES as usize / 6);
        for bytes in [&raw[..], b"", b"short", &raw[..32000], &raw[..]] {
            let frame = compress(&encoders, bytes).unwrap();
            assert_eq!(frame, zstd::bulk::compress(bytes, ZSTD_LEVEL).unwrap());
            assert_eq!(
                zstd::bulk::decompress(&frame, MAX_BYTES as usize).unwrap(),
                bytes
            );
        }
        assert_eq!(initialized(&encoders), 1);
    }

    #[test]
    fn reuse_survives_a_short_read_and_hands_off_incompressible_frames() {
        let encoders = Encoders::new(1);
        let raw = vec![7; MAX_BYTES as usize];
        let first = compress(&encoders, &raw).unwrap();
        let buffers = || {
            let slot = encoders.acquire().unwrap();
            (
                slot.workspace.raw.capacity(),
                slot.workspace.frame.capacity(),
            )
        };
        let capacity = buffers();
        assert!(capacity.0 >= raw.len() && capacity.1 >= raw.len());
        // A truncated member must fail even when the prior pack's bytes
        // are still present at the end of the input buffer.
        let result = encoders.compress(raw.len(), |buf| {
            (&raw[..raw.len() - 1])
                .read_exact(buf)
                .operation("read truncated member")
        });
        assert!(
            matches!(result, Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::UnexpectedEof)
        );
        let short = compress(&encoders, b"new").unwrap();
        assert_eq!(buffers(), capacity);
        assert_eq!(short, zstd::bulk::compress(b"new", ZSTD_LEVEL).unwrap());

        let mut noise = raw.clone();
        blake3::Hasher::new().finalize_xof().fill(&mut noise);
        let owned = compress(&encoders, &noise).unwrap();
        assert_eq!(buffers(), (capacity.0, 0));
        assert_eq!(compress(&encoders, &raw).unwrap(), first);
        assert_eq!(owned, zstd::bulk::compress(&noise, ZSTD_LEVEL).unwrap());
    }

    #[test]
    fn verify_the_complete_frame_before_placing_any_file() {
        let kv = MemoryKv::default();
        let (a, first) = artifact(b"one");
        let (b, last) = artifact(b"two");
        let mut pack = Pack {
            files: vec![(&a, &first), (&b, &last)],
            bytes: 6,
        };
        let key = pack.key("a/b").unwrap();
        let frame = |bytes: &[u8]| zstd::bulk::compress(bytes, 1).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let encoders = Encoders::new(ENCODERS);
        fs::write(dir.path().join(&a), b"one").unwrap();
        fs::write(dir.path().join(&b), b"bad").unwrap();
        assert!(pack.publish(&kv, "a/b", dir.path(), &encoders).is_err());
        assert!(!kv.exists(key.as_bytes()).unwrap());
        assert_eq!(initialized(&encoders), 0);
        fs::write(dir.path().join(&b), b"two").unwrap();
        pack.publish(&kv, "a/b", dir.path(), &encoders).unwrap();
        let retry = Encoders::new(ENCODERS);
        pack.publish(&kv, "a/b", dir.path(), &retry).unwrap();
        assert_eq!(initialized(&retry), 0);
        let mut scratch = Decoder::default();
        let mut input = Frame::default();
        let frame_bytes = pack.frame(&kv, &key, &mut input).unwrap();
        assert_eq!(pack.decode(frame_bytes, &mut scratch).unwrap(), b"onetwo");
        for bad in [
            frame(b"onetw"),
            frame(b"onetwox"),
            frame(b"onebad"),
            [frame(b"onetwo"), frame(b"")].concat(),
            frame(b"onetwo")[..5].to_vec(),
            vec![0; 1024],
        ] {
            kv.put(key.as_bytes(), bad.into()).unwrap();
            assert!(
                pack.frame(&kv, &key, &mut input)
                    .and_then(|f| pack.decode(f, &mut scratch))
                    .is_none()
            );
        }
        pack.files.swap(0, 1);
        assert_ne!(pack.key("a/b").unwrap(), key);
        // The CIDs alone are not enough if a name claims a different Lake hash.
        pack.files = vec![(&b, &first), (&a, &last)];
        assert!(pack.verify(b"onetwo").is_err());
    }
}
