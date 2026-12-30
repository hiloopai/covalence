//! A content-addressed store over a key-value store.
//!
//! [`KvCas`] keeps blocks in any [`Kv`], such as `covalence-kv-memory`'s
//! `MemoryKv` or `covalence-kv-s3`'s `S3Kv`. Each block lies under
//! `blake3/<digest>/bytes` by default, after an optional prefix. `<digest>` is its
//! [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs) digest in lowercase,
//! unpadded [base32](https://www.rfc-editor.org/rfc/rfc4648#section-6).
//! For SHA-256, [`KvCas::with_hash`] selects `sha2-256/<digest>/bytes`.
//! [`key_digest`] and [`parse_key_digest`] format and read this component.
//! A [content identifier (CID)](https://github.com/multiformats/cid)
//! addresses the uncompressed bytes of a block.
//! [`Compression::identity`] is the default. [`Compression::zstd`] instead stores
//! a Zstandard frame under `bytes.zst`; [`Compression::deflate`] stores a zlib
//! stream under `bytes.deflate`, [`Compression::gzip`] uses `bytes.gz`, and
//! [`Compression::br`] uses `bytes.br` for Brotli.
//! All use the same digest of the uncompressed
//! bytes; select a representation with [`KvCas::with_compression`].
//! These format names do not implement HTTP negotiation. Stored Zstandard
//! frames are not restricted to [HTTP's 8 MiB window](https://www.rfc-editor.org/rfc/rfc9659.html#section-3).
//!
//! The default Cargo features enable all codecs: `zstd`, `deflate` (both
//! DEFLATE and gzip), and `brotli`. Disable default features for identity-only
//! storage, or select individual codec features. Constructors remain available
//! with a codec disabled; operations on that store return [`Error::Unsupported`]
//! without accessing its backend. Identity storage needs no codec dependencies.
//!
//! ```
//! use covalence_cas_kv::KvCas;
//! use covalence_cas_trait::{GetExt, Put};
//! use covalence_kv_memory::MemoryKv;
//! use covalence_kv_trait::Kv;
//! use covalence_lib_cid::Cid;
//! let kv = MemoryKv::default().into_dyn();
//! let store = KvCas::with_prefix(kv.clone(), "cas")?;
//! let cid: Cid = store.put("hello".into())?;
//! assert_eq!(store.get_fact(&cid)?.unwrap().bytes(), "hello");
//! // BLAKE3("hello") is ea8f163d...4a67200f in hex.
//! let key = "cas/blake3/5khrmpntq2bjexseshc6ldklwnig56gbj23yvbxjbdcwestheahq/bytes";
//! assert_eq!(kv.get(key.as_bytes())?.unwrap(), "hello");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
#![deny(missing_docs)]

#[cfg(feature = "brotli")]
mod brotli;
#[cfg(feature = "deflate")]
mod deflate;
#[cfg(feature = "deflate")]
mod gzip;
mod stream;
#[cfg(feature = "zstd")]
mod zstd;

use std::{
    io::{self, Read, Seek, Write},
    marker::PhantomData,
    sync::{Arc, LazyLock},
};

use covalence_blob_verify::{
    DigestAccumulator, DigestAlgorithms, Error as VerifyError, Expected, HashFn, VerifyingReader,
};
use covalence_cas_trait::{
    AsyncGet, AsyncGetExt, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Op, Put, map,
};
use covalence_kv_trait::{Kv, Op as KvOp, parallel};
use covalence_lib_cid::{Blake3, Cid, Hashed, storage};
use covalence_lib_dasl::Value;
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::Snafu;
use data_encoding::{BASE32_NOPAD, Encoding};
use stream::{Checked, Lent};
#[cfg(feature = "batch")]
use {
    covalence_lib_cid::Fact,
    std::sync::atomic::{AtomicU64, Ordering},
};

static KEY_BASE32: LazyLock<Encoding> = LazyLock::new(|| {
    let mut spec = BASE32_NOPAD.specification();
    spec.symbols.make_ascii_lowercase();
    spec.encoding().expect("valid lowercase base32 alphabet")
});

/// Format a 32-byte digest as the lowercase, unpadded base32 component of a [`KvCas`] key.
pub fn key_digest(digest: &[u8; 32]) -> String {
    KEY_BASE32.encode(digest)
}

/// Parse exactly the digest component written by [`key_digest`].
///
/// Returns `None` unless the input has 52 characters from `a-z` and `2-7`
/// and the last character's four unused bits are zero.
pub fn parse_key_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 52 {
        return None;
    }
    let mut digest = [0; 32];
    KEY_BASE32.decode_mut(text.as_bytes(), &mut digest).ok()?;
    Some(digest)
}

/// The stored representation of a block: identity by default.
#[derive(Clone, Debug, Default)]
pub struct Compression {
    codec: Option<Codec>,
}

