use std::{
    io::{self, Write},
    ops::Range,
};

use bao_tree::io::{
    BaoContentItem,
    outboard::PreOrderMemOutboard,
    sync::{DecodeResponseIter, encode_ranges_validated},
};
use bao_tree::{BaoTree, BlockSize, ChunkNum, ChunkRanges};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

use crate::{Blake3, Cid, Fact};

/// Why a checked interval could not be constructed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The interval is reversed or lies outside the checked extent or parent interval.
    #[snafu(display("invalid byte interval"))]
    Bounds,
    /// The proof or output exceeded the caller's byte limit.
    #[snafu(display("range verification budget exceeded"))]
    Budget,
    /// The wire evidence does not authenticate the requested bytes and extent.
    #[snafu(display("invalid range proof"))]
    Proof,
}

/// Untrusted Iroh proof bytes and the claimed length supplied by a provider.
#[derive(Clone, Debug)]
pub struct IrohProof {
    /// Unauthenticated object length.
    pub len: u64,
    /// The headerless Bao response for the requested interval and right edge.
    pub bytes: Bytes,
}

/// In-memory Iroh outboard over a whole checked flat BLAKE3 block.
pub struct IrohOutboard {
    fact: Fact<Blake3>,
    outboard: PreOrderMemOutboard,
}

impl IrohOutboard {
    /// Build the outboard if its hash pairs fit the configured byte bound.
    pub fn new(fact: Fact<Blake3>, max_outboard_bytes: usize) -> Result<Self, Error> {
        let groups = fact.bytes().len().div_ceil(16 * 1024);
        if groups.saturating_sub(1) > max_outboard_bytes / 64 {
            return Err(Error::Budget);
        }
        let outboard = PreOrderMemOutboard::create(fact.bytes(), BlockSize::from_chunk_log(4));
        if outboard.root.as_bytes() != fact.claim().digest() {
            return Err(Error::Proof);
        }
        Ok(Self { fact, outboard })
    }

    /// The whole BLAKE3 fact from which this outboard was built.
    pub fn fact(&self) -> &Fact<Blake3> {
        &self.fact
    }

    /// Produce a bounded proof for the range, including the authenticated right edge.
    ///
    /// For a request beyond EOF, produce only the right edge so the client
    /// can authenticate the extent before rejecting the request.
    pub fn prove(&self, range: Range<u64>, max_bytes: usize) -> Result<IrohProof, Error> {
        let len = self.fact.bytes().len() as u64;
        if range.start > range.end {
            return Err(Error::Bounds);
        }
        let end = ChunkNum(len.saturating_sub(1) / 1024);
        let mut ranges = ChunkRanges::from(end..);
        if !range.is_empty() && range.end <= len {
            ranges |=
                ChunkRanges::from(ChunkNum(range.start / 1024)..ChunkNum(range.end.div_ceil(1024)));
        }
        let mut spool = ProofWriter::new(max_bytes);
        let result = encode_ranges_validated(
            self.fact.bytes().as_ref(),
            &self.outboard,
            &ranges,
            &mut spool,
        );
        if spool.exceeded {
            return Err(Error::Budget);
        }
        result.map_err(|_| Error::Proof)?;
        Ok(IrohProof {
            len,
            bytes: spool.bytes.into(),
        })
    }
}

struct ProofWriter {
    limit: usize,
    bytes: Vec<u8>,
    exceeded: bool,
}

impl ProofWriter {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: Vec::new(),
            exceeded: false,
        }
    }
}

impl Write for ProofWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(total) = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .filter(|&n| n <= self.limit)
        else {
            self.exceeded = true;
            return Err(io::ErrorKind::StorageFull.into());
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

/// The exact byte length authenticated for a particular CID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    key: Cid,
    len: u64,
}

impl Extent {
    /// The CID whose byte length was checked.
    pub fn key(&self) -> Cid {
        self.key
    }

    /// The checked byte length.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the object has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Immutable bytes checked at absolute offsets under a CID and its extent.
///
/// This is a byte fact, not a codec check, proof of backend presence, or grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedRange {
    extent: Extent,
    offset: u64,
    bytes: Bytes,
}

impl CheckedRange {
    /// Obtain a checked interval from an already verified whole object.
    pub fn from_fact(fact: &Fact, range: Range<u64>) -> Result<Self, Error> {
        Self {
            extent: Extent {
                key: *fact.claim(),
                len: fact.bytes().len() as u64,
            },
            offset: 0,
            bytes: fact.bytes().clone(),
        }
        .subrange(range)
    }

    /// Obtain a contained interval, using absolute offsets and no rehash.
    pub fn subrange(&self, range: Range<u64>) -> Result<Self, Error> {
        let start = range.start.checked_sub(self.offset).ok_or(Error::Bounds)?;
        let end = range.end.checked_sub(self.offset).ok_or(Error::Bounds)?;
        if start > end || end > self.bytes.len() as u64 {
            return Err(Error::Bounds);
        }
        Ok(Self {
            extent: self.extent,
            offset: range.start,
            bytes: self.bytes.slice(start as usize..end as usize),
        })
    }

    /// The authenticated length and key of the whole object.
    pub fn extent(&self) -> Extent {
        self.extent
    }

    /// The absolute half-open interval that these bytes cover.
    pub fn interval(&self) -> Range<u64> {
        self.offset..self.offset + self.bytes.len() as u64
    }

