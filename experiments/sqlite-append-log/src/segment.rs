//! Retained log with a disposable in-memory index. Local experiment only.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, mpsc},
    thread::{self, JoinHandle},
    time::Instant,
};

use covalence_lib_cid::{Blake3, Fact};
use covalence_lib_data::Bytes;

const MAGIC: &[u8; 8] = b"COVAL0\x02\0";
const HEADER: usize = 48;
const FOOTER: usize = 32;
const RECORD: usize = 36;
const ALIGN: usize = 4096;
const MAX_BYTES: usize = 4 << 20;
const MAX_KEYS: usize = 128;
const QUEUE: usize = 256;
const COMMIT_MAGIC: &[u8; 8] = b"COVEND\x02\0";
const COMMIT_SIZE: usize = 48 + FOOTER;

#[derive(Clone, Copy)]
struct Location {
    offset: u64,
    len: usize,
}

type Index = HashMap<[u8; 32], Location>;
type Block = ([u8; 32], Bytes);
type Reply = Result<WriteTiming, Arc<io::Error>>;

pub(super) struct WriteTiming {
    pub(super) wait_ns: u128,
    // Reported exactly once per group, on the leader; zero is never synthesized.
    pub(super) sync_ns: Option<u128>,
}

struct Request {
    blocks: Vec<Block>,
    bytes: usize,
    queued: Instant,
    reply: mpsc::Sender<Reply>,
}

struct DataIo {
    sync: fn(&File) -> io::Result<()>,
    truncate: fn(&File, u64) -> io::Result<()>,
}

const DATA_IO: DataIo = DataIo {
    sync: File::sync_all,
    truncate: File::set_len,
};

#[derive(Clone, Copy, Default)]
struct Boundary {
    end: u64,
    tip: [u8; FOOTER],
}

struct CommitFile {
    path: PathBuf,
    next: PathBuf,
    parent: File,
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

impl CommitFile {
    fn new(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: with_suffix(path, ".append-commit"),
            next: with_suffix(path, ".append-commit.tmp"),
            parent: File::open(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?,
        })
    }

    fn read(&self, data: &File) -> io::Result<Boundary> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if data.metadata()?.len() != 0 {
                    return Err(invalid("nonempty log has no append-log commit file"));
                }
                // A new log may never have a data frame without a durable zero boundary.
                data.sync_all()?;
                let empty = Boundary::default();
                self.replace(empty)?;
                return Ok(empty);
            }
            Err(err) => return Err(err),
        };
        let mut record = [0; COMMIT_SIZE];
        if file.metadata()?.len() != COMMIT_SIZE as u64 {
            return Err(invalid("invalid append-log commit file size"));
        }
        file.read_exact(&mut record)?;
        if &record[..8] != COMMIT_MAGIC || Blake3::of(&record[..48]).digest() != &record[48..] {
            return Err(invalid("invalid append-log commit file"));
        }
        Ok(Boundary {
            end: u64::from_le_bytes(record[8..16].try_into().unwrap()),
            tip: record[16..48].try_into().unwrap(),
        })
    }

    fn replace(&self, boundary: Boundary) -> io::Result<()> {
        let mut record = [0; COMMIT_SIZE];
        record[..8].copy_from_slice(COMMIT_MAGIC);
        record[8..16].copy_from_slice(&boundary.end.to_le_bytes());
        record[16..48].copy_from_slice(&boundary.tip);
        let sum = Blake3::of(&record[..48]);
        record[48..].copy_from_slice(sum.digest());
        // Only the locked writer touches this path. A leftover temporary file
        // is never consulted at open, even if it is complete or longer.
        let mut next = File::create(&self.next)?;
        next.write_all(&record)?;
        next.sync_all()?;
        fs::rename(&self.next, &self.path)
    }

    fn sync_parent(&self) -> io::Result<()> {
        self.parent.sync_all()
    }
}