#[derive(Clone, Debug)]
enum Codec {
    Zstd { level: i32 },
    Deflate { level: u32 },
    Gzip { level: u32 },
    Brotli { level: u32 },
}

impl Compression {
    /// Uncompressed bytes, stored under `bytes` without changing their representation.
    ///
    /// This is the default. Streaming writes pass through to the key-value
    /// backend, and sizes and ranges use its native operations.
    pub const fn identity() -> Self {
        Self { codec: None }
    }

    /// Zstandard frames, stored under `bytes.zst`.
    ///
    /// Zero selects Zstandard's default level; other levels are clamped to
    /// its supported range. Compression does not change the block's CID.
    /// Requires the `zstd` Cargo feature for storage operations.
    pub fn zstd(level: i32) -> Self {
        Self {
            codec: Some(Codec::Zstd { level }),
        }
    }

    /// A zlib-wrapped DEFLATE stream, stored under `bytes.deflate`.
    ///
    /// Levels clamp to 0 through 9; zero stores uncompressed DEFLATE blocks.
    /// This is RFC 1950 zlib, as used by browser `CompressionStream("deflate")`,
    /// rather than raw DEFLATE or gzip. Reads require one complete stream with
    /// a valid checksum and no trailing bytes. Compression keeps the block's CID.
    /// Requires the `deflate` Cargo feature for storage operations.
    pub fn deflate(level: i32) -> Self {
        Self {
            codec: Some(Codec::Deflate {
                level: level.clamp(0, 9) as u32,
            }),
        }
    }

    /// A single gzip member, stored under `bytes.gz`.
    ///
    /// Levels clamp to 0 through 9; zero stores uncompressed DEFLATE blocks.
    /// Reads follow browser `DecompressionStream("gzip")`: the header and
    /// checksum must be valid and trailing bytes, including another member,
    /// are rejected. Compression keeps the block's CID.
    /// Requires the `deflate` Cargo feature for storage operations.
    pub fn gzip(level: i32) -> Self {
        Self {
            codec: Some(Codec::Gzip {
                level: level.clamp(0, 9) as u32,
            }),
        }
    }

    /// A Brotli stream (HTTP `br`), stored under `bytes.br`.
    ///
    /// Quality levels clamp to 0 through 11. Reads require a complete RFC 7932
    /// stream and reject the large-window extension and trailing bytes,
    /// including concatenated streams. Compression
    /// keeps the block's CID. Requires the `brotli` Cargo feature for storage
    /// operations.
    pub fn br(level: i32) -> Self {
        Self {
            codec: Some(Codec::Brotli {
                level: level.clamp(0, 11) as u32,
            }),
        }
    }

    fn require(&self, op: Op) -> Result<(), Error> {
        let enabled = match self.codec {
            None => true,
            Some(Codec::Zstd { .. }) => cfg!(feature = "zstd"),
            Some(Codec::Deflate { .. } | Codec::Gzip { .. }) => cfg!(feature = "deflate"),
            Some(Codec::Brotli { .. }) => cfg!(feature = "brotli"),
        };
        if enabled {
            Ok(())
        } else {
            Err(op.unsupported())
        }
    }

