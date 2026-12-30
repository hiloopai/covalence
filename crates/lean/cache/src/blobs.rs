//! Lake artifact checks and transport policy for the pool's SHA-256 KvCas.

use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    path::Path,
    sync::{Arc, mpsc},
};

use covalence_cas_kv::{Compression, KvCas};
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Format, Sha256, storage};
use covalence_lib_data::{Permit, Semaphore};
use sha2::Digest;

use crate::error::{Error, IoResult, Result, invalid};

pub(crate) struct Blobs {
    kv: Arc<dyn Kv>,
    store: KvCas<storage::Sha256>,
    decodes: TransferBudget,
}

// A snapshot can have 128 GETs outstanding. Only a few large responses
// need to expand into decoder windows and staged writes at the same time.
// Share the limit within one Blobs instance, not across unrelated restores.
// Match the eight reusable CAS decoder workspaces. Skip chunks smaller
// than the staging writer's 16 KiB buffer (sizes here are compressed).
const DECODERS: usize = 8;
const LARGE_RESPONSE: usize = 16 * 1024;

// All small uploads together fit one 16 MiB share, even at 64 lanes.
// Each larger upload (or output commit) needs its own two 8 MiB parts.
pub(crate) const SHARED_UPLOAD_BYTES: u64 = 256 * 1024;
pub(crate) const LARGE_TRANSFERS: usize = crate::storage::WORKERS - 1;

pub(crate) struct TransferBudget {
    permits: Semaphore,
    shared: u64,
}

impl TransferBudget {
    pub fn uploads() -> Self {
        Self {
            permits: Semaphore::new(LARGE_TRANSFERS),
            shared: SHARED_UPLOAD_BYTES,
        }
    }

    fn downloads() -> Self {
        Self {
            permits: Semaphore::new(DECODERS),
            shared: LARGE_RESPONSE as u64 - 1,
        }
    }

    pub fn for_stream(&self, len: u64) -> Option<Permit<'_>> {
        (len > self.shared).then(|| self.acquire())
    }

    pub fn acquire(&self) -> Permit<'_> {
        self.permits.acquire()
    }

    #[cfg(test)]
    pub fn available(&self) -> usize {
        std::iter::from_fn(|| self.permits.try_acquire())
            .collect::<Vec<_>>()
            .len()
    }
}

struct Body<'a> {
    decodes: &'a TransferBudget,
    stored: &'a mut dyn Write,
}

impl Write for Body<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let _permit = self.decodes.for_stream(bytes.len() as u64);
        self.stored.write(bytes)
    }

    // S3 hands off one complete range per write_all. Wait only once the
    // bytes arrive and release before the next GET. A multipart decoder
    // can still retain its window between ranges. Small writes pass through.
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let _permit = self.decodes.for_stream(bytes.len() as u64);
        self.stored.write_all(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stored.flush()
    }
}

/// Bridge a download pushing bytes and an unpacker pulling small reads.
/// At most `queued` blocks plus one at each end. Flush the last block
/// before dropping the writer. Dropping either end wakes its peer.
pub(crate) fn archive_pipe<const BLOCK_BYTES: usize>(queued: usize) -> (impl Read, impl Write) {
    let (send, blocks) = mpsc::sync_channel(queued);
    // Reuse the buffers across threads instead of allocating and freeing
    // one per block. All buffers can come back while the sender is
    // descheduled. Only the forward channel applies backpressure.
    let (recycle, spare) = mpsc::sync_channel(queued + 2);
    (
        ArchiveReader {
            blocks,
            recycle,
            // A second handoff per block slowed small, file-heavy seeds.
            // Let short streams finish without returning buffers. This
            // costs at most 1 MiB per seed chunk or 4 MiB per toolchain
            // in extra allocations, not additional blocks in flight.
            skip: 16,
            current: Default::default(),
        },
        ArchiveWriter::<BLOCK_BYTES> {
            send,
            spare,
            current: Vec::with_capacity(BLOCK_BYTES),
        },
    )
}

struct ArchiveWriter<const BLOCK_BYTES: usize> {
    send: mpsc::SyncSender<Vec<u8>>,
    spare: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
}

