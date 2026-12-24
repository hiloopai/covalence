//! Ordered raw blocks and a digest of the file they form.

use std::{
    future::poll_fn,
    io::{self, Read},
    num::NonZeroUsize,
    sync::Arc,
};

use covalence_blob_verify::{Expected, HashFn, Verifier, VerifyingReader};
use covalence_cas_trait::{AsyncGet, AsyncGetExt, AsyncPut, Cas, Get, GetExt, Put};
use covalence_lib_cid::{Blake3, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::Snafu;
use futures_util::future::try_join_all;

use crate::{aput_verified, put_many_verified, put_verified};

/// An invalid manifest, failed check or I/O failure.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The manifest, block size or byte range is invalid.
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
    layout: Layout,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Layout {
    blocks: Arc<[Blake3]>,
    block_size: Option<usize>,
}

impl ChunkedFile {
    /// The default DRISL tag, for files with unspecified block lengths.
    pub const TAG: &'static str = "covalence.chunked-file.v1";
    /// The DRISL tag for files with a fixed block size.
    pub const FIXED_TAG: &'static str = "covalence.chunked-file.v2";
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
            layout: Layout {
                blocks: blocks.into(),
                block_size: None,
            },
        })
    }

    /// Opt into a v2 manifest with fixed-size blocks except for the last one.
    ///
    /// Use the size passed to [`Self::store`]. This checks the block count,
    /// not the bytes. Older readers only accept the default v1 format.
    pub fn with_block_size(mut self, block_size: usize) -> Result<Self, Error> {
        if block_count(self.size(), block_size)? != self.layout.blocks.len() {
            return Err(invalid("block size is inconsistent with block count"));
        }
        self.layout.block_size = Some(block_size);
        Ok(self)
    }

    /// The fixed block size in bytes, or `None` for v1 manifests.
    pub fn block_size(&self) -> Option<usize> {
        self.layout.block_size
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
        &self.layout.blocks
    }

    /// Build the versioned DRISL record, preserving native links and digest bytes.
    pub fn to_value(&self) -> Value {
        let mut fields = std::collections::BTreeMap::new();
        let tag = match self.layout.block_size {
            Some(size) => {
                fields.insert("block_size".into(), Value::Integer(size as i64));
                Self::FIXED_TAG
            }
            None => Self::TAG,
        };
        let blocks = self
            .layout
            .blocks
            .iter()
            .map(|&cid| Value::Link(cid.into()))
            .collect();
        fields.insert("type".into(), Value::String(tag.into()));
        fields.insert("size".into(), Value::Integer(self.size() as i64));
        fields.insert(
            "sha256".into(),
            Value::Bytes(Bytes::copy_from_slice(self.sha256())),
        );
        fields.insert("blocks".into(), Value::List(blocks));
        Value::Map(fields)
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
        let block_size = match (tag.as_str(), fields.remove("block_size")) {
            (Self::TAG, None) => None,
            (Self::FIXED_TAG, Some(Value::Integer(n))) => {
                Some(usize::try_from(n).map_err(|_| invalid("invalid block size"))?)
            }
            _ => return Err(invalid("invalid chunked file version or block size")),
        };
        if !fields.is_empty() || size < 0 || links.len() > Self::MAX_BLOCKS {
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
        let file = Self::new(size as u64, sha256, blocks)?;
        match block_size {
            Some(n) => file.with_block_size(n),
            None => Ok(file),
        }
    }

    /// Store a binary source in one pass and return its verified manifest.
    ///
    /// Combine short reads into full blocks except for the last one. Check EOF
    /// with one extra byte. Each write must return the exact raw BLAKE3 CID.
    /// Failure may leave blocks in the store. Publish the v1 manifest separately,
    /// or call [`Self::with_block_size`] first to record the layout for range reads.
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

    /// Read `[start, end)` into memory, checking block CIDs and lengths, not SHA-256.
    ///
    /// Requires `start <= end <= size`. Empty ranges fetch nothing. A fixed
    /// layout fetches only intersecting blocks (in batches with the `batch`
    /// feature). For v1, scan from the beginning through the requested end.
    pub fn read_range(
        &self,
        client: &(impl Cas + ?Sized),
        start: u64,
        end: u64,
    ) -> Result<Bytes, Error> {
        let mut range = RangeRead::new(self, start, end)?;
        while let Some(blocks) = range.pending() {
            #[cfg(feature = "batch")]
            if let Some(n) = self.layout.block_size
                && blocks.len() > 1
            {
                let limit = (self.size() - range.offset).min((blocks.len() * n) as u64);
                for fact in batch(client, blocks, limit)? {
                    range.accept(fact)?;
                }
                continue;
            }
            for &cid in blocks {
                range.accept(client.get_fact(&cid.into())?)?;
            }
        }
        Ok(range.output.into())
    }

    /// As [`Self::read_range`], fetching up to 16 intersecting blocks concurrently.
    pub async fn read_range_async(
        &self,
        client: &(impl AsyncGet + ?Sized),
        start: u64,
        end: u64,
    ) -> Result<Bytes, Error> {
        let mut range = RangeRead::new(self, start, end)?;
        while let Some(blocks) = range.pending() {
            let reads = blocks
                .iter()
                .map(|&cid| async move { client.aget_fact(&cid.into()).await });
            for fact in try_join_all(reads).await? {
                range.accept(fact)?;
            }
        }
        Ok(range.output.into())
    }

    /// Start an independent, lazy read with a whole-file verifier.
    pub fn reader(&self) -> FileReader {
        FileReader {
            layout: self.layout.clone(),
            check: Verifier::new(self.expected),
            next: Some(0),
        }
    }
}