    fn suffix(&self) -> &'static str {
        match self.codec {
            None => "",
            Some(Codec::Zstd { .. }) => ".zst",
            Some(Codec::Deflate { .. }) => ".deflate",
            Some(Codec::Gzip { .. }) => ".gz",
            Some(Codec::Brotli { .. }) => ".br",
        }
    }

    fn is_identity(&self) -> bool {
        self.codec.is_none()
    }

    fn encode(&self, bytes: Bytes) -> Result<Bytes, Error> {
        if self.is_identity() {
            return Ok(bytes);
        }
        let mut encoded = Vec::new();
        self.encode_stream(&mut bytes.as_ref(), &mut encoded, bytes.len() as u64)?;
        Ok(encoded.into())
    }

    // Check the logical bytes once, independent of the encoder. Only a
    // complete, verified representation can reach put_new_from.
    fn stage(
        &self,
        reader: &mut dyn Read,
        claim: Expected,
    ) -> Result<tempfile::SpooledTempFile, Error> {
        self.require(Op::Put)?;
        let mut file = tempfile::spooled_tempfile(64 * 1024);
        let mut checked = VerifyingReader::new(reader, claim).require_eof();
        let result = self.encode_stream(&mut checked, &mut file, claim.size());
        if matches!(checked.error(), Some(VerifyError::Mismatch { .. })) {
            return Err(corrupt());
        }
        result?;
        if checked.verified().is_none() {
            return Err(io_error(io::ErrorKind::UnexpectedEof.into()));
        }
        Ok(file)
    }

    fn encode_stream(
        &self,
        reader: &mut dyn Read,
        writer: &mut dyn Write,
        size: u64,
    ) -> Result<(), Error> {
        match (&self.codec, reader, writer, size) {
            #[cfg(feature = "zstd")]
            (Some(Codec::Zstd { level }), reader, writer, size) => {
                zstd::encode(reader, writer, *level, size)
            }
            #[cfg(feature = "deflate")]
            (Some(Codec::Deflate { level }), reader, writer, _) => {
                deflate::encode(reader, writer, *level)
            }
            #[cfg(feature = "deflate")]
            (Some(Codec::Gzip { level }), reader, writer, _) => {
                gzip::encode(reader, writer, *level)
            }
            #[cfg(feature = "brotli")]
            (Some(Codec::Brotli { level }), reader, writer, _) => {
                brotli::encode(reader, writer, *level)
            }
            _ => Err(Op::Put.unsupported()),
        }
    }

    /// Decode a stored representation supplied by `read` and check its logical CID.
    ///
    /// Use for custom transports or a local copy of an encoded value. Return
    /// `None` from `read` for absence. Discard the output on failure or absence.
    /// The result counts decoded bytes, not the encoded length from `read`.
    pub fn decode_checked<S: Hashed<Digest = [u8; 32]>>(
        &self,
        cid: &Cid<S>,
        writer: &mut dyn Write,
        read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, covalence_kv_trait::Error>,
    ) -> Result<Option<u64>, Error> {
        let mut sink = Hashing::new(writer, algorithm::<S>());
        if self
            .decode_to(&mut sink, |output| read(output).map_err(backend))?
            .is_none()
        {
            return Ok(None);
        }
        let digest = sink.digest.finish().map_err(|e| io_error(e.into()))?;
        if digest.blake3().or(digest.sha256()) != Some(cid.digest()) {
            return Err(corrupt());
        }
        Ok(Some(digest.len()))
    }

    // Async KV reads return an entire encoded block. Use the same strict
    // decoders as the streaming path, including for size and range reads.
    fn decode_bytes(&self, bytes: &Bytes, writer: &mut dyn Write) -> Result<(), Error> {
        self.decode_to(writer, |sink| {
            sink.write_all(bytes).map_err(io_error)?;
            Ok(Some(bytes.len() as u64))
        })?;
        Ok(())
    }

    fn decode_to(
        &self,
        writer: &mut dyn Write,
        read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
    ) -> Result<Option<()>, Error> {
        match self.codec {
            None => Ok(read(writer)?.map(drop)),
            #[cfg(feature = "zstd")]
            Some(Codec::Zstd { .. }) => zstd::decode_to(writer, read),
            #[cfg(not(feature = "zstd"))]
            Some(Codec::Zstd { .. }) => Err(Op::Get.unsupported()),
            #[cfg(feature = "deflate")]
            Some(Codec::Deflate { .. }) => deflate::decode_to(writer, read),
            #[cfg(feature = "deflate")]
            Some(Codec::Gzip { .. }) => gzip::decode_to(writer, read),
            #[cfg(not(feature = "deflate"))]
            Some(Codec::Deflate { .. } | Codec::Gzip { .. }) => Err(Op::Get.unsupported()),
            #[cfg(feature = "brotli")]
            Some(Codec::Brotli { .. }) => brotli::decode_to(writer, read),
            #[cfg(not(feature = "brotli"))]
            Some(Codec::Brotli { .. }) => Err(Op::Get.unsupported()),
        }
    }
}