impl<const BLOCK_BYTES: usize> Write for ArchiveWriter<BLOCK_BYTES> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.current.len() == BLOCK_BYTES {
            self.flush()?;
        }
        let len = bytes.len().min(BLOCK_BYTES - self.current.len());
        self.current.extend_from_slice(&bytes[..len]);
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.current.is_empty() {
            self.send
                .send(std::mem::take(&mut self.current))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            // Send first: when the queue is full the reader can return
            // its finished buffer before taking the next block.
            self.current = self
                .spare
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(BLOCK_BYTES));
        }
        Ok(())
    }
}

struct ArchiveReader {
    blocks: mpsc::Receiver<Vec<u8>>,
    recycle: mpsc::SyncSender<Vec<u8>>,
    skip: usize,
    current: std::collections::VecDeque<u8>,
}

impl Read for ArchiveReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.current.is_empty() && !bytes.is_empty() {
            if self.skip == 0 && self.current.capacity() != 0 {
                let _ = self
                    .recycle
                    .try_send(std::mem::take(&mut self.current).into());
            }
            let Ok(block) = self.blocks.recv() else {
                return Ok(0);
            };
            self.skip = self.skip.saturating_sub(1);
            self.current = block.into();
        }
        self.current.read(bytes)
    }
}

/// A writer that hashes everything it passes on.
pub(crate) struct Hashing<W> {
    inner: W,
    hash: sha2::Sha256,
    bytes: u64,
}

impl<W> Hashing<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hash: sha2::Sha256::new(),
            bytes: 0,
        }
    }

    /// The writer, the SHA-256 of what passed through, and its length.
    pub fn finish(self) -> (W, [u8; 32], u64) {
        (self.inner, self.hash.finalize().into(), self.bytes)
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.bytes += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn artifact_error(cid: &Sha256) -> impl FnOnce(covalence_cas_trait::Error) -> Error + '_ {
    move |source| match source {
        covalence_cas_trait::Error::Check { .. } => {
            invalid(format!("artifact {cid} failed its hash check"))
        }
        source => Error::Cas {
            operation: format!("access artifact {cid}"),
            source,
        },
    }
}

/// The SHA-256 CID of a digest.
pub(crate) fn cid(digest: &[u8]) -> Result<Sha256> {
    Sha256::new(Format::SHA2_256, digest).map_err(|source| Error::Cid {
        operation: "address Lake artifact".into(),
        source,
    })
}

/// The SHA-256 CID of Lake artifact `name`'s bytes at `path`, and its
/// length, in one read; fails unless the bytes are what the name says.
pub(crate) fn hash_artifact(name: &str, path: &Path) -> Result<(Sha256, u64)> {
    let file = File::open(path).operation(format!("open {}", path.display()))?;
    let len = file
        .metadata()
        .operation(format!("read {}", path.display()))?
        .len();
    let cid = with_artifact_reader(file, len, |reader| check_artifact(name, reader, len))?;
    Ok((cid, len))
}

// Revision publication reads a file to address it and again on a CAS miss.
// Batch both passes for large files, but never limit either read to the
// measured length: the Lake and CAS checks must see any trailing bytes.
fn with_artifact_reader<T>(
    mut file: File,
    len: u64,
    read: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    const BLOCK: usize = 64 * 1024;
    if len > BLOCK as u64 {
        read(&mut io::BufReader::with_capacity(BLOCK, file))
    } else {
        read(&mut file)
    }
}

fn check_artifact(name: &str, reader: impl io::Read, len: u64) -> Result<Sha256> {
    let mut checking = crate::lake_hash::Checking::new(reader, len);
    let mut hashing = Hashing::new(io::sink());
    io::copy(&mut checking, &mut hashing).operation("hash Lake artifact")?;
    crate::lake_hash::expect(name, checking.finish())?;
    cid(&hashing.hash.finalize())
}

/// The SHA-256 CID of a file's bytes, and its length.
#[cfg(test)]
pub(crate) fn hash_file(path: &Path) -> Result<(Sha256, u64)> {
    let mut file = File::open(path).operation(format!("open {}", path.display()))?;
    let mut hashing = Hashing::new(io::sink());
    io::copy(&mut file, &mut hashing).operation("hash Lake artifact")?;
    Ok((cid(&hashing.hash.finalize())?, hashing.bytes))
}

