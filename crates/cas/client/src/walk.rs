//! Breadth-first traversal over verified block reads.

use std::collections::{HashSet, VecDeque};

use covalence_cas_trait::{AsyncGet, AsyncGetExt, Error, Get, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

/// A graph could not be completely verified under its limits.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum WalkError {
    /// Storage or block verification failed.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The underlying failure.
        source: Error,
    },
    /// A reachable block is absent.
    #[snafu(display("missing block {cid}"))]
    Missing {
        /// The original full CID.
        cid: Cid,
    },
    /// Too many distinct links were discovered.
    #[snafu(display("graph exceeds max_blocks"))]
    BlockLimit,
    /// The total size of the blocks read exceeded the limit.
    #[snafu(display("graph exceeds max_bytes"))]
    ByteLimit,
    /// A root was not a raw or DRISL BLAKE3 or SHA-256 CID.
    #[snafu(display("invalid graph root"))]
    InvalidLink,
    /// A linked record could not be decoded as BDASL.
    #[snafu(context(false), display("invalid DRISL block: {source}"))]
    InvalidDrisl {
        /// The decoding error.
        source: covalence_lib_dasl::Error,
    },
}

/// Decode a verified block for its native links, treating raw data as a leaf.
pub(crate) fn record(cid: Cid<Bdasl>, bytes: &[u8]) -> Result<Option<Value>, WalkError> {
    if cid.codec() == Codec::Drisl.code() {
        Ok(Some(Value::decode_with_profile(
            bytes,
            DecodeProfile::Bdasl,
        )?))
    } else {
        Ok(None)
    }
}

/// A breadth-first walk over native DRISL links and raw leaves.
///
/// Each full CID counts once, including its codec. Add roots before reading
/// and use the same authorized store throughout. A failed read ends the
/// walk and any blocks already returned form only a partial graph.
pub struct BlockWalk {
    pending: VecDeque<Cid<Bdasl>>,
    seen: HashSet<Cid<Bdasl>>,
    max_blocks: usize,
    remaining: u64,
}

impl BlockWalk {
    /// Limit unique CIDs including pending links and total verified bytes.
    ///
    /// The byte limit is checked after each whole-block read.
    pub fn new(max_blocks: usize, max_bytes: u64) -> Self {
        Self {
            pending: VecDeque::new(),
            seen: HashSet::new(),
            max_blocks,
            remaining: max_bytes,
        }
    }

    /// Queue one raw or DRISL BLAKE3 or SHA-256 root.
    pub fn add_root(&mut self, cid: Cid) -> Result<(), WalkError> {
        self.enqueue(cid.cast().map_err(|_| WalkError::InvalidLink)?)
    }

    fn enqueue(&mut self, cid: Cid<Bdasl>) -> Result<(), WalkError> {
        if !self.seen.contains(&cid) {
            if self.seen.len() >= self.max_blocks {
                return Err(WalkError::BlockLimit);
            }
            self.seen.insert(cid);
            self.pending.push_back(cid);
        }
        Ok(())
    }

    fn visit(
        &mut self,
        cid: Cid<Bdasl>,
        read: Result<Option<Fact>, Error>,
    ) -> Result<(Cid, Bytes), WalkError> {
        self.pending.pop_front();
        let fact = read?.ok_or(WalkError::Missing { cid: cid.into() })?;
        let data = fact.bytes();
        self.remaining = self
            .remaining
            .checked_sub(data.len() as u64)
            .ok_or(WalkError::ByteLimit)?;
        if let Some(value) = record(cid, data)? {
            for child in value.links() {
                self.enqueue(child)?;
            }
        }
        Ok((cid.into(), data.clone()))
    }

    /// Read and verify one block, or return None at the end.
    pub fn next_block(
        &mut self,
        client: &(impl Get + ?Sized),
    ) -> Result<Option<(Cid, Bytes)>, WalkError> {
        let Some(&cid) = self.pending.front() else {
            return Ok(None);
        };
        let read = client.get_fact(&cid.with_codec(Codec::Raw).into());
        self.visit(cid, read)
            .inspect_err(|_| self.pending.clear())
            .map(Some)
    }

    /// Verify up to `window` pending blocks in breadth-first order, including raw leaves.
    ///
    /// Enforce the walk's remaining byte budget on the batch. Failure discards
    /// this window and ends the walk. An empty window means the walk is complete.
    #[cfg(feature = "batch")]
    pub fn next_batch(
        &mut self,
        client: &(impl covalence_cas_trait::Cas + ?Sized),
        window: std::num::NonZeroUsize,
    ) -> Result<Vec<(Cid, Bytes)>, WalkError> {
        use covalence_cas_trait::CasExt;

        let keys: Vec<_> = self
            .pending
            .iter()
            .take(window.get())
            .map(|cid| cid.with_codec(Codec::Raw).into())
            .collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let facts = client.get_facts(&keys, self.remaining).map_err(|error| {
            self.pending.clear();
            match error {
                Error::ByteLimit => WalkError::ByteLimit,
                e => e.into(),
            }
        })?;
        facts
            .into_iter()
            .map(|fact| {
                self.visit(self.pending[0], Ok(fact))
                    .inspect_err(|_| self.pending.clear())
            })
            .collect()
    }

    /// Read and verify one block asynchronously, or return None at the end.
    pub async fn anext(
        &mut self,
        client: &(impl AsyncGet + ?Sized),
    ) -> Result<Option<(Cid, Bytes)>, WalkError> {
        let Some(&cid) = self.pending.front() else {
            return Ok(None);
        };
        let read = client.aget_fact(&cid.with_codec(Codec::Raw).into()).await;
        self.visit(cid, read)
            .inspect_err(|_| self.pending.clear())
            .map(Some)
    }
}