/// A store of blocks in a [`Kv`]; see the [crate] docs for the key layout.
///
/// The default store implements [`Cas`]. The following describes that interface:
///
/// - A CID with a 32-byte BLAKE3 digest finds its bytes whatever its codec;
///   other CIDs find nothing. [`Put`] returns the raw BLAKE3 CID.
/// - The key-value store may be remote or shared, so `get`, `aget`,
///   `get_fact` and `aget_fact` check the bytes against the CID and fail with
///   [`Error::Check`] if they do not match. `get_unchecked`, sizes and ranges
///   are not checked.
/// - `has` asks the key-value store whether the key exists, without reading
///   the bytes.
/// - `put_many`, `missing` and batched reads make as many calls at once as
///   [`Kv::parallelism`] says, each on a thread. That is 1 for local stores.
/// - `put`, `aput`, `put_from` and `aput_from` never replace a block: they
///   store through the key-value store's [`Kv::put_new`], [`Kv::aput_new`],
///   [`Kv::put_new_from`] and [`Kv::aput_new_from`], so concurrent writers of
///   one block race safely. Writes fail with [`Error::Unsupported`] if the
///   backend does not implement atomic create-only writes.
/// - `put_from` and `aput_from` read and check every byte, even if the block
///   already exists, so success shows the caller had the bytes, not only the
///   CID. A mismatch fails with [`Error::Check`]. Too few bytes, a failing
///   source or, for `aput_from`, a stream that goes on past `len` bytes fail
///   with [`Error::Io`]. Either way nothing is stored.
/// - The key is derived from the CID, so `put_from` and `aput_from` need the
///   CID before the first byte; they never stage or buffer a block to
///   compute it.
/// - Compression keeps CIDs of the uncompressed bytes. Streaming writes
///   finish and check the compressed representation before publishing it;
///   streamed reads decode and hash the bytes as they pass. Sizes and ranges
///   scan the complete frame, retaining only the requested output. Async
///   reads fetch the encoded value whole, and `aput_from` and `aget_stream`
///   return [`Error::Unsupported`] without reading the stream or the
///   backend.
/// - Without compression, `put_from` and `get_to` stream through the
///   key-value store's [`Kv::put_new_from`] and [`Kv::get_to`], and
///   `aput_from` and `aget_stream` through [`Kv::aput_new_from`] and
///   [`Kv::aget_stream`], checking the bytes as they pass. The last byte, or
///   chunk, is held back until the bytes match the CID, the length is exact
///   and, for streams, the source has ended, so the key-value store never
///   completes a write of other bytes and a corrupt block fails in place of
///   its last chunk.
/// - If a write's bytes do not match and the key-value store reports a
///   further failure, such as failing to clean up, the write fails with
///   [`Error::Backend`] rather than [`Error::Check`].
/// - The key-value store's own errors are [`Error::Backend`], except that its
///   I/O errors are [`Error::Io`] and its unsupported operations
///   [`Error::Unsupported`].
/// - [`Cas::info`] is `{"name": "kv", "prefix": <prefix>, "kv": <the
///   key-value store's info>}`, with `compression` and `level` fields when
///   compressed; [`Cas::stats`] is the key-value store's.
///
/// # S3
///
/// Writes use conditional requests to preserve existing blocks. They do not
/// make a preliminary HEAD request, so they need only write access.
///
/// `has` and `missing` use HEAD. A bare 404 counts as a miss, even if the
/// bucket itself is missing. Without permission to list the bucket, a missing
/// key can produce a 403, which raises an error. GET reports absence only for
/// a 404 identifying `NoSuchKey`.
///
/// For uncompressed blocks, S3 may consume the source before discovering that
/// a block already exists. `put_from` then reads and checks the rest.
pub struct KvCas<S = storage::Blake3> {
    hash: PhantomData<S>,
    kv: Arc<dyn Kv>,
    prefix: String,
    compression: Compression,
}

/// A prefix that is not `/`-separated, non-empty segments other than `.` and
/// `..`, optionally ending in `/`.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("invalid key prefix {prefix:?}"))]
pub struct InvalidPrefix {
    prefix: String,
}

impl KvCas {
    /// A store of raw bytes with keys at the root of `kv`.
    pub fn new(kv: Arc<dyn Kv>) -> Self {
        Self {
            kv,
            prefix: String::new(),
            compression: Compression::default(),
            hash: PhantomData,
        }
    }

    /// A store of raw bytes with keys under `prefix/` in `kv`; a trailing `/`
    /// on `prefix` is optional.
    ///
    /// Fails with [`InvalidPrefix`] unless `prefix` is `/`-separated,
    /// non-empty segments other than `.` and `..`, so the empty prefix fails:
    /// use [`KvCas::new`] instead.
    ///
    /// ```
    /// use covalence_cas_kv::KvCas;
    /// use covalence_kv_memory::MemoryKv;
    /// use covalence_kv_trait::Kv;
    /// let kv = MemoryKv::default().into_dyn();
    /// assert!(KvCas::with_prefix(kv.clone(), "a/b/").is_ok());
    /// for prefix in ["", "/", "/a", "a//b", "a/../b"] {
    ///     assert!(KvCas::with_prefix(kv.clone(), prefix).is_err());
    /// }
    /// ```
    pub fn with_prefix(kv: Arc<dyn Kv>, prefix: &str) -> Result<Self, InvalidPrefix> {
        let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
        if trimmed.split('/').any(|s| matches!(s, "" | "." | "..")) {
            return InvalidPrefixSnafu { prefix }.fail();
        }
        Ok(Self {
            kv,
            prefix: format!("{trimmed}/"),
            compression: Compression::default(),
            hash: PhantomData,
        })
    }