impl Blobs {
    /// The artifacts of the pool scope whose CAS lies under `prefix`.
    pub fn new(kv: Arc<dyn Kv>, prefix: &str) -> Self {
        // Callers supply a constant or a validated pool scope.
        let store = KvCas::with_prefix(kv.clone(), prefix)
            .expect("valid Lake pool prefix")
            .with_hash()
            .with_compression(Compression::zstd(1));
        Self {
            kv,
            store,
            decodes: TransferBudget::downloads(),
        }
    }

    pub fn has(&self, cid: &Sha256) -> Result<bool> {
        self.store.contains(cid).map_err(artifact_error(cid))
    }

    /// Check the Lake name and address the bytes, then reuse the same source
    /// on a miss. Return the CID and whether the key was already taken.
    /// Without a probe, the store still checks the CID and only creates
    /// absent blocks. Hold the upload reservation from just before the
    /// rewind through the conditional write, never during a probe.
    pub fn publish_artifact<G>(
        &self,
        name: &str,
        mut input: impl io::Read + Seek,
        len: u64,
        probe: bool,
        reserve_upload: impl FnOnce() -> G,
    ) -> Result<(Sha256, bool)> {
        let cid = check_artifact(name, &mut input, len)?;
        let result = crate::storage::put_absent(
            probe,
            || self.has(&cid),
            || {
                let _slot = reserve_upload();
                input.rewind().operation("rewind Lake artifact")?;
                self.store
                    .put_new_stream(&cid, &mut input, len)
                    .map_err(artifact_error(&cid))
            },
        )?;
        Ok((cid, result != crate::storage::Put::Created))
    }

    #[cfg(test)]
    pub fn put_file(&self, cid: &Sha256, path: &Path) -> Result<()> {
        let len = path.metadata().operation("measure Lake artifact")?.len();
        self.put_file_of_len(cid, path, len).map(drop)
    }

    /// Upload exactly the planned length. The store checks length, EOF and
    /// CID before sending the frame, even if the file changed after planning.
    /// Return whether the conditional write created a new block.
    pub fn put_file_of_len(&self, cid: &Sha256, path: &Path, len: u64) -> Result<bool> {
        let file = File::open(path).operation(format!("open {}", path.display()))?;
        with_artifact_reader(file, len, |reader| {
            self.store
                .put_new_stream(cid, reader, len)
                .map_err(artifact_error(cid))
        })
    }

    /// Store the Zstandard stream at `path` byte for byte, under the CID of
    /// the bytes it decodes to, and return that CID and the stream's length.
    /// Existing blocks are kept.
    pub fn put_frame(&self, path: &Path) -> Result<(Sha256, u64)> {
        let mut input = File::open(path).operation(format!("open {}", path.display()))?;
        let mut decoder =
            zstd::stream::read::Decoder::new(&mut input).operation("start Zstandard")?;
        let mut hashing = Hashing::new(io::sink());
        io::copy(&mut decoder, &mut hashing).operation("decode Zstandard stream")?;
        let (_, digest, _) = hashing.finish();
        let cid = self::cid(&digest)?;
        let len = input
            .metadata()
            .operation("measure Zstandard stream")?
            .len();
        input.rewind().operation("rewind Zstandard stream")?;
        self.kv
            .put_new_from(self.store.key(&cid).as_bytes(), &mut input, len)
            .map_err(|source| Error::Store {
                operation: format!("upload {cid}"),
                source,
            })?;
        Ok((cid, len))
    }

    /// Write the bytes of `cid` to `writer` and return their length, or
    /// `None` if missing. Fails if they do not hash to `cid`; after a failure
    /// `writer` holds unchecked bytes, so discard them.
    pub fn get_to(&self, cid: &Sha256, writer: &mut dyn Write) -> Result<Option<u64>> {
        self.store
            .read_block(cid, writer)
            .map_err(artifact_error(cid))
    }

