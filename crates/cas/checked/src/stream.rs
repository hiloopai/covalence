use std::io::{self, Write};
use std::ops::Range;

use covalence_lib_cid::range::{CheckedRange, Extent};
use covalence_lib_cid::{Blake3, Cid, Fact};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{Error, Evidence, Operation, Provider, Query};

pub use covalence_lib_cid::range::IrohProof;

/// In-memory Iroh outboard that implements the checked provider interface.
pub struct IrohOutboard(covalence_lib_cid::range::IrohOutboard);

impl IrohOutboard {
    /// Build an outboard if its hash pairs fit the configured byte limit.
    pub fn new(fact: Fact<Blake3>, max_outboard_bytes: usize) -> Result<Self, Error> {
        Ok(Self(covalence_lib_cid::range::IrohOutboard::new(
            fact,
            max_outboard_bytes,
        )?))
    }

    /// Produce a bounded proof for the range and the authenticated right edge.
    pub fn prove(&self, range: Range<u64>, max_bytes: usize) -> Result<IrohProof, Error> {
        Ok(self.0.prove(range, max_bytes)?)
    }
}

impl Provider for IrohOutboard {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        if query.key() != (*self.0.fact().claim()).into() {
            return Ok(None);
        }
        if self.0.fact().bytes().len() > query.max_bytes() {
            return Err(Error::Budget);
        }
        Ok(Some(Evidence::Fact(self.0.fact().clone().widen())))
    }

    fn prove(&self, query: &Query<'_>, range: Range<u64>) -> Result<Option<IrohProof>, Error> {
        query.authorize_for(Operation::Read)?;
        if query.key() != (*self.0.fact().claim()).into() {
            return Ok(None);
        }
        self.prove(range, query.max_bytes()).map(Some)
    }
}

/// A stream that releases only checked intervals and requires EOF for completion.
///
/// An error, a gap, a duplicate, a different extent, or extra frames prevent
/// finalization. Intervals already released remain checked byte facts.
pub struct CheckedStream<I> {
    source: I,
    key: Cid,
    extent: Option<Extent>,
    next: u64,
    failed: bool,
    eof: bool,
}

/// An authenticated extent whose entire stream was read in order through EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Complete(Extent);

impl Complete {
    /// The checked key and length of the completed stream.
    pub fn extent(&self) -> Extent {
        self.0
    }
}

impl<I: Iterator<Item = Result<CheckedRange, Error>>> CheckedStream<I> {
    /// Check an ordered interval source against the requested key.
    pub fn new(key: Cid, source: I) -> Self {
        Self {
            source,
            key,
            extent: None,
            next: 0,
            failed: false,
            eof: false,
        }
    }

    /// Certify complete coverage after reading the source to a successful EOF.
    pub fn finish(self) -> Result<Complete, Error> {
        if !self.eof || self.failed {
            return Err(Error::Incomplete);
        }
        self.extent
            .filter(|extent| extent.len() == self.next)
            .map(Complete)
            .ok_or(Error::Incomplete)
    }
}

impl<I: Iterator<Item = Result<CheckedRange, Error>>> Iterator for CheckedStream<I> {
    type Item = Result<CheckedRange, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.eof {
            return None;
        }
        let Some(item) = self.source.next() else {
            self.eof = true;
            return None;
        };
        let result = item.and_then(|interval| {
            let extent = interval.extent();
            let range = interval.interval();
            if extent.key() != self.key
                || self.extent.is_some_and(|known| known != extent)
                || range.start != self.next
                || (range.is_empty() && (!extent.is_empty() || self.extent.is_some()))
            {
                return Err(Error::Corrupt);
            }
            self.extent = Some(extent);
            self.next = range.end;
            Ok(interval)
        });
        self.failed = result.is_err();
        Some(result)
    }
}

/// Spool an async reader up to a hard memory limit and verify at EOF.
///
/// `len` is checked independently of the digest. The spool never releases a
/// prefix, and dropping the future drops its private buffer. The input must
/// already be framed (and, if applicable, decoded) by the transport.
pub async fn spool_async(
    key: Cid,
    len: u64,
    mut reader: impl AsyncRead + Unpin,
    max_bytes: usize,
) -> Result<Fact, Error> {
    if len > max_bytes as u64 {
        return Err(Error::Budget);
    }
    let mut spool = Spool::new(len as usize);
    let mut buffer = [0; 8192];
    loop {
        let remaining = (len as usize - spool.bytes.len()).saturating_add(1);
        let ask = remaining.min(buffer.len());
        let count = reader.read(&mut buffer[..ask]).await?;
        if count == 0 {
            return spool.finish(key, len);
        }
        spool.write_all(&buffer[..count]).map_err(|error| {
            if spool.exceeded() {
                Error::Corrupt
            } else {
                error.into()
            }
        })?;
    }
}

pub(crate) struct Spool {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Spool {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(crate) fn exceeded(&self) -> bool {
        self.exceeded
    }

    pub(crate) fn finish(self, key: Cid, len: u64) -> Result<Fact, Error> {
        if self.exceeded {
            return Err(Error::Budget);
        }
        if (self.bytes.len() as u64) < len {
            return Err(Error::Incomplete);
        }
        if self.bytes.len() as u64 != len {
            return Err(Error::Corrupt);
        }
        Fact::new(key, self.bytes.into()).map_err(Error::from)
    }
}

impl Write for Spool {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(total) = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .filter(|size| *size <= self.limit)
        else {
            self.exceeded = true;
            return Err(io::Error::other("spool byte limit exceeded"));
        };
        if total > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(total)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