    /// Select a typed 32-byte hash namespace, preserving the prefix and codec.
    ///
    /// The broad [`Cas`] interface requires BLAKE3 for streaming writes and
    /// erasure. Other namespaces use typed [`Get`] and [`Put`] and the
    /// streaming methods on this type instead.
    ///
    /// ```
    /// use covalence_cas_kv::KvCas;
    /// use covalence_cas_trait::Put;
    /// use covalence_kv_memory::MemoryKv;
    /// use covalence_kv_trait::Kv;
    /// use covalence_lib_cid::{Sha256, storage};
    /// let store = KvCas::new(MemoryKv::default().into_dyn()).with_hash::<storage::Sha256>();
    /// assert_eq!(store.put("hello".into())?, Sha256::of(b"hello"));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn with_hash<S: Hashed<Digest = [u8; 32]>>(self) -> KvCas<S> {
        KvCas {
            hash: PhantomData,
            kv: self.kv,
            prefix: self.prefix,
            compression: self.compression,
        }
    }
}

impl<S: Hashed<Digest = [u8; 32]>> KvCas<S> {
    /// Select the stored representation, keeping CIDs of the uncompressed bytes.
    ///
    /// Raw bytes are the default; [`Compression::identity`] also restores that
    /// representation. Each codec selects a separate key suffix, so stores
    /// using different codecs do not read each other's blocks. Compressed
    /// streaming writes stage up to 64 KiB of encoded data in memory, spilling
    /// larger frames to a temporary file before uploading. The key-value
    /// backend controls transfer buffering.
    ///
    /// ```
    /// use covalence_cas_kv::{Compression, KvCas};
    /// use covalence_cas_trait::{Get, Put};
    /// use covalence_kv_memory::MemoryKv;
    /// use covalence_kv_trait::Kv;
    /// use covalence_lib_cid::Cid;
    /// let store = KvCas::new(MemoryKv::default().into_dyn())
    ///     .with_compression(Compression::identity());
    /// let cid: Cid = store.put("hello".into())?;
    /// assert_eq!(store.get(&cid)?.unwrap(), "hello");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn with_compression(mut self, compression: Compression) -> Self {
        self.compression = compression;
        self
    }

    /// Whether the stored representation exists, without checking its bytes.
    pub fn contains(&self, cid: &Cid<S>) -> Result<bool, Error> {
        self.compression.require(Op::Get)?;
        self.kv.exists(self.key(cid).as_bytes()).map_err(backend)
    }

    /// Stream a checked block, returning the decoded length, or `None` if absent.
    /// Discard the output if the operation fails.
    pub fn read_block(&self, cid: &Cid<S>, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        self.compression.decode_checked(cid, writer, |output| {
            self.kv.get_to(self.key(cid).as_bytes(), output)
        })
    }

    /// Check and store a stream of exactly `len` bytes, requiring EOF.
    /// Never replaces an existing block. A mismatch fails even on a hit.
    pub fn put_stream(&self, cid: &Cid<S>, reader: &mut dyn Read, len: u64) -> Result<(), Error> {
        self.put_new_stream(cid, reader, len).map(drop)
    }

    /// Like [`Self::put_stream`], but report whether this call created the block.
    ///
    /// `false` means the backend already had the key. The supplied stream is
    /// still checked through EOF; the stored bytes are not read or verified.
    pub fn put_new_stream(
        &self,
        cid: &Cid<S>,
        reader: &mut dyn Read,
        len: u64,
    ) -> Result<bool, Error> {
        if !self.compression.is_identity() {
            let mut file = self.compression.stage(reader, expected(cid, len))?;
            let encoded_len = file.stream_position().map_err(io_error)?;
            file.rewind().map_err(io_error)?;
            return self
                .kv
                .put_new_from(self.key(cid).as_bytes(), &mut file, encoded_len)
                .map_err(backend);
        }
        // No read hands over the last byte of nothing, so check it here.
        if len == 0 && Cid::<S>::of(&[]) != *cid {
            return Err(covalence_lib_cid::Error::Mismatch.into());
        }
        // The last byte is withheld unless the bytes match, so the store
        // never completes a write of other bytes.
        let mut checked = VerifyingReader::new(reader, expected(cid, len)).require_eof();
        if len == 0 {
            io::copy(&mut checked, &mut io::sink()).map_err(io_error)?;
        }
        let key = self.key(cid);
        match self.kv.put_new_from(key.as_bytes(), &mut checked, len) {
            Ok(true) => Ok(true),
            // A store that finds the block may stop reading. Read and check
            // the rest anyway, so that success shows the caller had the bytes
            // rather than only their CID.
            Ok(false) => match io::copy(&mut checked, &mut io::sink()) {
                Ok(_) if checked.verified().is_some() => Ok(false),
                Ok(_) => Err(Error::Io {
                    source: io::ErrorKind::UnexpectedEof.into(),
                }),
                Err(_) if matches!(checked.error(), Some(VerifyError::Mismatch { .. })) => {
                    Err(corrupt())
                }
                Err(source) => Err(Error::Io { source }),
            },
            // The store failed as asked; a store error beyond that, such as a
            // failed cleanup, is the one to report.
            Err(covalence_kv_trait::Error::Io { .. })
                if matches!(checked.error(), Some(VerifyError::Mismatch { .. })) =>
            {
                Err(covalence_lib_cid::Error::Mismatch.into())
            }
            Err(error) => Err(backend(error)),
        }
    }

    /// The backend key for this CID, including the prefix and compression suffix.
    pub fn key(&self, cid: &Cid<S>) -> String {
        let algorithm = match algorithm::<S>() {
            HashFn::Blake3 => "blake3",
            HashFn::Sha256 => "sha2-256",
        };
        let digest = key_digest(cid.digest());
        format!(
            "{}{algorithm}/{digest}/bytes{}",
            self.prefix,
            self.compression.suffix()
        )
    }

    fn decode(&self, cid: &Cid<S>, writer: &mut dyn Write) -> Result<Option<()>, Error> {
        self.compression.decode_to(writer, |sink| {
            self.kv
                .get_to(self.key(cid).as_bytes(), sink)
                .map_err(backend)
        })
    }
}