pub(super) struct Segment {
    file: File,
    index: Arc<RwLock<Index>>,
    writer: Option<(mpsc::SyncSender<Request>, JoinHandle<()>)>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn load(file: &File, location: Location) -> io::Result<Bytes> {
    let mut buf = vec![0; location.len];
    file.read_exact_at(&mut buf, location.offset)?;
    Ok(buf.into())
}

fn frame_size(body: usize) -> usize {
    (HEADER + body + FOOTER).next_multiple_of(ALIGN)
}

fn frame_body(header: &[u8; HEADER], tip: &[u8; FOOTER]) -> io::Result<usize> {
    let body = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let inverse = u32::from_le_bytes(header[12..16].try_into().unwrap());
    if &header[..8] != MAGIC || body != !inverse {
        return Err(invalid("invalid group header"));
    }
    let body = body as usize;
    if !(RECORD..=MAX_BYTES + MAX_KEYS * RECORD).contains(&body) {
        return Err(invalid("invalid group size"));
    }
    if &header[16..] != tip {
        return Err(invalid("broken group checksum chain"));
    }
    Ok(body)
}

// Can the remaining body be filled by records within the writer's limits?
// If this is the last record, its length is fixed. Otherwise a later payload
// can take any spare bytes. Each additional header takes another RECORD bytes.
fn length_fits(body: usize, slots: usize, budget: usize, low: &[u8]) -> bool {
    if slots == 0 || body < RECORD {
        return false;
    }
    let last = body - RECORD;
    if last <= budget && (last as u32).to_le_bytes().starts_with(low) {
        return true;
    }
    let headers = body.saturating_sub(budget).div_ceil(RECORD).max(2);
    let mut word = [0; 4];
    word[..low.len()].copy_from_slice(low);
    headers <= slots
        && body
            .checked_sub(headers * RECORD)
            .is_some_and(|room| u32::from_le_bytes(word) as usize <= room)
}

// The same checks apply to a committed frame and to the bytes on disk after
// the commit boundary. Return new locations separately: an uncommitted frame
// never contributes entries, even when the whole frame is on disk.
fn read_frame_prefix(
    file: &File,
    cursor: u64,
    body: usize,
    bytes: usize,
    frame: &mut Vec<u8>,
    retained: &Index,
) -> io::Result<Index> {
    frame.resize(bytes, 0);
    file.read_exact_at(frame, cursor)?;
    let mut records = Index::new();
    let mut budget = MAX_BYTES;
    let mut pos = HEADER;
    let end = HEADER + body;
    while pos < end {
        let present = &frame[pos..bytes.min(end)];
        let low = &present[..present.len().min(4)];
        if !length_fits(end - pos, MAX_KEYS - records.len(), budget, low) {
            return Err(invalid("record length cannot fit group"));
        }
        let Ok(word) = low.try_into() else { break };
        let len = u32::from_le_bytes(word) as usize;
        if present.len() < RECORD {
            if len == 0 && !Blake3::of(b"").digest().starts_with(&present[4..]) {
                return Err(invalid("invalid empty record digest"));
            }
            break;
        }
        let digest: [u8; 32] = present[4..RECORD].try_into().unwrap();
        if retained.contains_key(&digest) || records.contains_key(&digest) {
            return Err(invalid("duplicate record in retained log"));
        }
        pos += RECORD;
        if bytes - pos < len {
            break;
        }
        if Blake3::of(&frame[pos..pos + len]).digest() != &digest {
            return Err(invalid("invalid record payload"));
        }
        records.insert(
            digest,
            Location {
                offset: cursor + pos as u64,
                len,
            },
        );
        budget -= len;
        pos += len;
    }
    let footer = frame_size(body) - FOOTER;
    if bytes > end && frame[end..bytes.min(footer)].iter().any(|&b| b != 0) {
        return Err(invalid("invalid group padding"));
    }
    if bytes > footer
        && !Blake3::of(&frame[..footer])
            .digest()
            .starts_with(&frame[footer..])
    {
        return Err(invalid("group checksum mismatch"));
    }
    Ok(records)
}

fn rebuild(file: &File, boundary: Boundary) -> io::Result<Index> {
    let size = file.metadata()?.len();
    if boundary.end > size || !boundary.end.is_multiple_of(ALIGN as u64) {
        return Err(invalid("invalid committed log length"));
    }
    let mut cursor = 0;
    let mut tip = [0; FOOTER];
    let mut index = Index::new();
    let mut frame = Vec::new();
    let mut header = [0; HEADER];
    while cursor < boundary.end {
        file.read_exact_at(&mut header, cursor)?;
        let body = frame_body(&header, &tip)?;
        let total = frame_size(body);
        if boundary.end - cursor < total as u64 {
            return Err(invalid("group crosses committed log boundary"));
        }
        let records = read_frame_prefix(file, cursor, body, total, &mut frame, &index)?;
        index.extend(records);
        tip.copy_from_slice(&frame[total - FOOTER..]);
        cursor += total as u64;
    }
    if tip != boundary.tip {
        return Err(invalid("group checksum chain does not match commit file"));
    }
    // At most one append can be in flight. A valid commit file and chain,
    // not a length from the damaged tail, prove the suffix was not committed.
    let tail = size - boundary.end;
    if tail != 0 {
        // A sub-header fragment is torn regardless of its bytes. Otherwise
        // validate everything already on disk before changing either file.
        if tail >= HEADER as u64 {
            file.read_exact_at(&mut header, boundary.end)?;
            let body = frame_body(&header, &tip)?;
            let total = frame_size(body) as u64;
            if tail > total {
                return Err(invalid("uncommitted suffix exceeds one group"));
            }
            read_frame_prefix(file, boundary.end, body, tail as usize, &mut frame, &index)?;
        }
        file.set_len(boundary.end)?;
        file.sync_all()?;
    }
    Ok(index)
}

impl Segment {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_io(path, DATA_IO)
    }

