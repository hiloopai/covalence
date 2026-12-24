//! Ordered raw blocks and a digest of the file they form.

use std::{
    future::poll_fn,
    io::{self, Read},
    num::NonZeroUsize,
    sync::Arc,
};

use covalence_blob_verify::{Expected, HashFn, Verifier, VerifyingReader};
use covalence_cas_trait::{AsyncGet, AsyncGetExt, AsyncPut, Get, GetExt, Put, map};
use covalence_lib_cid::{Blake3, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::Snafu;

use crate::{aput_verified, put_many_verified, put_verified};

/// An invalid manifest, failed check or I/O failure.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The manifest or requested block size is invalid.
    #[snafu(display("{reason}"))]
    Invalid {
        /// The constraint that was violated.
        reason: &'static str,
    },
    /// A block length is impossible for the declared file size.
    #[snafu(display("block length is inconsistent with the manifest"))]
    Length,
    /// The bytes disagree with the declared file length or SHA-256.
    #[snafu(context(false), display("{source}"))]
    Check {
        /// The failed whole-file check.
        source: covalence_blob_verify::Error,
    },
    /// A referenced block was absent.
    #[snafu(display("missing file block {cid}"))]
    Missing {
        /// The required raw block.
        cid: Blake3,
    },
    /// A store operation or a block integrity check failed.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The store or verification error.
        source: covalence_cas_trait::Error,
    },
    /// Reading the source failed.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The source error.
        source: io::Error,
    },
}

fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

/// An immutable manifest of independently addressed blocks in file order.
///
/// The size and SHA-256 describe the concatenation of the blocks. A link
/// can appear more than once. Empty files have no links.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChunkedFile {
    expected: Expected,
    blocks: Arc<[Blake3]>,
}

impl ChunkedFile {
    /// The type and version in the DRISL map.
    pub const TAG: &'static str = "covalence.chunked-file.v1";
    /// Maximum byte length of a block.
    pub const MAX_BLOCK_SIZE: usize = 4 << 20;
    /// Maximum number of links, counting repeats.
    pub const MAX_BLOCKS: usize = 65_536;

    /// Check the shape of a manifest without reading any blocks.
    pub fn new(size: u64, sha256: [u8; 32], blocks: Vec<Blake3>) -> Result<Self, Error> {
        if !fits(size, blocks.len()) {
            return Err(invalid("file size is inconsistent with block count"));
        }
        Ok(Self {
            expected: Expected::new(size, HashFn::Sha256, sha256),
            blocks: blocks.into(),
        })
    }

    /// The byte length of the whole file.
    pub fn size(&self) -> u64 {
        self.expected.size()
    }

    /// The SHA-256 digest of the whole file.
    pub fn sha256(&self) -> &[u8; 32] {
        self.expected.digest()
    }

    /// Raw BLAKE3 links in file order.
    pub fn blocks(&self) -> &[Blake3] {
        &self.blocks
    }

    /// Build the versioned DRISL record, preserving native links and digest bytes.
    pub fn to_value(&self) -> Value {
        map([
            ("type", Value::String(Self::TAG.into())),
            ("size", Value::Integer(self.size() as i64)),
            (
                "sha256",
                Value::Bytes(Bytes::copy_from_slice(self.sha256())),
            ),
            (
                "blocks",
                Value::List(
                    self.blocks
                        .iter()
                        .map(|cid| Value::Link((*cid).into()))
                        .collect(),
                ),
            ),
        ])
    }

    /// Read a decoded manifest, rejecting unknown fields, versions and link kinds.
    pub fn from_value(value: Value) -> Result<Self, Error> {
        let Value::Map(mut fields) = value else {
            return Err(invalid("expected a file record"));
        };
        let (
            Some(Value::String(tag)),
            Some(Value::Integer(size)),
            Some(Value::Bytes(digest)),
            Some(Value::List(links)),
        ) = (
            fields.remove("type"),
            fields.remove("size"),
            fields.remove("sha256"),
            fields.remove("blocks"),
        )
        else {
            return Err(invalid("invalid chunked file fields"));
        };
        if tag != Self::TAG || !fields.is_empty() || size < 0 || links.len() > Self::MAX_BLOCKS {
            return Err(invalid("invalid chunked file manifest"));
        }
        let sha256 = digest
            .as_ref()
            .try_into()
            .map_err(|_| invalid("expected a 32-byte SHA-256 digest"))?;
        let blocks = links
            .into_iter()
            .map(|value| {
                let Value::Link(cid) = value else {
                    return Err(invalid("expected a block link"));
                };
                Blake3::try_from(cid).map_err(|_| invalid("expected a raw BLAKE3 block link"))
            })
            .collect::<Result<_, _>>()?;
        Self::new(size as u64, sha256, blocks)
    }

