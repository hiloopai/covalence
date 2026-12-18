use std::{
    future::Future,
    io::{self, BufWriter, Cursor, Seek, SeekFrom, Write},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
};

use covalence_lib_cid::{Cid, Fact};
use futures::FutureExt;
use iroh_car::{CarHeader, CarWriter};
use tokio::io::AsyncWrite;

use crate::{
    CarLimits, CarV2Header, Error, FULLY_INDEXED, IndexFormat, PRAGMA,
    index::write_index,
    invalid, limit, to_iroh_cid,
    wire::{DATA_START, add, bound, varint_len},
};

/// Options for writing CARv2 data and its index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarV2WriteOptions {
    /// The index to append, or no index when absent.
    pub index: Option<IndexFormat>,
    /// Resource limits for the archive.
    pub limits: CarLimits,
}

impl Default for CarV2WriteOptions {
    fn default() -> Self {
        Self {
            index: Some(IndexFormat::default()),
            limits: CarLimits::default(),
        }
    }
}

/// A CARv2 writer that patches the envelope header on completion.
pub struct CarV2Writer<W> {
    output: W,
    v1: CarWriter<Stage>,
    stage: Stage,
    base: u64,
    prefix: u64,
    pos: u64,
    count: usize,
    records: Vec<(Cid, u64)>,
    options: CarV2WriteOptions,
    failed: bool,
}

impl<W: Write + Seek> CarV2Writer<W> {
    /// Start an archive at the current position of an empty or append-positioned destination.
    ///
    /// The roots must be nonempty. Finish the writer to finalize the archive.
    pub fn new(mut output: W, roots: &[Cid], options: &CarV2WriteOptions) -> Result<Self, Error> {
        if roots.is_empty() {
            return Err(invalid("empty roots"));
        }
        // Every root occupies at least one byte in the encoded header.
        bound(roots.len() as u64, options.limits.max_header_size, "header")?;
        let header = CarHeader::new_v1(roots.iter().map(to_iroh_cid).collect::<Result<_, _>>()?);
        let len = header.encode()?.len() as u64;
        bound(len, options.limits.max_header_size, "header")?;
        let pos = add(DATA_START, add(varint_len(len), len)?)?;
        bound(pos, options.limits.max_total_bytes, "archive data")?;
        let base = output.stream_position()?;
        add(base, pos)?;

        let stage = Stage::default();
        let mut v1 = CarWriter::new(header, stage.clone());
        let written = ready(v1.write_header())? as u64;
        if written != pos - DATA_START {
            return Err(invalid("CARv1 header length changed"));
        }
        output.write_all(&PRAGMA)?;
        output.write_all(&[0; 40])?;
        stage.drain(&mut output)?;
        Ok(Self {
            output,
            v1,
            stage,
            base,
            prefix: pos,
            pos,
            count: 0,
            records: Vec::new(),
            options: options.clone(),
            failed: false,
        })
    }

    fn section_size(&self, cid: &cid::Cid, size: usize) -> Result<u64, Error> {
        let len = add(cid.encoded_len() as u64, size as u64)?;
        bound(len, self.options.limits.max_section_size, "section")?;
        bound(len, usize::MAX as u64, "section")?;
        add(varint_len(len), len)
    }

    /// Check whether another block fits the count and framed data limits.
    ///
    /// At the count limit, return false without inspecting the block.
    /// Otherwise, a block too large even for a fresh archive with the same
    /// roots raises a limit error. This does not check the digest or index.
    pub fn fits_block(&self, cid: &Cid, size: usize) -> Result<bool, Error> {
        if self.count >= self.options.limits.max_blocks {
            return Ok(false);
        }
        let size = self.section_size(&to_iroh_cid(cid)?, size)?;
        let cap = self.options.limits.max_total_bytes;
        bound(size, cap - self.prefix, "archive data")?;
        Ok(size <= cap - self.pos)
    }