    /// Stream into a staging file, limiting large deliveries on shared restores.
    /// Socket batches use one range per reader instead. Only the last reader
    /// can use the socket's normal multipart parallelism.
    pub fn read_to(
        &self,
        cid: &Sha256,
        writer: &mut dyn Write,
        batch: Option<(&covalence_kv_s3::S3Kv, &std::sync::atomic::AtomicUsize)>,
    ) -> Result<Option<u64>> {
        use std::sync::atomic::Ordering;
        let key = self.store.key(cid);
        let result = Compression::zstd(1).decode_checked(cid, writer, |stored| {
            if let Some((kv, readers)) = batch {
                kv.get_to_serial_while(key.as_bytes(), stored, || {
                    readers.load(Ordering::Relaxed) > 1
                })
                .map_err(Into::into)
            } else {
                let mut body = Body {
                    decodes: &self.decodes,
                    stored,
                };
                self.kv.get_to(key.as_bytes(), &mut body)
            }
        });
        if let Some((_, readers)) = batch {
            readers.fetch_sub(1, Ordering::Relaxed);
        }
        result.map_err(artifact_error(cid))
    }

    /// As [`Blobs::get_to`], also writing the stored Zstandard bytes to
    /// `kept`, unchecked until this returns.
    pub fn get_keeping(
        &self,
        cid: &Sha256,
        writer: &mut dyn Write,
        kept: &mut dyn Write,
    ) -> Result<Option<u64>> {
        Compression::zstd(1)
            .decode_checked(cid, writer, |stored| {
                self.kv
                    .get_to(self.store.key(cid).as_bytes(), &mut Tee(kept, stored))
            })
            .map_err(artifact_error(cid))
    }
}

/// A writer that passes everything to both of its writers.
struct Tee<'a>(&'a mut dyn Write, &'a mut dyn Write);

impl Write for Tee<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write_all(bytes)?;
        self.1.write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()?;
        self.1.flush()
    }
}

