//! Exchange missing blocks and verify a closure or a path from trusted roots.
//!
//! Callers choose which full CIDs may be offered, probed, read or written.
//! Presence and write receipts alone cannot establish a complete closure.

use std::collections::{HashMap, HashSet};

use covalence_cas_trait::{Cas, Error as CasError, Get, Put};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

use crate::{WalkError, walk::record};

/// Inclusive bounds for one transfer, closure or path.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Maximum number of blocks.
    pub max_blocks: usize,
    /// Maximum total payload bytes.
    pub max_bytes: u64,
    /// Maximum payload bytes in any one block.
    pub max_block_bytes: u64,
}

/// A block exchange or verification failed.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// Too many CIDs in one batch.
    #[snafu(display("batch exceeds max_offer"))]
    OfferLimit,
    /// Too many blocks in the transfer or proof.
    #[snafu(display("exceeded max_blocks"))]
    BlockLimit,
    /// Too many payload bytes in the transfer or proof.
    #[snafu(display("exceeded max_bytes"))]
    ByteLimit,
    /// One block is too large.
    #[snafu(display("block exceeds max_block_bytes"))]
    BlockByteLimit,
    /// The combined payload of one batch is too large.
    #[snafu(display("batch exceeds max_batch_bytes"))]
    BatchByteLimit,
    /// A path from a root contains too many links.
    #[snafu(display("closure exceeds max_depth"))]
    DepthLimit,
    /// An offer or a request repeats a full CID.
    #[snafu(display("duplicate block CID"))]
    Duplicate,
    /// The missing list is not an ordered subset of the offer.
    #[snafu(display("invalid missing-CID response"))]
    Selection,
    /// The payload count differs from the requested CID count.
    #[snafu(display("expected one block per requested CID"))]
    Length,
    /// A receipt differs from the expected ordered CIDs.
    #[snafu(display("incorrect block receipt"))]
    Receipt,
    /// The previous send still needs a receipt.
    #[snafu(display("previous batch has no receipt"))]
    Pending,
    /// A path does not start at the trusted root or follow an exact link.
    #[snafu(display("invalid block path"))]
    Path,
    /// A block is missing, invalid or unsupported.
    #[snafu(context(false), display("{source}"))]
    Walk {
        /// The block verification error.
        source: WalkError,
    },
    /// A store operation or digest check failed.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The underlying failure.
        source: CasError,
    },
}

fn link(cid: Cid) -> Result<Cid<Bdasl>, Error> {
    cid.cast().map_err(|_| WalkError::InvalidLink.into())
}

fn selection(offer: &[Cid], missing: &[Cid]) -> Result<(), Error> {
    let mut available = offer.iter();
    if missing.iter().any(|cid| !available.any(|key| key == cid)) {
        return Err(Error::Selection);
    }
    Ok(())
}

struct Budget {
    remaining: Limits,
    batch_bytes: u64,
}

impl Budget {
    fn proof(limits: Limits) -> Self {
        Self {
            remaining: limits,
            batch_bytes: u64::MAX,
        }
    }

    fn charge(&mut self, size: usize) -> Result<(), Error> {
        let size = size as u64;
        let left = &mut self.remaining;
        if size > left.max_block_bytes {
            return Err(Error::BlockByteLimit);
        }
        left.max_blocks = left.max_blocks.checked_sub(1).ok_or(Error::BlockLimit)?;
        left.max_bytes = left.max_bytes.checked_sub(size).ok_or(Error::ByteLimit)?;
        self.batch_bytes = self
            .batch_bytes
            .checked_sub(size)
            .ok_or(Error::BatchByteLimit)?;
        Ok(())
    }