    /// Append one verified block, retaining duplicate sections in input order.
    pub fn write_fact(&mut self, fact: &Fact) -> Result<(), Error> {
        if self.failed {
            return Err(invalid("writer failed during an earlier write"));
        }
        if self.count >= self.options.limits.max_blocks {
            return Err(limit("block count"));
        }
        let cid = to_iroh_cid(fact.claim())?;
        let pos = add(self.pos, self.section_size(&cid, fact.bytes().len())?)?;
        bound(pos, self.options.limits.max_total_bytes, "archive data")?;
        add(self.base, pos)?;

        self.failed = true;
        let written = ready(self.v1.write(cid, fact.bytes()))? as u64;
        if written != pos - self.pos {
            return Err(invalid("CARv1 section length changed"));
        }
        self.stage.drain(&mut self.output)?;
        if self.options.index.is_some() {
            self.records.push((*fact.claim(), self.pos - DATA_START));
        }
        self.pos = pos;
        self.count += 1;
        self.failed = false;
        Ok(())
    }

    /// Append the index, patch the envelope, and return the flushed destination.
    pub fn finish(mut self) -> Result<W, Error> {
        if self.failed {
            return Err(invalid("writer failed during an earlier write"));
        }
        let (characteristics, index_offset) = if let Some(format) = self.options.index {
            let mut index = BufWriter::new(&mut self.output);
            write_index(&mut index, format, self.records, &self.options.limits)?;
            index.flush()?;
            (FULLY_INDEXED, self.pos)
        } else {
            (0, 0)
        };
        let end = self.output.stream_position()?;
        self.output
            .seek(SeekFrom::Start(add(self.base, PRAGMA.len() as u64)?))?;
        CarV2Header {
            characteristics,
            data_offset: DATA_START,
            data_size: self.pos - DATA_START,
            index_offset,
        }
        .write(&mut self.output)?;
        self.output.seek(SeekFrom::Start(end))?;
        self.output.flush()?;
        Ok(self.output)
    }
}

// The upstream writer requires a Send async sink. Staging a single section
// keeps the caller's synchronous destination free of that restriction.
#[derive(Clone, Default)]
struct Stage(Arc<Mutex<Vec<u8>>>);

impl Stage {
    fn lock(&self) -> io::Result<MutexGuard<'_, Vec<u8>>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("CAR staging buffer poisoned"))
    }

    fn drain(&self, output: &mut impl Write) -> io::Result<()> {
        let mut stage = self.lock()?;
        output.write_all(&stage)?;
        stage.clear();
        Ok(())
    }
}

impl AsyncWrite for Stage {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.lock()?.write(bytes))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn ready<T>(op: impl Future<Output = Result<T, iroh_car::Error>>) -> Result<T, Error> {
    op.now_or_never()
        .ok_or_else(|| invalid("in-memory CARv1 writer suspended"))?
        .map_err(Into::into)
}

/// An incremental in-memory CARv2 builder for complete response bodies.
pub struct CarV2Builder(CarV2Writer<Cursor<Vec<u8>>>);

impl CarV2Builder {
    /// Start a CARv2 buffer with the given roots.
    pub fn new(roots: &[Cid], options: &CarV2WriteOptions) -> Result<Self, Error> {
        Ok(Self(CarV2Writer::new(
            Cursor::new(Vec::new()),
            roots,
            options,
        )?))
    }

    /// Append a verified block.
    pub fn write_fact(&mut self, fact: &Fact) -> Result<(), Error> {
        self.0.write_fact(fact)
    }

    /// Finalize and return the response body.
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        Ok(self.0.finish()?.into_inner())
    }
}

/// Write verified blocks and roots to a complete in-memory CARv2 archive.
pub fn write_car_v2_to_vec(
    roots: &[Cid],
    blocks: &[Fact],
    options: &CarV2WriteOptions,
) -> Result<Vec<u8>, Error> {
    let mut builder = CarV2Builder::new(roots, options)?;
    for fact in blocks {
        builder.write_fact(fact)?;
    }
    builder.finish()
}