    /// Store a binary source in one pass and return its verified manifest.
    ///
    /// Combine short reads into full blocks except for the last one. Check EOF
    /// with one extra byte. Each write must return the exact raw BLAKE3 CID.
    /// Failure may leave blocks in the store. Publish the manifest separately.
    pub fn store(
        client: &(impl Put + ?Sized),
        source: &mut (impl Read + ?Sized),
        size: u64,
        sha256: [u8; 32],
        block_size: usize,
    ) -> Result<Self, Error> {
        Self::store_batches(client, source, size, sha256, block_size, NonZeroUsize::MIN)
    }

    /// As [`Self::store`], but pass up to `window` blocks at once to
    /// [`Put::put_many`], and hold them in memory.
    ///
    /// Stores that answer over a network then write several at the same time.
    pub fn store_batches(
        client: &(impl Put + ?Sized),
        source: &mut (impl Read + ?Sized),
        size: u64,
        sha256: [u8; 32],
        block_size: usize,
        window: NonZeroUsize,
    ) -> Result<Self, Error> {
        let count = block_count(size, block_size)?;
        let expected = Expected::new(size, HashFn::Sha256, sha256);
        let mut reader = VerifyingReader::new(source, expected).require_eof();
        let mut blocks = Vec::with_capacity(count);
        let mut end = false;
        while !end {
            let mut batch = Vec::new();
            while batch.len() < window.get() && !end {
                let len = reader.verifier().remaining().min(block_size as u64);
                let mut block = Vec::with_capacity(len as usize);
                // Even an empty stream needs an EOF probe and a digest check.
                let read = reader
                    .by_ref()
                    .take(block_size as u64)
                    .read_to_end(&mut block);
                end = read.map_err(|source| match reader.error() {
                    Some(error) => Error::from(error),
                    None => Error::Io { source },
                })? == 0;
                if !end {
                    batch.push(Bytes::from(block));
                }
            }
            if batch.len() < 2 {
                for block in batch {
                    blocks.push(put_verified(client, block)?);
                }
            } else {
                blocks.extend(put_many_verified(client, batch)?);
            }
        }
        Self::new(size, sha256, blocks)
    }

    /// Store an asynchronous stream with the same checks and layout as [`Self::store`].
    ///
    /// Source chunks may have any length. Each write completes before the
    /// next chunk is requested. A failed or cancelled upload can leave blocks.
    pub async fn astore(
        client: &(impl AsyncPut + ?Sized),
        mut source: ByteStream<'_>,
        size: u64,
        sha256: [u8; 32],
        block_size: usize,
    ) -> Result<Self, Error> {
        let count = block_count(size, block_size)?;
        let mut blocks = Vec::with_capacity(count);
        let mut check = Verifier::new(Expected::new(size, HashFn::Sha256, sha256));
        let mut buffer = Vec::new();
        while let Some(chunk) = poll_fn(|cx| source.as_mut().poll_next(cx)).await {
            let chunk = chunk?;
            check.update(&chunk)?;
            let mut part = chunk.as_ref();
            while !part.is_empty() {
                let take = part.len().min(block_size - buffer.len());
                buffer.extend_from_slice(&part[..take]);
                part = &part[take..];
                if buffer.len() == block_size && blocks.len() + 1 < count {
                    blocks.push(aput_verified(client, std::mem::take(&mut buffer).into()).await?);
                }
            }
        }
        check.finish()?;
        if !buffer.is_empty() {
            blocks.push(aput_verified(client, buffer.into()).await?);
        }
        Self::new(size, sha256, blocks)
    }

    /// Start an independent, lazy read with a whole-file verifier.
    pub fn reader(&self) -> FileReader {
        FileReader {
            blocks: self.blocks.clone(),
            check: Verifier::new(self.expected),
            next: Some(0),
        }
    }
}

