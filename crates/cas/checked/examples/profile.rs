#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the profile benchmark uses the Linux thread CPU clock");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::fs;
    use std::io;
    use std::ops::Range;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use bao_tree::io::outboard::PreOrderMemOutboard;
    use bao_tree::io::sync::{Outboard, ReadAt, encode_ranges_validated};
    use bao_tree::{BaoTree, BlockSize, ChunkNum, ChunkRanges, TreeNode};
    use covalence_cas_checked::file::{self, Limits as FileLimits, Profile as FsProfile};
    use covalence_cas_checked::{Error, Evidence, Legacy, Operation, Provider, Query, Scope, View};
    use covalence_cas_sqlite::SqliteCas;
    use covalence_cas_trait::{Get, Put};
    use covalence_lib_cid::range::verify_iroh;
    use covalence_lib_cid::{Blake3, Cid};
    use covalence_lib_data::Bytes;
    use rustix::time::{ClockId, clock_gettime};

    const MIB: usize = 1024 * 1024;
    const FILE_SIZE: usize = 256 * MIB;
    const RESTORE_READ: usize = 8 * MIB;
    const SMALL_READ: usize = 4096;
    const GROUP: usize = 16 * 1024;
    const TRIALS: usize = 5;
    const RANDOM_READS: usize = 128;

    #[derive(Clone, Copy, Default)]
    struct Reads {
        data_bytes: usize,
        outboard_bytes: usize,
        data_reads: usize,
        outboard_reads: usize,
    }

    struct Data<'a>(&'a [u8], &'a Cell<Reads>);

    impl ReadAt for Data<'_> {
        fn read_at(&self, offset: u64, output: &mut [u8]) -> io::Result<usize> {
            let count = self.0.read_at(offset, output)?;
            let mut reads = self.1.get();
            reads.data_bytes += count;
            reads.data_reads += 1;
            self.1.set(reads);
            Ok(count)
        }
    }

    struct Board<'a>(&'a PreOrderMemOutboard, &'a Cell<Reads>);

    impl Outboard for Board<'_> {
        fn root(&self) -> blake3::Hash {
            self.0.root
        }

        fn tree(&self) -> BaoTree {
            self.0.tree
        }

        fn load(&self, node: TreeNode) -> io::Result<Option<(blake3::Hash, blake3::Hash)>> {
            let pair = self.0.load(node)?;
            if pair.is_some() {
                let mut reads = self.1.get();
                reads.outboard_bytes += 64;
                reads.outboard_reads += 1;
                self.1.set(reads);
            }
            Ok(pair)
        }
    }

    enum Profile {
        Fixed { width: usize, index: Vec<Blake3> },
        Iroh(PreOrderMemOutboard),
    }

    #[derive(Default)]
    struct Sample {
        reads: Cell<Reads>,
        useful: usize,
        proof: usize,
        verify_ns: u64,
        verify_wall_ns: u128,
        changed: usize,
        changed_objects: usize,
        write_bytes: usize,
        update_cpu_ns: u64,
    }

    fn cpu_ns() -> u64 {
        let time = clock_gettime(ClockId::ThreadCPUTime);
        time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
    }

    fn timed<T>(sample: &mut Sample, verify: impl FnOnce() -> T) -> T {
        let wall = Instant::now();
        let start = cpu_ns();
        let value = verify();
        sample.verify_ns += cpu_ns() - start;
        sample.verify_wall_ns += wall.elapsed().as_nanos();
        value
    }

    fn random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn profile_name(profile: &Profile) -> &'static str {
        match profile {
            Profile::Fixed { width: MIB, .. } => "fixed-1MiB",
            Profile::Fixed { .. } => "fixed-64KiB",
            Profile::Iroh(_) => "iroh-16KiB",
        }
    }

    fn fixed(payload: &[u8], width: usize) -> Profile {
        Profile::Fixed {
            width,
            index: payload.chunks(width).map(Blake3::of).collect(),
        }
    }

    fn read(
        profile: &Profile,
        payload: &[u8],
        key: Blake3,
        interval: Range<usize>,
        sample: &mut Sample,
    ) -> Vec<u8> {
        sample.useful += interval.len();
        match profile {
            Profile::Fixed { width, index } => {
                let mut out = Vec::with_capacity(interval.len());
                let first = interval.start / width;
                let stop = interval.end.div_ceil(*width);
                for (relative, expected) in index[first..stop].iter().enumerate() {
                    let leaf = first + relative;
                    let start = leaf * width;
                    let end = (start + width).min(payload.len());
                    let bytes = &payload[start..end];
                    let mut reads = sample.reads.get();
                    reads.data_bytes += bytes.len();
                    reads.data_reads += 1;
                    sample.reads.set(reads);
                    let actual = timed(sample, || Blake3::of(bytes));
                    assert_eq!(&actual, expected);
                    out.extend_from_slice(
                        &payload[start.max(interval.start)..end.min(interval.end)],
                    );
                }
                out
            }
            Profile::Iroh(outboard) => {
                let len = payload.len() as u64;
                let wanted = interval.start as u64..interval.end as u64;
                let mut chunks = ChunkRanges::from(
                    ChunkNum(wanted.start / 1024)..ChunkNum(wanted.end.div_ceil(1024)),
                );
                chunks |= ChunkRanges::from(ChunkNum((len - 1) / 1024)..);
                let mut proof = Vec::new();
                encode_ranges_validated(
                    Data(payload, &sample.reads),
                    Board(outboard, &sample.reads),
                    &chunks,
                    &mut proof,
                )
                .unwrap();
                sample.proof += 8 + proof.len();
                let checked = timed(sample, || {
                    verify_iroh(key, len, wanted, &proof, RESTORE_READ * 3).unwrap()
                });
                checked.bytes().to_vec()
            }
        }
    }

    fn restore(profile: &Profile, payload: &[u8], key: Blake3, sample: &mut Sample) -> Vec<u8> {
        let mut restored = Vec::with_capacity(payload.len());
        for offset in (0..payload.len()).step_by(RESTORE_READ) {
            restored.extend(read(
                profile,
                payload,
                key,
                offset..(offset + RESTORE_READ).min(payload.len()),
                sample,
            ));
        }
        assert_eq!(timed(sample, || Blake3::of(&restored)), key);
        restored
    }

    fn edit(profile: &Profile, payload: &[u8], key: Blake3, position: usize, sample: &mut Sample) {
        let original = restore(profile, payload, key, sample);
        let inserted = [127; SMALL_READ];
        let mut edited = Vec::with_capacity(original.len() + inserted.len());
        edited.extend_from_slice(&original[..position]);
        edited.extend_from_slice(&inserted);
        edited.extend_from_slice(&original[position..]);
        let start = cpu_ns();
        match profile {
            Profile::Fixed { width, index } => {
                let old = index.iter().copied().collect::<HashSet<_>>();
                let new = edited
                    .chunks(*width)
                    .map(|bytes| (bytes.len(), Blake3::of(bytes)))
                    .collect::<Vec<_>>();
                sample.changed = new.iter().filter(|(_, key)| !old.contains(key)).count();
                sample.changed_objects = sample.changed;
                sample.write_bytes = new
                    .iter()
                    .filter(|(_, key)| !old.contains(key))
                    .map(|(len, _)| *len)
                    .sum();
            }
            Profile::Iroh(_) => {
                let old = original
                    .chunks(GROUP)
                    .map(Blake3::of)
                    .collect::<HashSet<_>>();
                sample.changed = edited
                    .chunks(GROUP)
                    .filter(|bytes| !old.contains(&Blake3::of(bytes)))
                    .count();
                let rebuilt = PreOrderMemOutboard::create(&edited, BlockSize::from_chunk_log(4));
                assert_eq!(rebuilt.root, blake3::hash(&edited));
                sample.changed_objects = 1;
                sample.write_bytes = edited.len() + rebuilt.data.len();
            }
        }
        sample.update_cpu_ns = cpu_ns() - start;
        sample.useful = inserted.len();
    }

    fn emit(trial: usize, profile: &str, operation: &str, sample: Sample, wall: u128) {
        let reads = sample.reads.get();
        println!(
            "{trial},{},{operation},{},{},{},{},{},{},{},{},{},{},{},{},{wall}",
            profile,
            sample.useful,
            reads.data_bytes,
            reads.outboard_bytes,
            reads.data_reads,
            reads.outboard_reads,
            sample.proof,
            sample.verify_ns,
            sample.verify_wall_ns,
            sample.changed,
            sample.changed_objects,
            sample.write_bytes,
            sample.update_cpu_ns
        );
        if operation == "restore-32x8MiB" && profile != "sqlite-flat-baseline-rchar" {
            assert!(
                reads.data_bytes + reads.outboard_bytes <= 320 * MIB,
                "backing read ceiling exceeded"
            );
        }
    }

    fn rchar() -> usize {
        fs::read_to_string("/proc/self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }

    fn sqlite_regression(file: Bytes, key: Blake3) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profile.db");
        assert_eq!(
            Put::<Blake3>::put(&SqliteCas::open(&path).unwrap(), file).unwrap(),
            key
        );
        for trial in 0..TRIALS {
            let db = SqliteCas::open(&path).unwrap();
            let start = Instant::now();
            let mut sample = Sample::default();
            let mut restored = Vec::with_capacity(FILE_SIZE);
            let before = rchar();
            for offset in (0..FILE_SIZE).step_by(RESTORE_READ) {
                let range = db
                    .get_range_unchecked(&key, offset as u64, RESTORE_READ as u64)
                    .unwrap()
                    .unwrap();
                restored.extend_from_slice(&range);
            }
            let read_bytes = rchar() - before;
            assert_eq!(restored.len(), FILE_SIZE);
            assert_eq!(timed(&mut sample, || Blake3::of(&restored)), key);
            sample.useful = restored.len();
            sample.reads.set(Reads {
                data_bytes: read_bytes,
                data_reads: FILE_SIZE / RESTORE_READ,
                ..Reads::default()
            });
            emit(
                trial,
                "sqlite-flat-baseline-rchar",
                "restore-32x8MiB",
                sample,
                start.elapsed().as_nanos(),
            );
        }
    }

    fn sqlite_chunks(file: &Bytes, key: Blake3, width: usize) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profile.db");
        let leaves = {
            let db = SqliteCas::open(&path).unwrap();
            (0..file.len())
                .step_by(width)
                .map(|offset| {
                    Cid::from(Put::<Blake3>::put(&db, file.slice(offset..offset + width)).unwrap())
                })
                .collect::<Vec<Cid>>()
        };
        let name = if width == MIB {
            "sqlite-checked-1MiB-rchar"
        } else {
            "sqlite-checked-64KiB-rchar"
        };
        for trial in 0..TRIALS {
            let view = View::new(
                Scope::new(
                    "benchmark".into(),
                    "local".into(),
                    "fixture".into(),
                    1,
                    Instant::now() + Duration::from_secs(60),
                ),
                Arc::new(|_: &Scope, _: Operation, _: &Cid| Ok(())),
                Arc::new(Legacy::local(Arc::new(SqliteCas::open(&path).unwrap()))),
            );
            let start = Instant::now();
            let mut sample = Sample::default();
            let mut restored = Vec::with_capacity(FILE_SIZE);
            let before = rchar();
            for window in leaves.chunks(RESTORE_READ / width) {
                let facts = view.get_many(window, window.len(), RESTORE_READ).unwrap();
                for fact in facts {
                    restored.extend_from_slice(fact.unwrap().bytes());
                }
            }
            let read_bytes = rchar() - before;
            assert_eq!(restored.len(), FILE_SIZE);
            assert_eq!(timed(&mut sample, || Blake3::of(&restored)), key);
            sample.useful = restored.len();
            sample.reads.set(Reads {
                data_bytes: read_bytes,
                data_reads: leaves.len(),
                ..Reads::default()
            });
            emit(
                trial,
                name,
                "restore-32x8MiB",
                sample,
                start.elapsed().as_nanos(),
            );
        }
    }

    struct Counted {
        inner: Legacy,
        requests: AtomicUsize,
    }

    impl Provider for Counted {
        fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
            self.requests.fetch_add(1, Ordering::Relaxed);
            self.inner.read(query)
        }
    }

    fn sqlite_profile(payload: &[u8], key: Blake3, chunk_bits: u8) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profile.db");
        let profile = FsProfile::new(chunk_bits, 10).unwrap();
        let fs = {
            let db = SqliteCas::open(&path).unwrap();
            covalence_cas_vfs::file::store(&db, profile, payload).unwrap()
        };
        let limits = FileLimits {
            blocks: RESTORE_READ / (1 << chunk_bits) + 16,
            backing_bytes: RESTORE_READ + 2 * MIB,
            block_bytes: MIB,
            file_bytes: RESTORE_READ as u64,
        };
        let name = if chunk_bits == 20 {
            "sqlite-profile-1MiB-rchar"
        } else {
            "sqlite-profile-64KiB-rchar"
        };
        let mut state = 0x314e_ca75_dafe_2181;
        for trial in 0..TRIALS {
            for (operation, intervals) in [
                (
                    "random-4KiB",
                    (0..RANDOM_READS)
                        .map(|_| {
                            let offset = random(&mut state) as usize % (FILE_SIZE - SMALL_READ + 1);
                            offset..offset + SMALL_READ
                        })
                        .collect::<Vec<_>>(),
                ),
                (
                    "restore-32x8MiB",
                    (0..FILE_SIZE)
                        .step_by(RESTORE_READ)
                        .map(|offset| offset..offset + RESTORE_READ)
                        .collect(),
                ),
            ] {
                let provider = Arc::new(Counted {
                    inner: Legacy::local(Arc::new(SqliteCas::open(&path).unwrap())),
                    requests: AtomicUsize::new(0),
                });
                let view = View::new(
                    Scope::new(
                        "benchmark".into(),
                        "local".into(),
                        "fixture".into(),
                        1,
                        Instant::now() + Duration::from_secs(60),
                    ),
                    Arc::new(|_: &Scope, _: Operation, _: &Cid| Ok(())),
                    provider.clone(),
                );
                let start = Instant::now();
                let mut sample = Sample::default();
                let mut restored = blake3::Hasher::new();
                let before = rchar();
                for interval in intervals {
                    let bytes = timed(&mut sample, || {
                        file::read(
                            &view,
                            profile,
                            fs,
                            interval.start as u64,
                            interval.len() as u64,
                            limits,
                        )
                        .unwrap()
                    });
                    sample.useful += bytes.len();
                    if operation == "restore-32x8MiB" {
                        restored.update(&bytes);
                    } else {
                        assert_eq!(bytes.as_ref(), &payload[interval]);
                    }
                }
                let read_bytes = rchar() - before;
                if operation == "restore-32x8MiB" {
                    assert_eq!(sample.useful, FILE_SIZE);
                    assert_eq!(restored.finalize().as_bytes(), key.digest());
                }
                sample.reads.set(Reads {
                    data_bytes: read_bytes,
                    data_reads: provider.requests.load(Ordering::Relaxed),
                    ..Reads::default()
                });
                emit(trial, name, operation, sample, start.elapsed().as_nanos());
            }
        }
    }

    pub(super) fn run() {
        let mut state = 0xfedc_ba98_7654_3210;
        let mut file = Vec::with_capacity(FILE_SIZE);
        for _ in 0..FILE_SIZE / 8 {
            file.extend(random(&mut state).to_le_bytes());
        }
        let key = Blake3::of(&file);
        eprintln!(
            "fixture={key} bytes={FILE_SIZE} trials={TRIALS} random_reads={RANDOM_READS} cache=object-cold/RAM-resident"
        );
        println!(
            "trial,profile,operation,useful_bytes,backing_data_bytes,backing_outboard_bytes,backing_data_reads,backing_outboard_reads,proof_wire_bytes,verify_cpu_ns,verify_wall_ns,changed_chunks,changed_payload_objects,rewritten_data_and_outboard_bytes,update_cpu_ns,wall_ns"
        );
        if std::env::args()
            .skip(1)
            .any(|arg| arg == "--profile-sqlite")
        {
            sqlite_profile(&file, key, 20);
            sqlite_profile(&file, key, 16);
            return;
        }
        let profiles = [
            fixed(&file, MIB),
            fixed(&file, 64 * 1024),
            Profile::Iroh(PreOrderMemOutboard::create(
                &file,
                BlockSize::from_chunk_log(4),
            )),
        ];
        for trial in 0..TRIALS {
            let intervals = (0..RANDOM_READS)
                .map(|_| {
                    let offset = random(&mut state) as usize % (FILE_SIZE - SMALL_READ + 1);
                    offset..offset + SMALL_READ
                })
                .collect::<Vec<_>>();
            for index in 0..profiles.len() {
                let profile = &profiles[(trial + index) % profiles.len()];
                for operation in [
                    "random-4KiB",
                    "restore-32x8MiB",
                    "insert-front",
                    "insert-end",
                ] {
                    let start = Instant::now();
                    let mut sample = Sample::default();
                    match operation {
                        "random-4KiB" => {
                            for interval in &intervals {
                                let output =
                                    read(profile, &file, key, interval.clone(), &mut sample);
                                assert_eq!(output, file[interval.clone()]);
                            }
                        }
                        "restore-32x8MiB" => {
                            restore(profile, &file, key, &mut sample);
                        }
                        "insert-front" => edit(profile, &file, key, 17, &mut sample),
                        _ => edit(profile, &file, key, FILE_SIZE - 17, &mut sample),
                    }
                    emit(
                        trial,
                        profile_name(profile),
                        operation,
                        sample,
                        start.elapsed().as_nanos(),
                    );
                }
            }
        }
        let file = Bytes::from(file);
        sqlite_regression(file.clone(), key);
        sqlite_chunks(&file, key, MIB);
        sqlite_chunks(&file, key, 64 * 1024);
    }
}