fn corrupt() -> Error {
    covalence_lib_cid::Error::Mismatch.into()
}

fn io_error(source: io::Error) -> Error {
    Error::Io { source }
}

/// A key-value store error as this store's: I/O errors stay I/O errors and
/// unsupported operations stay unsupported, for the same kind of operation.
fn backend(error: covalence_kv_trait::Error) -> Error {
    use covalence_kv_trait::{Error as KvError, Op as KvOp};
    match error {
        KvError::Io { source } => Error::Io { source },
        KvError::Unsupported { op: KvOp::Get } => Op::Get.unsupported(),
        KvError::Unsupported {
            op: KvOp::Put | KvOp::PutNew,
        } => Op::Put.unsupported(),
        KvError::Unsupported { op: KvOp::Erase } => Op::Erase.unsupported(),
        error => Error::Backend {
            source: Box::new(error),
        },
    }
}

fn algorithm<S: Hashed<Digest = [u8; 32]>>() -> HashFn {
    HashFn::from_code(S::FORMAT.hash).expect("sealed 32-byte hashed storage")
}

fn expected<S: Hashed<Digest = [u8; 32]>>(cid: &Cid<S>, len: u64) -> Expected {
    Expected::new(len, algorithm::<S>(), *cid.digest())
}

struct Hashing<'a> {
    writer: &'a mut dyn Write,
    digest: DigestAccumulator,
}

impl<'a> Hashing<'a> {
    fn new(writer: &'a mut dyn Write, hash: HashFn) -> Self {
        let algorithms = match hash {
            HashFn::Blake3 => DigestAlgorithms::Blake3,
            HashFn::Sha256 => DigestAlgorithms::Sha256,
        };
        Self {
            writer,
            digest: DigestAccumulator::new(algorithms, None),
        }
    }
}

impl Write for Hashing<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.writer.write(buf)?;
        if written == 0 && !buf.is_empty() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.digest.update(&buf[..written])?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// A slice sink that discards bytes before and after the requested range.
struct Range {
    len: u64,
    skip: u64,
    left: u64,
    bytes: Vec<u8>,
}

impl Range {
    fn new(start: u64, len: u64) -> Self {
        Self {
            len: 0,
            skip: start,
            left: len,
            bytes: Vec::new(),
        }
    }
}

impl Write for Range {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.len += bytes.len() as u64;
        let skipped = self.skip.min(bytes.len() as u64) as usize;
        self.skip -= skipped as u64;
        let selected = self.left.min((bytes.len() - skipped) as u64) as usize;
        self.bytes
            .extend_from_slice(&bytes[skipped..skipped + selected]);
        self.left -= selected as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<S: Hashed<Digest = [u8; 32]>> Get<Cid<S>> for KvCas<S>
where
    Cid<S>: Send + Sync,
{
    fn get_unchecked(&self, key: &Cid<S>) -> Result<Option<Bytes>, Error> {
        self.compression.require(Op::Get)?;
        if !self.compression.is_identity() {
            let mut bytes = Vec::new();
            return Ok(self.decode(key, &mut bytes)?.map(|_| bytes.into()));
        }
        self.kv.get(self.key(key).as_bytes()).map_err(backend)
    }

    fn size_unchecked(&self, key: &Cid<S>) -> Result<Option<u64>, Error> {
        self.compression.require(Op::Get)?;
        if !self.compression.is_identity() {
            let mut count = Range::new(0, 0);
            return Ok(self.decode(key, &mut count)?.map(|_| count.len));
        }
        self.kv.size(self.key(key).as_bytes()).map_err(backend)
    }

    fn get_range_unchecked(
        &self,
        key: &Cid<S>,
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, Error> {
        self.compression.require(Op::Get)?;
        if !self.compression.is_identity() {
            let mut range = Range::new(start, len);
            return Ok(self.decode(key, &mut range)?.map(|_| range.bytes.into()));
        }
        self.kv
            .get_range(self.key(key).as_bytes(), start, len)
            .map_err(backend)
    }

    /// The bytes under `key`, checked.
    fn get(&self, key: &Cid<S>) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact(key)?.map(|fact| fact.bytes().clone()))
    }
}