    fn open_with_io(path: &Path, data_io: DataIo) -> io::Result<Self> {
        // The caller owns the directory; it must not replace or write the inode
        // behind a live handle. Cooperating processes lock before inspecting it.
        let commit = CommitFile::new(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(io::Error::from)?;
        let boundary = commit.read(&file)?;
        // Establish the visible rename before using it, including if the last
        // process stopped just after rename. Never sync a rejected data frame.
        commit.sync_parent()?;
        let index = rebuild(&file, boundary)?;
        let index = Arc::new(RwLock::new(index));
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let live_index = Arc::clone(&index);
        let writer = Writer {
            file: file.try_clone()?,
            data_io,
            commit,
            boundary,
            poisoned: false,
        };
        let worker = thread::Builder::new()
            .name("append-log-writer".into())
            .spawn(move || {
                write_loop(writer, &live_index, rx);
            })?;
        Ok(Self {
            file,
            index,
            writer: Some((tx, worker)),
        })
    }

    pub(super) fn put(&self, blocks: &[Bytes]) -> anyhow::Result<(Vec<Blake3>, WriteTiming)> {
        let mut bytes = 0;
        anyhow::ensure!(!blocks.is_empty() && blocks.len() <= MAX_KEYS);
        for block in blocks {
            anyhow::ensure!(block.len() <= MAX_BYTES - bytes, "group exceeds 4 MiB");
            bytes += block.len();
        }
        let keys: Vec<_> = blocks.iter().map(|b| Blake3::of(b)).collect();
        let blocks = keys
            .iter()
            .zip(blocks)
            .map(|(k, b)| (*k.digest(), b.clone()))
            .collect();
        let (reply, result) = mpsc::channel();
        self.writer.as_ref().unwrap().0.send(Request {
            blocks,
            bytes,
            queued: Instant::now(),
            reply,
        })?;
        Ok((keys, result.recv()??))
    }

    pub(super) fn get(&self, key: Blake3) -> anyhow::Result<Option<Bytes>> {
        let location = self.index.read().unwrap().get(key.digest()).copied();
        location
            .map(|loc| {
                let checked = Fact::new(key, load(&self.file, loc)?)?;
                Ok(checked.bytes().clone())
            })
            .transpose()
    }

    pub(super) fn get_many(&self, keys: &[Blake3]) -> anyhow::Result<Vec<Option<Bytes>>> {
        let locations: Vec<_> = {
            let index = self.index.read().unwrap();
            keys.iter()
                .map(|key| index.get(key.digest()).copied())
                .collect()
        };
        keys.iter()
            .zip(locations)
            .map(|(&key, loc)| {
                loc.map(|loc| {
                    let checked = Fact::new(key, load(&self.file, loc)?)?;
                    Ok(checked.bytes().clone())
                })
                .transpose()
            })
            .collect()
    }

    pub(super) fn missing(&self, keys: &[Blake3]) -> Vec<Blake3> {
        let index = self.index.read().unwrap();
        keys.iter()
            .filter(|k| !index.contains_key(k.digest()))
            .copied()
            .collect()
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        let (sender, worker) = self.writer.take().unwrap();
        drop(sender);
        let _ = worker.join();
        // Both descriptors share the lock; releasing the worker first ensures
        // no writes are possible once another process can acquire it.
    }
}

struct Writer {
    file: File,
    data_io: DataIo,
    commit: CommitFile,
    boundary: Boundary,
    poisoned: bool,
}

fn write_loop(mut writer: Writer, index: &RwLock<Index>, rx: mpsc::Receiver<Request>) {
    let mut carry: Option<Request> = None;
    let mut frame = Vec::new();
    let mut group = Vec::with_capacity(MAX_KEYS);
    while let Some(first) = carry.take().or_else(|| rx.recv().ok()) {
        let mut bytes = first.bytes;
        let mut keys = first.blocks.len();
        group.push(first);
        while let Ok(next) = rx.try_recv() {
            if bytes + next.bytes > MAX_BYTES || keys + next.blocks.len() > MAX_KEYS {
                carry = Some(next);
                break;
            }
            bytes += next.bytes;
            keys += next.blocks.len();
            group.push(next);
        }
        let started = Instant::now();
        let result = if writer.poisoned {
            Err(io::Error::other(
                "writer requires reopen after an I/O failure",
            ))
        } else {
            writer.append(index, &group, &mut frame)
        }
        .map_err(Arc::new);
        for (i, request) in group.drain(..).enumerate() {
            let _ = request.reply.send(
                result
                    .as_ref()
                    .map(|&sync_ns| WriteTiming {
                        wait_ns: (started - request.queued).as_nanos(),
                        sync_ns: if i == 0 { sync_ns } else { None },
                    })
                    .map_err(Arc::clone),
            );
        }
    }
}

impl Writer {
    fn append(
        &mut self,
        index: &RwLock<Index>,
        group: &[Request],
        frame: &mut Vec<u8>,
    ) -> io::Result<Option<u128>> {
        let cursor = self.boundary.end;
        let mut new = Index::new();
        frame.clear();
        frame.resize(HEADER, 0);
        {
            let index = index.read().unwrap();
            for (digest, bytes) in group.iter().flat_map(|r| &r.blocks) {
                if let Some(loc) = index.get(digest) {
                    if load(&self.file, *loc)? != *bytes {
                        return Err(invalid("stored bytes conflict with input CID"));
                    }
                } else if let Some(loc) = new.get(digest) {
                    let start = (loc.offset - cursor) as usize;
                    if frame[start..start + loc.len] != bytes[..] {
                        return Err(invalid("group contains conflicting bytes for one CID"));
                    }
                } else {
                    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    frame.extend_from_slice(digest);
                    new.insert(
                        *digest,
                        Location {
                            offset: cursor + frame.len() as u64,
                            len: bytes.len(),
                        },
                    );
                    frame.extend_from_slice(bytes);
                }
            }
        }
        if new.is_empty() {
            return Ok(None);
        }
        let body = (frame.len() - HEADER) as u32;
        frame[..8].copy_from_slice(MAGIC);
        frame[8..12].copy_from_slice(&body.to_le_bytes());
        frame[12..16].copy_from_slice(&(!body).to_le_bytes());
        frame[16..HEADER].copy_from_slice(&self.boundary.tip);
        frame.resize(frame_size(body as usize) - FOOTER, 0);
        let tip = *Blake3::of(&*frame).digest();
        frame.extend_from_slice(&tip);
        let next = Boundary {
            end: cursor + frame.len() as u64,
            tip,
        };
        let sync_ns = self
            .commit_group(frame, next)
            .inspect_err(|_| self.poisoned = true)?;
        self.boundary = next;
        index.write().unwrap().extend(new);
        Ok(Some(sync_ns))
    }