    fn read(
        &mut self,
        store: &(impl Get + ?Sized),
        cid: Cid,
    ) -> Result<(Bytes, Option<Value>), Error> {
        let key = link(cid)?;
        if self.remaining.max_blocks == 0 {
            return Err(Error::BlockLimit);
        }
        let cap = self
            .remaining
            .max_block_bytes
            .min(self.remaining.max_bytes)
            .min(self.batch_bytes);
        let bytes = if let Some(fact) =
            store.get_retained_fact(&cid, usize::try_from(cap).unwrap_or(usize::MAX))?
        {
            self.charge(fact.bytes().len())?;
            if !fact.claim().same_multihash(&cid) {
                return Err(CasError::Mismatch.into());
            }
            fact.bytes().clone()
        } else {
            // One extra byte distinguishes an exact fit from a clipped block.
            let bytes = store
                .get_range_unchecked(&cid, 0, cap.saturating_add(1))?
                .ok_or(WalkError::Missing { cid })?;
            self.charge(bytes.len())?;
            Fact::new(cid, bytes.clone()).map_err(CasError::from)?;
            bytes
        };
        let value = record(key, &bytes)?;
        Ok((bytes, value))
    }
}

/// One endpoint of a block exchange with a cumulative payload budget.
///
/// Offers, requests and receipts use full raw or DRISL CIDs. The store
/// must acknowledge writes with the corresponding raw CIDs. Create one
/// instance per endpoint and keep it across batches.
pub struct BlockTransfer {
    max_offer: usize,
    max_batch_bytes: u64,
    remaining: Limits,
    pending: Vec<Cid>,
}

impl BlockTransfer {
    /// Bound each batch and the total number and size of transferred blocks.
    pub fn new(max_offer: usize, max_batch_bytes: u64, limits: Limits) -> Self {
        Self {
            max_offer,
            max_batch_bytes,
            remaining: limits,
            pending: Vec::new(),
        }
    }

    /// Maximum number of distinct CIDs allowed in a batch.
    pub fn max_offer(&self) -> usize {
        self.max_offer
    }

    fn validate(&self, cids: &[Cid]) -> Result<(), Error> {
        if cids.len() > self.max_offer {
            return Err(Error::OfferLimit);
        }
        let mut seen = HashSet::new();
        for &cid in cids {
            if !seen.insert(link(cid)?) {
                return Err(Error::Duplicate);
            }
        }
        Ok(())
    }

    /// Probe only the supplied CIDs and return an ordered subset.
    ///
    /// Check permission for each full CID before calling. Pass only the
    /// permitted subset to a shared store. This operation verifies no bytes.
    pub fn missing(&self, store: &(impl Cas + ?Sized), offered: &[Cid]) -> Result<Vec<Cid>, Error> {
        self.validate(offered)?;
        if offered.is_empty() {
            return Ok(Vec::new());
        }
        let missing = store.missing(offered)?;
        selection(offered, &missing)?;
        Ok(missing)
    }

    fn begin(&self, count: usize) -> Result<Budget, Error> {
        if !self.pending.is_empty() {
            return Err(Error::Pending);
        }
        if count > self.remaining.max_blocks {
            return Err(Error::BlockLimit);
        }
        Ok(Budget {
            remaining: self.remaining,
            batch_bytes: self.max_batch_bytes,
        })
    }

    /// Verify the peer's selection before reading only the requested blocks.
    ///
    /// On success the payload counts against the transfer. A nonempty batch
    /// requires an exact [receipt](Self::acknowledge) before the next send.
    pub fn send(
        &mut self,
        source: &(impl Get + ?Sized),
        offered: &[Cid],
        missing: &[Cid],
    ) -> Result<Vec<Bytes>, Error> {
        self.validate(offered)?;
        selection(offered, missing)?;
        let mut budget = self.begin(missing.len())?;
        let mut blocks = Vec::new();
        for &cid in missing {
            blocks.push(budget.read(source, cid)?.0);
        }
        self.pending.extend_from_slice(missing);
        self.remaining = budget.remaining;
        Ok(blocks)
    }

    /// Match the full CIDs of the last send in order, including their codecs.
    pub fn acknowledge(&mut self, receipt: &[Cid]) -> Result<(), Error> {
        if self.pending != receipt {
            return Err(Error::Receipt);
        }
        self.pending.clear();
        Ok(())
    }