fn fits(size: u64, count: usize) -> bool {
    count <= ChunkedFile::MAX_BLOCKS
        && (count as u64..=count as u64 * ChunkedFile::MAX_BLOCK_SIZE as u64).contains(&size)
}

fn block_count(size: u64, block_size: usize) -> Result<usize, Error> {
    if !(1..=ChunkedFile::MAX_BLOCK_SIZE).contains(&block_size) {
        return Err(invalid("invalid block size"));
    }
    let count = size.div_ceil(block_size as u64);
    if count > ChunkedFile::MAX_BLOCKS as u64 {
        return Err(invalid("file requires too many blocks"));
    }
    Ok(count as usize)
}

/// Read each block once in file order, stopping on the first error.
///
/// Each block must match its CID and leave room for the remaining blocks.
/// The last block is returned only after checking the complete file. Read
/// through EOF to check an empty file. Discard partial output on failure.
pub struct FileReader {
    blocks: Arc<[Blake3]>,
    check: Verifier,
    next: Option<usize>,
}

impl FileReader {
    /// Fetch and check the next block, returning `None` at EOF.
    pub fn next_block(&mut self, client: &(impl Get + ?Sized)) -> Result<Option<Bytes>, Error> {
        let Some(cid) = self.pending()? else {
            return Ok(None);
        };
        self.accept(cid, client.get_fact(&cid.into())).map(Some)
    }

    /// Check the next window of file blocks in order. An empty window means EOF.
    ///
    /// Prefetch at most `window` blocks and never a whole multi-block file.
    /// Any failure stops the reader and discards this window.
    #[cfg(feature = "batch")]
    pub fn next_batch(
        &mut self,
        client: &(impl covalence_cas_trait::Cas + ?Sized),
        window: NonZeroUsize,
    ) -> Result<Vec<Bytes>, Error> {
        use covalence_cas_trait::CasExt;

        let Some(index) = self.next else {
            return Ok(Vec::new());
        };
        let count = window
            .get()
            .min(self.blocks.len().saturating_sub(1))
            .min(self.blocks.len() - index);
        if count < 2 {
            return Ok(self.next_block(client)?.into_iter().collect());
        }
        let keys: Vec<_> = self.blocks[index..index + count]
            .iter()
            .copied()
            .map(Into::into)
            .collect();
        let limit = self
            .check
            .remaining()
            .min(count as u64 * ChunkedFile::MAX_BLOCK_SIZE as u64);
        let facts = client.get_facts(&keys, limit).map_err(|error| {
            self.next = None;
            match error {
                covalence_cas_trait::Error::ByteLimit => Error::Length,
                e => e.into(),
            }
        })?;
        facts
            .into_iter()
            .enumerate()
            .map(|(i, fact)| self.accept(self.blocks[index + i], Ok(fact)))
            .collect()
    }

    /// Fetch and check the next block asynchronously, returning `None` at EOF.
    pub async fn anext_block(
        &mut self,
        client: &(impl AsyncGet + ?Sized),
    ) -> Result<Option<Bytes>, Error> {
        let Some(cid) = self.pending()? else {
            return Ok(None);
        };
        self.accept(cid, client.aget_fact(&cid.into()).await)
            .map(Some)
    }

    fn pending(&mut self) -> Result<Option<Blake3>, Error> {
        let Some(index) = self.next else {
            return Ok(None);
        };
        if self.blocks.is_empty() {
            self.next = None;
            self.check.finish()?;
            return Ok(None);
        }
        Ok(Some(self.blocks[index]))
    }

    fn accept(
        &mut self,
        cid: Blake3,
        fact: Result<Option<Fact>, covalence_cas_trait::Error>,
    ) -> Result<Bytes, Error> {
        let next = self.next.take().expect("pending block") + 1;
        let fact = fact?.ok_or(Error::Missing { cid })?;
        let bytes = fact.bytes();
        if bytes.is_empty() || bytes.len() > ChunkedFile::MAX_BLOCK_SIZE {
            return Err(Error::Length);
        }
        self.check.update(bytes)?;
        if !fits(self.check.remaining(), self.blocks.len() - next) {
            return Err(Error::Length);
        }
        if next == self.blocks.len() {
            self.check.finish()?;
        } else {
            self.next = Some(next);
        }
        Ok(bytes.clone())
    }
}