impl Get for KvCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.compression.require(Op::Get)?;
        key.raw_blake3()
            .map_or(Ok(None), |key| self.get_unchecked(&key))
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        self.compression.require(Op::Get)?;
        key.raw_blake3()
            .map_or(Ok(None), |key| self.size_unchecked(&key))
    }

    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.compression.require(Op::Get)?;
        key.raw_blake3()
            .map_or(Ok(None), |key| self.get_range_unchecked(&key, start, len))
    }

    /// The bytes under `key`, checked.
    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact(key)?.map(|fact| fact.bytes().clone()))
    }
}

impl AsyncGet for KvCas {
    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        Box::pin(async move {
            self.compression.require(Op::Get)?;
            let Some(key) = key.raw_blake3() else {
                return Ok(None);
            };
            let key = self.key(&key);
            if !self.compression.is_identity() {
                let Some(bytes) = self.kv.aget(key.as_bytes()).await.map_err(backend)? else {
                    return Ok(None);
                };
                let mut count = Range::new(0, 0);
                self.compression.decode_bytes(&bytes, &mut count)?;
                return Ok(Some(count.len));
            }
            self.kv.asize(key.as_bytes()).await.map_err(backend)
        })
    }

    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            self.compression.require(Op::Get)?;
            let Some(key) = key.raw_blake3() else {
                return Ok(None);
            };
            let key = self.key(&key);
            if !self.compression.is_identity() {
                let Some(bytes) = self.kv.aget(key.as_bytes()).await.map_err(backend)? else {
                    return Ok(None);
                };
                let mut range = Range::new(start, len);
                self.compression.decode_bytes(&bytes, &mut range)?;
                return Ok(Some(range.bytes.into()));
            }
            self.kv
                .aget_range(key.as_bytes(), start, len)
                .await
                .map_err(backend)
        })
    }

    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            self.compression.require(Op::Get)?;
            let Some(key) = key.raw_blake3() else {
                return Ok(None);
            };
            let key = self.key(&key);
            let Some(bytes) = self.kv.aget(key.as_bytes()).await.map_err(backend)? else {
                return Ok(None);
            };
            if !self.compression.is_identity() {
                let mut decoded = Vec::new();
                self.compression.decode_bytes(&bytes, &mut decoded)?;
                return Ok(Some(decoded.into()));
            }
            Ok(Some(bytes))
        })
    }

    /// The bytes under `key`, checked.
    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move { Ok(self.aget_fact(key).await?.map(|fact| fact.bytes().clone())) })
    }
}

impl<S: Hashed<Digest = [u8; 32]>> Put<Cid<S>> for KvCas<S> {
    fn put(&self, bytes: Bytes) -> Result<Cid<S>, Error> {
        let cid = Cid::<S>::of(&bytes);
        self.kv
            .put_new(self.key(&cid).as_bytes(), self.compression.encode(bytes)?)
            .map_err(backend)?;
        Ok(cid)
    }
}

impl Put for KvCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        Ok(Put::<Blake3>::put(self, bytes)?.into())
    }

    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        parallel(&values, self.kv.parallelism(KvOp::PutNew), |bytes| {
            self.put(bytes.clone())
        })
    }
}

impl AsyncPut for KvCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            let cid = Blake3::of(&bytes);
            let key = self.key(&cid);
            self.kv
                .aput_new(key.as_bytes(), self.compression.encode(bytes)?)
                .await
                .map_err(backend)?;
            Ok(cid.into())
        })
    }
}