    /// The verified bytes, with no unrequested prefix or suffix.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

/// Verify an Iroh 16 KiB-group Bao response containing the requested range and right edge.
///
/// The extent is untrusted until the final leaf opens at that exact length.
/// For an empty object the response must be empty and the CID must name empty bytes.
/// For an out-of-bounds interval, a valid edge-only proof returns [`Error::Bounds`].
/// The sum of the response and returned byte lengths must fit `max_bytes`.
pub fn verify_iroh(
    key: Blake3,
    len: u64,
    range: Range<u64>,
    proof: &[u8],
    max_bytes: usize,
) -> Result<CheckedRange, Error> {
    if range.start > range.end {
        return Err(Error::Bounds);
    }
    let outside = range.end > len;
    let checked = if outside { len..len } else { range };
    let output_len = budget(len, &checked, proof.len(), max_bytes)?;
    let mut chunks = chunks(&checked);
    chunks |= edge(len);
    let bytes = decode(
        key,
        BaoTree::new(len, BlockSize::from_chunk_log(4)),
        &chunks,
        proof,
        &checked,
        true,
        output_len,
    )?;
    if outside {
        return Err(Error::Bounds);
    }
    Ok(checked_range(key, len, checked.start, bytes))
}

/// Verify an official Bao slice and, when separate, its right-edge slice.
///
/// Each slice includes its eight-byte size header. Supply `right_edge` as a
/// slice for the last byte unless the requested slice already covers the final
/// BLAKE3 chunk (or the object is empty). Headers alone do not prove length.
/// The sum of the input and returned byte lengths must fit `max_bytes`.
pub fn verify_bao(
    key: Blake3,
    range: Range<u64>,
    slice: &[u8],
    right_edge: Option<&[u8]>,
    max_bytes: usize,
) -> Result<CheckedRange, Error> {
    let (len, proof) = header(slice)?;
    let encoded = slice
        .len()
        .checked_add(right_edge.map_or(0, <[u8]>::len))
        .ok_or(Error::Budget)?;
    let output_len = budget(len, &range, encoded, max_bytes)?;
    let tree = BaoTree::new(len, BlockSize::ZERO);
    let in_slice = len == 0
        || range.start.min(len - 1) >= last_chunk_start(len)
        || (!range.is_empty() && range.end > last_chunk_start(len));
    if in_slice != right_edge.is_none() {
        return Err(Error::Proof);
    }
    if let Some(right_edge) = right_edge {
        let (claimed_len, edge_proof) = header(right_edge)?;
        if claimed_len != len {
            return Err(Error::Proof);
        }
        decode(key, tree, &edge(len), edge_proof, &(len..len), true, 0)?;
    }
    let mut selected = chunks(&range);
    if len != 0 && range.is_empty() {
        let position = range.start.min(len - 1);
        selected = chunks(&(position..position + 1));
    }
    let bytes = decode(key, tree, &selected, proof, &range, in_slice, output_len)?;
    Ok(checked_range(key, len, range.start, bytes))
}

fn checked_range(key: Blake3, len: u64, offset: u64, bytes: Bytes) -> CheckedRange {
    CheckedRange {
        extent: Extent {
            key: key.into(),
            len,
        },
        offset,
        bytes,
    }
}

fn budget(len: u64, range: &Range<u64>, encoded: usize, max: usize) -> Result<usize, Error> {
    if range.start > range.end {
        return Err(Error::Bounds);
    }
    if range.end > len {
        return Err(Error::Proof);
    }
    let output = usize::try_from(range.end - range.start).map_err(|_| Error::Budget)?;
    if len > i64::MAX as u64 || encoded.checked_add(output).is_none_or(|used| used > max) {
        return Err(Error::Budget);
    }
    Ok(output)
}

fn header(input: &[u8]) -> Result<(u64, &[u8]), Error> {
    let (header, rest) = input.split_first_chunk().ok_or(Error::Proof)?;
    Ok((u64::from_le_bytes(*header), rest))
}

fn chunks(range: &Range<u64>) -> ChunkRanges {
    if range.is_empty() {
        return ChunkRanges::empty();
    }
    ChunkRanges::from(ChunkNum(range.start / 1024)..ChunkNum(range.end.div_ceil(1024)))
}

fn last_chunk_start(len: u64) -> u64 {
    len.saturating_sub(1) / 1024 * 1024
}

fn edge(len: u64) -> ChunkRanges {
    ChunkRanges::from(ChunkNum(last_chunk_start(len) / 1024)..)
}

fn decode(
    key: Blake3,
    tree: BaoTree,
    chunks: &ChunkRanges,
    mut proof: &[u8],
    asked: &Range<u64>,
    right_edge: bool,
    output_len: usize,
) -> Result<Bytes, Error> {
    if tree.size() == 0 {
        return (proof.is_empty() && key == Blake3::of(&[]))
            .then(Bytes::new)
            .ok_or(Error::Proof);
    }
    let mut output = Vec::new();
    let mut next = asked.start;
    let mut last_end = None;
    for item in DecodeResponseIter::new((*key.digest()).into(), tree, &mut proof, chunks) {
        let BaoContentItem::Leaf(leaf) = item.map_err(|_| Error::Proof)? else {
            continue;
        };
        let end = leaf.offset + leaf.data.len() as u64;
        last_end = Some(end);
        let start = asked.start.max(leaf.offset);
        let stop = asked.end.min(end);
        if start < stop {
            if start != next {
                return Err(Error::Proof);
            }
            let bytes = &leaf.data[(start - leaf.offset) as usize..(stop - leaf.offset) as usize];
            if output.is_empty() {
                output
                    .try_reserve_exact(output_len)
                    .map_err(|_| Error::Budget)?;
            }
            output.extend_from_slice(bytes);
            next = stop;
        }
    }
    if !proof.is_empty()
        || output.len() != output_len
        || (right_edge && last_end != Some(tree.size()))
    {
        return Err(Error::Proof);
    }
    Ok(output.into())
}