impl Layout {
    // Both streaming and range reads receive CID-checked facts in manifest order.
    fn block(&self, index: usize, remaining: u64, fact: Option<Fact>) -> Result<Bytes, Error> {
        let fact = fact.ok_or(Error::Missing {
            cid: self.blocks[index],
        })?;
        let bytes = fact.bytes();
        let len = bytes.len() as u64;
        let valid = match self.block_size {
            Some(n) => len == remaining.min(n as u64),
            None => {
                (1..=ChunkedFile::MAX_BLOCK_SIZE).contains(&bytes.len())
                    && len <= remaining
                    && fits(remaining - len, self.blocks.len() - index - 1)
            }
        };
        if !valid {
            return Err(Error::Length);
        }
        Ok(bytes.clone())
    }
}

#[cfg(feature = "batch")]
fn batch(
    client: &(impl Cas + ?Sized),
    blocks: &[Blake3],
    limit: u64,
) -> Result<Vec<Option<Fact>>, Error> {
    use covalence_cas_trait::CasExt;
    let keys: Vec<_> = blocks.iter().copied().map(Into::into).collect();
    client.get_facts(&keys, limit).map_err(|error| match error {
        covalence_cas_trait::Error::ByteLimit => Error::Length,
        e => e.into(),
    })
}

// Both fetch paths advance in file order. Keep absolute offsets in u64 even on wasm32.
struct RangeRead<'a> {
    file: &'a ChunkedFile,
    start: u64,
    end: u64,
    index: usize,
    offset: u64,
    output: Vec<u8>,
}

impl<'a> RangeRead<'a> {
    fn new(file: &'a ChunkedFile, start: u64, end: u64) -> Result<Self, Error> {
        if start > end || end > file.size() {
            return Err(invalid("expected start <= end <= file size"));
        }
        let mut output = Vec::new();
        let len = usize::try_from(end - start).map_err(|_| invalid("range too large"))?;
        output
            .try_reserve_exact(len)
            .map_err(|_| invalid("range too large"))?;
        let (index, offset) = match file.block_size() {
            Some(n) => (start / n as u64, start - start % n as u64),
            None => (0, 0),
        };
        Ok(Self {
            file,
            start,
            end,
            index: index as usize,
            offset,
            output,
        })
    }

    fn pending(&self) -> Option<&'a [Blake3]> {
        if self.start == self.end || self.offset >= self.end {
            return None;
        }
        let stop = match self.file.block_size() {
            Some(n) => (self.end.div_ceil(n as u64) as usize).min(self.index + 16),
            None => self.index + 1,
        };
        Some(&self.file.blocks()[self.index..stop])
    }

    fn accept(&mut self, fact: Option<Fact>) -> Result<(), Error> {
        let bytes = self
            .file
            .layout
            .block(self.index, self.file.size() - self.offset, fact)?;
        let next = self.offset + bytes.len() as u64;
        self.index += 1;
        if next > self.start {
            let from = self.start.saturating_sub(self.offset) as usize;
            let to = (self.end.min(next) - self.offset) as usize;
            self.output.extend_from_slice(&bytes[from..to]);
        }
        self.offset = next;
        Ok(())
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
    layout: Layout,
    check: Verifier,
    next: Option<usize>,
}

impl FileReader {
    /// Fetch and check the next block, returning `None` at EOF.
    pub fn next_block(&mut self, client: &(impl Get + ?Sized)) -> Result<Option<Bytes>, Error> {
        let Some(cid) = self.pending()? else {
            return Ok(None);
        };
        self.accept(client.get_fact(&cid.into())).map(Some)
    }

    /// Check the next window of file blocks in order. An empty window means EOF.
    ///
    /// Prefetch at most `window` blocks and never a whole multi-block file.
    /// Any failure stops the reader and discards this window.
    #[cfg(feature = "batch")]
    pub fn next_batch(
        &mut self,
        client: &(impl Cas + ?Sized),
        window: NonZeroUsize,
    ) -> Result<Vec<Bytes>, Error> {
        let Some(index) = self.next else {
            return Ok(Vec::new());
        };
        let count = window
            .get()
            .min(self.layout.blocks.len().saturating_sub(1))
            .min(self.layout.blocks.len() - index);
        if count < 2 {
            return Ok(self.next_block(client)?.into_iter().collect());
        }
        let limit = self
            .check
            .remaining()
            .min(count as u64 * ChunkedFile::MAX_BLOCK_SIZE as u64);
        let facts = batch(client, &self.layout.blocks[index..index + count], limit)
            .inspect_err(|_| self.next = None)?;
        facts
            .into_iter()
            .map(|fact| self.accept(Ok(fact)))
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
        self.accept(client.aget_fact(&cid.into()).await).map(Some)
    }

    fn pending(&mut self) -> Result<Option<Blake3>, Error> {
        let Some(index) = self.next else {
            return Ok(None);
        };
        if self.layout.blocks.is_empty() {
            self.next = None;
            self.check.finish()?;
            return Ok(None);
        }
        Ok(Some(self.layout.blocks[index]))
    }

    fn accept(
        &mut self,
        fact: Result<Option<Fact>, covalence_cas_trait::Error>,
    ) -> Result<Bytes, Error> {
        let index = self.next.take().expect("pending block");
        let bytes = self.layout.block(index, self.check.remaining(), fact?)?;
        self.check.update(&bytes)?;
        let next = index + 1;
        if next == self.layout.blocks.len() {
            self.check.finish()?;
        } else {
            self.next = Some(next);
        }
        Ok(bytes)
    }
}