pub(crate) fn decode_file(
    cid: &Sha256,
    writer: &mut dyn Write,
    file: &mut File,
) -> Result<Option<u64>> {
    Compression::zstd(1)
        .decode_checked(cid, writer, |stored| {
            io::copy(file, stored)
                .map(Some)
                .map_err(|source| covalence_kv_trait::Error::Io { source })
        })
        .map_err(artifact_error(cid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_kv_memory::MemoryKv;

    #[test]
    fn only_large_deliveries_hold_a_slot_and_errors_return_it() {
        struct Check<'a>(&'a TransferBudget);

        impl Write for Check<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let active = DECODERS - self.0.available();
                if bytes.len() < LARGE_RESPONSE {
                    assert_eq!(active, 0);
                    Ok(bytes.len())
                } else {
                    assert_eq!(active, 1);
                    Err(io::ErrorKind::StorageFull.into())
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                assert_eq!(DECODERS - self.0.available(), 0);
                Ok(())
            }
        }

        let decodes = TransferBudget::downloads();
        let mut body = Body {
            decodes: &decodes,
            stored: &mut Check(&decodes),
        };
        let range = [0; LARGE_RESPONSE];
        body.write_all(&range[1..]).unwrap();
        assert_eq!(
            body.write_all(&range).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        body.flush().unwrap();
    }

    #[test]
    fn shared_staging_checks_full_frames_and_recovers_after_failures() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = Blobs::new(kv.clone(), "test");
        let bytes: Vec<_> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();
        let cid = Sha256::of(&bytes);
        let key = blobs.store.key(&cid);
        let frame = zstd::encode_all(bytes.as_slice(), 1).unwrap();
        assert!(frame.len() > LARGE_RESPONSE);
        let read = |out: &mut dyn Write| blobs.read_to(&cid, out, None);
        assert_eq!(read(&mut io::sink()).unwrap(), None);
        for invalid in [frame[..frame.len() - 1].to_vec(), frame.repeat(2)] {
            kv.put(key.as_bytes(), invalid.into()).unwrap();
            assert!(read(&mut io::sink()).is_err());
            assert_eq!(DECODERS - blobs.decodes.available(), 0);
        }
        kv.put(key.as_bytes(), frame.into()).unwrap();
        assert!(read(&mut &mut [0u8; 8][..]).is_err());
        assert_eq!(DECODERS - blobs.decodes.available(), 0);
        std::thread::scope(|scope| {
            for _ in 0..2 * DECODERS {
                scope.spawn(|| {
                    let mut out = Vec::new();
                    assert_eq!(read(&mut out).unwrap(), Some(bytes.len() as u64));
                    assert_eq!(out, bytes);
                });
            }
        });
        assert_eq!(DECODERS - blobs.decodes.available(), 0);
    }

    #[test]
    fn reused_archive_blocks_only_deliver_the_flushed_bytes() {
        let (mut reader, mut writer) = archive_pipe::<8>(1);
        // Alternate full and short blocks, reading across the boundary.
        // A zero-length read must neither block nor return a partial buffer.
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        for i in 0..32 {
            let block = [i; 8];
            writer.write_all(&block).unwrap();
            writer.flush().unwrap();
            let mut first = [0; 3];
            reader.read_exact(&mut first).unwrap();
            assert_eq!(first, [i; 3]);
            assert_eq!(reader.read(&mut []).unwrap(), 0);
            writer.write_all(&[i + 1]).unwrap();
            writer.flush().unwrap();
            writer.flush().unwrap();
            let mut rest = [0; 6];
            reader.read_exact(&mut rest).unwrap();
            assert_eq!(rest, [i, i, i, i, i, i + 1]);
        }
        // An abandoned, unflushed tail isn't an archive block.
        writer.write_all(b"tail").unwrap();
        drop(writer);
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn upload_reservation_skips_hits_and_still_rechecks_the_source_on_a_miss() {
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "test");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("artifact");
        let bytes = vec![42; 65_537];
        let len = bytes.len() as u64;
        let cid = Sha256::of(&bytes);
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let open = || io::BufReader::new(File::open(&path).unwrap());

        // A file can change while waiting for an upload slot after HEAD.
        std::fs::write(&path, &bytes).unwrap();
        let changed = blobs.publish_artifact(&name, open(), len, true, || {
            std::fs::write(&path, vec![43; bytes.len()]).unwrap();
        });
        assert!(changed.is_err());
        assert!(!blobs.has(&cid).unwrap());

        std::fs::write(&path, &bytes).unwrap();
        let created = blobs.publish_artifact(&name, open(), len, true, || ());
        assert_eq!(created.unwrap(), (cid, false));
        let held = blobs.publish_artifact(&name, open(), len, true, || panic!("reserved on hit"));
        assert_eq!(held.unwrap(), (cid, true));
    }

    #[test]
    fn skipping_a_probe_still_checks_the_source_and_preserves_the_winner() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = Blobs::new(kv.clone(), "test");
        let bytes = b"already stored";
        let name = format!("{:016x}.art", crate::lake_hash::of(bytes));
        let cid = Sha256::of(bytes);
        let key = blobs.store.key(&cid);
        // A different valid encoding makes an overwrite observable.
        let frame = zstd::bulk::compress(bytes, 1).unwrap();
        kv.put(key.as_bytes(), frame.clone().into()).unwrap();
        let publish = |data: &[u8]| {
            let len = bytes.len() as u64;
            blobs.publish_artifact(&name, io::Cursor::new(data), len, false, || ())
        };
        assert!(publish(&bytes[1..]).is_err());
        assert!(publish(b"already storeD").is_err());
        assert_eq!(publish(bytes).unwrap(), (cid, true));
        assert_eq!(kv.get(key.as_bytes()).unwrap().unwrap().as_ref(), frame);
    }

    #[test]
    fn revision_upload_enforces_the_scheduled_size_before_writing() {
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "test");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("artifact");
        let bytes = vec![17; 262_145];
        let cid = Sha256::of(&bytes);
        std::fs::write(&path, &bytes).unwrap();
        // Even a correct CID cannot authorize an upload above the planned size.
        for len in [0, 262_144, 262_146] {
            assert!(blobs.put_file_of_len(&cid, &path, len).is_err());
            assert!(!blobs.has(&cid).unwrap());
        }
        let prefix = Sha256::of(&bytes[..262_144]);
        assert!(blobs.put_file_of_len(&prefix, &path, 262_144).is_err());
        assert!(!blobs.has(&prefix).unwrap());
        assert!(blobs.put_file_of_len(&cid, &path, 262_145).unwrap());
        assert!(!blobs.put_file_of_len(&cid, &path, 262_145).unwrap());
        assert!(blobs.put_file_of_len(&cid, &path, 262_144).is_err());
        let mut corrupt = bytes.clone();
        corrupt[262_144] ^= 1;
        std::fs::write(&path, corrupt).unwrap();
        assert!(blobs.put_file_of_len(&cid, &path, 262_145).is_err());
        let mut held = Vec::new();
        assert_eq!(blobs.get_to(&cid, &mut held).unwrap(), Some(262_145));
        assert_eq!(held, bytes);
    }

    #[test]
    fn revision_upload_rechecks_the_last_byte_after_addressing() {
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "test");
        let dir = tempfile::tempdir().unwrap();
        for len in [65_536, 65_537, 131_072, 131_075] {
            let mut bytes = vec![17; len];
            let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
            let path = dir.path().join(&name);
            std::fs::write(&path, &bytes).unwrap();
            let (cid, size) = hash_artifact(&name, &path).unwrap();
            assert_eq!((cid, size), (Sha256::of(&bytes), len as u64));

            bytes[len - 1] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            assert!(hash_artifact(&name, &path).is_err());
            assert!(blobs.put_file(&cid, &path).is_err());
            assert!(!blobs.has(&cid).unwrap());

            bytes[len - 1] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            blobs.put_file(&cid, &path).unwrap();
            let mut restored = Vec::new();
            assert_eq!(blobs.get_to(&cid, &mut restored).unwrap(), Some(size));
            assert_eq!(restored, bytes);
        }
    }

    #[test]
    fn revision_reads_do_not_hide_growth_after_measurement() {
        let bytes = vec![7; 131_072];
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let len = file.as_file().metadata().unwrap().len();
        file.write_all(b"extra").unwrap();
        let result = with_artifact_reader(file.reopen().unwrap(), len, |reader| {
            check_artifact(&name, reader, len)
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed while it was read")
        );
    }

    #[test]
    fn artifacts_round_trip_and_corruption_fails_the_check() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = Blobs::new(kv.clone(), "lake/linux-x86_64/t/cas");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0000000000000001.ltar");
        let bytes = vec![b'x'; 100_000];
        std::fs::write(&path, &bytes).unwrap();
        let (cid, len) = hash_file(&path).unwrap();
        assert_eq!(cid, Sha256::of(&bytes));
        assert_eq!(len, bytes.len() as u64);
        assert!(!blobs.has(&cid).unwrap());
        assert!(blobs.put_file(&Sha256::of(b"other"), &path).is_err());
        blobs.put_file(&cid, &path).unwrap();
        assert!(blobs.has(&cid).unwrap());
        let mut out = Vec::new();
        assert_eq!(blobs.get_to(&cid, &mut out).unwrap(), Some(len));
        assert_eq!(out, bytes);
        let mut corrupt = bytes.clone();
        corrupt[0] ^= 1;
        let frame = zstd::stream::encode_all(corrupt.as_slice(), 1).unwrap();
        kv.put(blobs.store.key(&cid).as_bytes(), frame.into())
            .unwrap();
        assert!(blobs.get_to(&cid, &mut Vec::new()).is_err());
        assert_eq!(
            blobs
                .get_to(&Sha256::of(b"absent"), &mut Vec::new())
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_stored_frame_keeps_its_bytes_and_reads_back_decoded() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = Blobs::new(kv.clone(), "lake/toolchains/cas");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.tar.zst");
        let bytes = b"tar bytes ".repeat(10_000);
        let frame = zstd::stream::encode_all(bytes.as_slice(), 19).unwrap();
        std::fs::write(&path, &frame).unwrap();
        let (cid, len) = blobs.put_frame(&path).unwrap();
        assert_eq!(cid, Sha256::of(&bytes));
        assert_eq!(len, frame.len() as u64);
        assert_eq!(
            &kv.get(blobs.store.key(&cid).as_bytes()).unwrap().unwrap()[..],
            &frame
        );
        let mut out = Vec::new();
        assert_eq!(
            blobs.get_to(&cid, &mut out).unwrap(),
            Some(bytes.len() as u64)
        );
        assert_eq!(out, bytes);
    }
}