impl Cas for KvCas {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        self.compression.require(Op::Get)?;
        key.raw_blake3()
            .map_or(Ok(false), |key| self.contains(&key))
    }

    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        let has = parallel(keys, self.kv.parallelism(KvOp::Get), |key| self.has(key))?;
        let pairs = keys.iter().zip(has);
        Ok(pairs
            .filter_map(|(key, has)| (!has).then_some(*key))
            .collect())
    }

    /// Erases through [`Kv::erase`], as many at once as [`Kv::parallelism`] says.
    ///
    /// Reaches only this store's representation: a block also stored with
    /// another [`Compression`] in the same key-value store stays there.
    fn erase(&self, keys: &[Blake3]) -> Result<(), Error> {
        self.compression.require(Op::Erase)?;
        parallel(keys, self.kv.parallelism(KvOp::Erase), |key| {
            self.kv.erase(self.key(key).as_bytes()).map_err(backend)
        })
        .map(drop)
    }

    /// Reads that overlap can each hold a block when `max_bytes` runs out.
    #[cfg(feature = "batch")]
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        let left = AtomicU64::new(max_bytes);
        parallel(keys, self.kv.parallelism(KvOp::Get), |key| {
            let fact = self.get_fact_unchecked(key)?;
            let len = fact.as_ref().map_or(0, |fact| fact.bytes().len() as u64);
            left.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(len)
            })
            .map_err(|_| Error::ByteLimit)?;
            Ok(fact)
        })
    }

    /// The name, key prefix, backend info, and any compression settings.
    fn info(&self) -> Result<Value, Error> {
        self.compression.require(Op::Get)?;
        let name = Value::String("kv".into());
        let prefix = Value::String(self.prefix.as_str().into());
        let kv = self.kv.info().map_err(backend)?;
        Ok(match &self.compression.codec {
            None => map([("name", name), ("prefix", prefix), ("kv", kv)]),
            Some(Codec::Zstd { level }) => map([
                ("name", name),
                ("prefix", prefix),
                ("kv", kv),
                ("compression", Value::String("zstd".into())),
                ("level", Value::Integer((*level).into())),
            ]),
            Some(Codec::Deflate { level }) => map([
                ("name", name),
                ("prefix", prefix),
                ("kv", kv),
                ("compression", Value::String("deflate".into())),
                ("level", Value::Integer((*level).into())),
            ]),
            Some(Codec::Gzip { level }) => map([
                ("name", name),
                ("prefix", prefix),
                ("kv", kv),
                ("compression", Value::String("gzip".into())),
                ("level", Value::Integer((*level).into())),
            ]),
            Some(Codec::Brotli { level }) => map([
                ("name", name),
                ("prefix", prefix),
                ("kv", kv),
                ("compression", Value::String("br".into())),
                ("level", Value::Integer((*level).into())),
            ]),
        })
    }

    fn stats(&self) -> Result<Value, Error> {
        self.compression.require(Op::Get)?;
        self.kv.stats().map_err(backend)
    }

    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        self.put_stream(&cid, &mut reader.take(len), len)?;
        Ok(cid.into())
    }

    fn get_to(&self, key: &Cid, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        self.compression.require(Op::Get)?;
        let Some(cid) = key.raw_blake3() else {
            return Ok(None);
        };
        self.read_block(&cid, writer)
    }

    fn aput_from<'a>(
        &'a self,
        cid: Blake3,
        stream: ByteStream<'static>,
        len: u64,
    ) -> CasFuture<'a, Cid> {
        Box::pin(async move {
            if !self.compression.is_identity() {
                return Err(Op::Put.unsupported());
            }
            // The last chunk is withheld unless the bytes match, so the store
            // never completes a write of other bytes.
            let mut checked = Checked::new(stream, expected(&cid, len));
            // A store may commit an empty value without reading the stream,
            // so check that it is empty and ends first.
            if len == 0 {
                checked
                    .finish()
                    .await
                    .map_err(|source| match checked.failure() {
                        Some(VerifyError::Mismatch { .. }) => corrupt(),
                        _ => Error::Io { source },
                    })?;
            }
            let lent = Lent::new(checked);
            let key = self.key(&cid);
            let result = self
                .kv
                .aput_new_from(key.as_bytes(), Box::pin(lent.clone()), len)
                .await;
            // The store is done with the stream, even if it still holds it.
            let mut checked = lent.take().expect("only this write takes the stream back");
            match result {
                // A store that finds the block may stop reading. Read and
                // check the rest anyway, so that success shows the caller had
                // the bytes rather than only their CID.
                Ok(_) => match checked.finish().await {
                    Ok(()) => Ok(cid.into()),
                    Err(_) if matches!(checked.failure(), Some(VerifyError::Mismatch { .. })) => {
                        Err(corrupt())
                    }
                    Err(source) => Err(Error::Io { source }),
                },
                // As `put_from`: the store failed as asked, unless it reports
                // a further failure.
                Err(covalence_kv_trait::Error::Io { .. })
                    if matches!(checked.failure(), Some(VerifyError::Mismatch { .. })) =>
                {
                    Err(corrupt())
                }
                Err(error) => Err(backend(error)),
            }
        })
    }

    fn aget_stream<'a>(
        &'a self,
        key: &'a Cid,
    ) -> CasFuture<'a, Option<(u64, ByteStream<'static>)>> {
        Box::pin(async move {
            if !self.compression.is_identity() {
                return Err(Op::Get.unsupported());
            }
            let Some(cid) = key.raw_blake3() else {
                return Ok(None);
            };
            let key = self.key(&cid);
            let found = self.kv.aget_stream(key.as_bytes()).await;
            let Some((len, stream)) = found.map_err(backend)? else {
                return Ok(None);
            };
            let checked: ByteStream<'static> = Box::pin(Checked::new(stream, expected(&cid, len)));
            Ok(Some((len, checked)))
        })
    }
}