    /// Verify the entire payload against the local request before any write.
    ///
    /// Return the original full CIDs only after checking every raw store
    /// receipt. A failed write can leave partial data and consumes the batch
    /// budget. The caller decides when to publish the received CIDs.
    pub fn receive(
        &mut self,
        target: &(impl Put + ?Sized),
        requested: &[Cid],
        blocks: Vec<Bytes>,
    ) -> Result<Vec<Cid>, Error> {
        self.validate(requested)?;
        if requested.len() != blocks.len() {
            return Err(Error::Length);
        }
        let mut budget = self.begin(requested.len())?;
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        for (&cid, data) in requested.iter().zip(&blocks) {
            budget.charge(data.len())?;
            Fact::new(cid, data.clone()).map_err(CasError::from)?;
            record(link(cid)?, data)?;
        }
        self.remaining = budget.remaining;
        let stored = target.put_many(blocks)?;
        if stored.len() != requested.len()
            || stored.iter().zip(requested).any(|(actual, cid)| {
                actual.codec() != Codec::Raw.code() || !actual.same_multihash(cid)
            })
        {
            return Err(Error::Receipt);
        }
        Ok(requested.to_vec())
    }
}

/// Verify a path from an independently trusted root and return its last block.
///
/// The path includes the root. Each subsequent full CID must be a native
/// link in its verified DRISL parent before the store is asked to read it.
/// Limits count every occurrence, including the root.
pub fn read_path(
    store: &(impl Get + ?Sized),
    root: Cid,
    path: &[Cid],
    limits: Limits,
) -> Result<Bytes, Error> {
    if path.len() > limits.max_blocks {
        return Err(Error::BlockLimit);
    }
    if path.first() != Some(&root) {
        return Err(Error::Path);
    }
    let mut budget = Budget::proof(limits);
    for pair in path.windows(2) {
        let (_, value) = budget.read(store, pair[0])?;
        if !value.is_some_and(|v| v.links().any(|cid| Cid::from(cid) == pair[1])) {
            return Err(Error::Path);
        }
    }
    Ok(budget.read(store, path[path.len() - 1])?.0)
}

/// Verify every reachable block and return distinct CIDs in child-first order.
///
/// Supply the expected roots independently. Root count and distinct full CID
/// count must each fit `max_blocks`. Count bytes once per full CID, including
/// pre-existing blocks. `max_depth` bounds edges on every path from a root.
/// An empty root list has an empty closure.
pub fn verify_closure(
    store: &(impl Get + ?Sized),
    roots: &[Cid],
    limits: Limits,
    max_depth: usize,
) -> Result<Vec<Cid>, Error> {
    struct Frame {
        cid: Cid,
        children: std::vec::IntoIter<Cid>,
        height: usize,
    }

    if roots.len() > limits.max_blocks {
        return Err(Error::BlockLimit);
    }
    let mut budget = Budget::proof(limits);
    let mut result = Vec::new();
    // Pending CIDs reserve a slot. Completed ones remember their longest
    // path to a leaf, so a later, deeper visit still checks the whole path.
    let mut heights: HashMap<_, _> = roots.iter().map(|&cid| (cid, None)).collect();
    let mut roots = roots.iter().copied();
    let mut stack: Vec<Frame> = Vec::new();
    loop {
        let next = match stack.last_mut() {
            Some(frame) => frame.children.next(),
            None => roots.next(),
        };
        let height = if let Some(cid) = next {
            let room = max_depth
                .checked_sub(stack.len())
                .ok_or(Error::DepthLimit)?;
            let Some(height) = heights[&cid] else {
                let (_, value) = budget.read(store, cid)?;
                let mut children = Vec::new();
                let mut unique = HashSet::new();
                for child in value.iter().flat_map(Value::links).map(Cid::from) {
                    if room == 0 {
                        return Err(Error::DepthLimit);
                    }
                    if unique.insert(child) {
                        heights.entry(child).or_insert(None);
                        if heights.len() > limits.max_blocks {
                            return Err(Error::BlockLimit);
                        }
                        children.push(child);
                    }
                }
                stack.push(Frame {
                    cid,
                    children: children.into_iter(),
                    height: 0,
                });
                continue;
            };
            if height > room {
                return Err(Error::DepthLimit);
            }
            height
        } else if let Some(done) = stack.pop() {
            heights.insert(done.cid, Some(done.height));
            result.push(done.cid);
            done.height
        } else {
            return Ok(result);
        };
        if let Some(parent) = stack.last_mut() {
            parent.height = parent.height.max(height + 1);
        }
    }
}