    fn commit_group(&mut self, frame: &[u8], next: Boundary) -> io::Result<u128> {
        let end = self.boundary.end;
        let written = self
            .file
            .seek(SeekFrom::Start(end))
            .and_then(|_| self.file.write_all(frame));
        let start = Instant::now();
        if let Err(err) = written.and_then(|()| (self.data_io.sync)(&self.file)) {
            // Roll back the length if possible, without re-syncing the failed fd.
            // The old durable boundary, not this truncation, excludes the frame.
            let _ = (self.data_io.truncate)(&self.file, end);
            return Err(err);
        }
        let sync_ns = start.elapsed().as_nanos();
        self.commit.replace(next)?;
        self.commit.sync_parent().map_err(|err| {
            // The rename is already visible. Do not roll back data that it names.
            io::Error::other(format!(
                "commit outcome unknown after replacing the append-log commit file: {err}"
            ))
        })?;
        Ok(sync_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_sync_and_rollback_leave_failed_put_absent_after_reopen() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SYNCS: AtomicUsize = AtomicUsize::new(0);
        static TRUNCATES: AtomicUsize = AtomicUsize::new(0);
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("cas");
        let (kept, _) = Segment::open(&path)?.put(&["kept".into()])?;
        let prefix = file_len(&path)?;
        let failed = Blake3::of(b"failed");
        let store = Segment::open_with_io(
            &path,
            DataIo {
                sync: |_| {
                    SYNCS.fetch_add(1, Ordering::Relaxed);
                    Err(io::Error::other("injected data sync failure"))
                },
                truncate: |_, _| {
                    TRUNCATES.fetch_add(1, Ordering::Relaxed);
                    Err(io::Error::other("injected rollback failure"))
                },
            },
        )?;
        let error = store.put(&["failed".into()]).err().unwrap();
        assert!(error.to_string().contains("injected data sync failure"));
        assert!(store.put(&["refused".into()]).is_err());
        assert_eq!(SYNCS.load(Ordering::Relaxed), 1);
        assert_eq!(TRUNCATES.load(Ordering::Relaxed), 1);
        assert!(
            file_len(&path)? > prefix,
            "complete failed frame remains on disk"
        );
        assert_eq!(store.get(failed)?, None);
        assert_eq!(store.get(kept[0])?.as_deref(), Some(&b"kept"[..]));
        drop(store);

        let reopened = Segment::open(&path)?;
        assert_eq!(reopened.get(failed)?, None);
        assert_eq!(reopened.missing(&[failed]), vec![failed]);
        assert_eq!(reopened.get(kept[0])?.as_deref(), Some(&b"kept"[..]));
        reopened.put(&["after reopen".into()])?;
        Ok(())
    }

    #[test]
    fn misplaced_page_does_not_truncate_acknowledged_suffix() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("cas");
        let store = Segment::open(&path)?;
        store.put(&["first".into()])?;
        store.put(&["middle".into()])?;
        store.put(&["last".into()])?;
        drop(store);

        for len in [ALIGN * 8, 1] {
            let donor = tmp.path().join(format!("donor-{len}"));
            Segment::open(&donor)?.put(&[vec![1; len].into()])?;
            let mut page = vec![0; ALIGN];
            File::open(&donor)?.read_exact_at(&mut page, 0)?;
            OpenOptions::new()
                .write(true)
                .open(&path)?
                .write_all_at(&page, ALIGN as u64)?;
            let damaged = fs::read(&path)?;
            assert_eq!(damaged.len(), 3 * ALIGN);

            let error = Segment::open(&path)
                .err()
                .expect("must not open a corrupt log");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&path)?, damaged);
        }
        Ok(())
    }

    fn fixture(path: &Path, layout: &str) -> anyhow::Result<(Vec<Blake3>, u64, u64, Vec<u8>)> {
        let store = Segment::open(path)?;
        let (mut keys, _) = store.put(&["kept".into()])?;
        let prefix = file_len(path)?;
        let prefix_commit = fs::read(with_suffix(path, ".append-commit"))?;
        let blocks: Vec<Bytes> = match layout {
            "multi" => vec![vec![1; 8192].into(), "last".into()],
            "single" => vec![vec![1; 32].into()],
            "empty" => vec![Bytes::new()],
            _ => anyhow::bail!("unknown layout: {layout}"),
        };
        let (later, _) = store.put(&blocks)?;
        keys.extend(later);
        Ok((keys, prefix, file_len(path)?, prefix_commit))
    }

    fn file_len(path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.len())
    }

    #[test]
    fn truncated_group_is_not_visible_and_repair_preserves_prefix() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let cut = tmp.path().join("cut");
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../../prototypes/cas-provider-laws/vectors/append-log.json"
        ))?;
        for case in cases {
            let good_dir = tempfile::tempdir_in(tmp.path())?;
            let good = good_dir.path().join("good");
            let (mut keys, prefix, end, prefix_commit) =
                fixture(&good, case["layout"].as_str().unwrap())?;
            let length = prefix + case["bytes"].as_u64().unwrap();
            if length > end {
                keys.extend(Segment::open(&good)?.put(&["next group".into()])?.0);
            }
            // The frame is not committed until the boundary advances, even
            // when all its bytes made it to disk before the process stopped.
            fs::write(with_suffix(&cut, ".append-commit"), &prefix_commit)?;
            let mut image = fs::read(&good)?;
            let group = &mut image[prefix as usize..end as usize];
            let footer = group.len() - FOOTER;
            match case["damage"].as_str() {
                None => (),
                Some("header") => group[8..16].fill(0xff),
                Some("magic") => group[..8].copy_from_slice(b"BADMAGIC"),
                Some("chain") => group[16] ^= 1,
                Some("length") => {
                    group[HEADER..HEADER + 4].fill(0xff);
                    group[HEADER + 4..HEADER + RECORD].fill(0);
                }
                Some("remainder") => group[HEADER] = 31,
                Some("payload") => group[HEADER + RECORD] ^= 1,
                Some("secondPayload") => group[HEADER + RECORD * 2 + 8192] ^= 1,
                Some("duplicate") => {
                    group[HEADER + 4..HEADER + RECORD].copy_from_slice(keys[0].digest())
                }
                Some("emptyDigest") => group[HEADER + 4] ^= 1,
                Some("padding") => group[HEADER + RECORD + 32] ^= 1,
                Some("footer") => group[footer] ^= 1,
                Some(damage) => anyhow::bail!("unknown damage: {damage}"),
            }
            let image = &image[..length as usize];
            fs::write(&cut, image)?;
            if case["reject"] == true {
                let error = Segment::open(&cut)
                    .err()
                    .unwrap_or_else(|| panic!("must refuse {case}"));
                assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{case}");
                assert_eq!(fs::read(&cut)?, image);
                assert_eq!(
                    fs::read(with_suffix(&cut, ".append-commit"))?,
                    prefix_commit
                );
                continue;
            }
            let store = Segment::open(&cut).unwrap_or_else(|err| panic!("must open {case}: {err}"));
            let restored = store.get_many(&keys)?;
            assert_eq!(restored[0].as_deref(), Some(&b"kept"[..]));
            assert!(restored[1..].iter().all(Option::is_none));
            assert_eq!(case["visibleGroups"], u64::from(restored[0].is_some()));
            let repaired = file_len(&cut)?;
            assert_eq!(case["trim"], repaired < length);
            assert_eq!(repaired, prefix);
            assert_eq!(fs::read(&cut)?, &image[..prefix as usize]);
            assert_eq!(
                fs::read(with_suffix(&cut, ".append-commit"))?,
                prefix_commit
            );
            let replacement: Bytes = "after recovery".into();
            let (new, _) = store.put(std::slice::from_ref(&replacement))?;
            drop(store);
            assert_eq!(Segment::open(&cut)?.get(new[0])?, Some(replacement));
        }
        Ok(())
    }

    #[test]
    fn truncated_acknowledged_group_is_corruption_not_a_torn_append() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("cas");
        let (_, _, end, _) = fixture(&path, "multi")?;
        OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_len(end - 1)?;
        let error = Segment::open(&path)
            .err()
            .expect("committed bytes are missing");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(file_len(&path)?, end - 1);
        Ok(())
    }

    #[test]
    fn failed_commit_file_update_does_not_publish_the_data() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("cas");
        let store = Segment::open(&path)?;
        let (kept, _) = store.put(&["kept".into()])?;
        let next = with_suffix(&path, ".append-commit.tmp");
        fs::create_dir(&next)?;
        assert!(store.put(&["failed".into()]).is_err());
        fs::remove_dir(&next)?;
        assert!(store.put(&["refused".into()]).is_err());
        drop(store);

        let reopened = Segment::open(&path)?;
        assert_eq!(reopened.get(Blake3::of(b"failed"))?, None);
        assert_eq!(reopened.get(kept[0])?.as_deref(), Some(&b"kept"[..]));
        Ok(())
    }

    #[test]
    fn complete_corruption_neither_escapes_nor_becomes_absence() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("cas");
        let (keys, prefix, end, _) = fixture(&path, "multi")?;
        let store = Segment::open(&path)?;
        OpenOptions::new()
            .write(true)
            .open(&path)?
            .write_all_at(b"wrong", prefix + (HEADER + RECORD) as u64)?;
        assert!(store.get(keys[1]).is_err());
        assert!(store.get_many(&keys).is_err());
        assert_eq!(store.missing(&keys), Vec::new());
        drop(store);
        assert_eq!(
            Segment::open(&path).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file_len(&path)?, end);
        Ok(())
    }

    #[test]
    fn readers_cannot_see_partial_batches() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = Segment::open(&tmp.path().join("cas"))?;
        let group: Vec<_> = (0..32).map(|i| Bytes::from(vec![i; 8192])).collect();
        let keys: Vec<_> = group.iter().map(|b| Blake3::of(b)).collect();
        thread::scope(|scope| -> anyhow::Result<()> {
            let write = scope.spawn(|| store.put(&group));
            while !write.is_finished() {
                let count = store.get_many(&keys)?.iter().flatten().count();
                assert!(count == 0 || count == keys.len());
            }
            assert_eq!(write.join().unwrap()?.0, keys);
            assert_eq!(
                store
                    .get_many(&keys)?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
                group
            );
            Ok(())
        })
    }
}
