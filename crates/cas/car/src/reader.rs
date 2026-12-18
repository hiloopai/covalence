use std::{
    collections::BTreeMap,
    io::{self, Read, Seek, SeekFrom},
};

use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;

use crate::{
    CarIndex, CarLimits, CarV2Header, Error, invalid, limit,
    wire::{self, DATA_START, Prefix, add, bound},
};

/// A forward-only reader for CARv1 and CARv2 archives.
///
/// Iterate through EOF to validate an appended index. Each yielded block has
/// been digest-checked. After an error the iterator ends.
pub struct CarStreamReader<R> {
    input: R,
    header: Option<CarV2Header>,
    roots: Vec<Cid>,
    blocks: BlockCursor,
    indexed: Vec<(Cid, u64)>,
    chunk_size: Option<u64>,
}

impl<R: Read> CarStreamReader<R> {
    /// Read the archive prefix and roots from the current input position.
    pub fn open(mut input: R, limits: &CarLimits) -> Result<Self, Error> {
        let (header, roots, pos) = match wire::prefix(&mut input, limits)? {
            Prefix::V1(roots, pos) => (None, roots, pos),
            Prefix::V2(header) => {
                skip(&mut input, header.data_offset - DATA_START)?;
                let (roots, pos) =
                    wire::v1_header(&mut (&mut input).take(header.data_size), limits)?;
                (Some(header), roots, add(header.data_offset, pos)?)
            }
        };
        Ok(Self::new(input, header, roots, pos, limits))
    }

    /// Open a CARv2 chunk of known length with one expected root.
    ///
    /// The inner header must be canonical and name only `root`. The chunk
    /// need not contain that block. Exhaust the reader to check the exact
    /// extent and validate any index. Indexed reads retain section metadata
    /// and buffer the index within its declared extent and configured limit.
    pub fn open_chunk(
        mut input: R,
        size: u64,
        root: &Cid,
        limits: &CarLimits,
    ) -> Result<Self, Error> {
        if wire::array(&mut input)? != crate::PRAGMA {
            return Err(invalid("expected CARv2"));
        }
        let header = CarV2Header::read(&mut input, limits)?;
        let end = header.data_offset + header.data_size;
        if (header.index_offset == 0 && end != size)
            || (header.index_offset != 0 && header.index_offset >= size)
        {
            return Err(invalid("invalid CARv2 data range"));
        }
        skip(&mut input, header.data_offset - DATA_START)?;
        let mut data = (&mut input).take(header.data_size);
        let (len, width) =
            wire::varint(&mut data)?.ok_or_else(|| invalid("missing CARv1 header"))?;
        bound(len, limits.max_header_size, "header")?;
        let expected = iroh_car::CarHeader::new_v1(vec![crate::to_iroh_cid(root)?]).encode()?;
        if len != expected.len() as u64 || wire::blob(&mut data, len)? != expected {
            return Err(invalid("CAR header does not match the requested root"));
        }
        let pos = header.data_offset + width + len;
        let mut reader = Self::new(input, Some(header), vec![*root], pos, limits);
        reader.chunk_size = Some(size);
        Ok(reader)
    }

    fn new(
        input: R,
        header: Option<CarV2Header>,
        roots: Vec<Cid>,
        pos: u64,
        limits: &CarLimits,
    ) -> Self {
        let end = header.map(|h| h.data_offset + h.data_size);
        Self {
            input,
            header,
            roots,
            blocks: BlockCursor::new(pos, end, *limits),
            indexed: Vec::new(),
            chunk_size: None,
        }
    }

    /// The archive version, either 1 or 2.
    pub fn version(&self) -> u8 {
        if self.header.is_some() { 2 } else { 1 }
    }

    /// The envelope header, when the archive is CARv2.
    pub fn header(&self) -> Option<&CarV2Header> {
        self.header.as_ref()
    }

    /// The root CIDs in archive order.
    pub fn roots(&self) -> &[Cid] {
        &self.roots
    }

    fn next_fact(&mut self) -> Result<Option<Fact>, Error> {
        let start = self.blocks.pos;
        let fact = self.blocks.read(&mut self.input)?;
        if let Some(header) = self.header.filter(|h| h.index_offset != 0) {
            if let Some(fact) = &fact {
                self.indexed
                    .push((*fact.claim(), start - header.data_offset));
            } else {
                skip(&mut self.input, header.index_offset - start)?;
                let data = self.blocks.start - header.data_offset..header.data_size;
                let mut limits = self.blocks.limits;
                let index = if let Some(chunk_size) = self.chunk_size {
                    let size = chunk_size - header.index_offset;
                    bound(size, limits.max_index_size, "index")?;
                    limits.max_index_size = size;
                    let mut input = (&mut self.input).take(size);
                    let index = CarIndex::read(&mut input, &limits, data)?;
                    if input.limit() != 0 {
                        return Err(invalid("truncated index"));
                    }
                    index
                } else {
                    CarIndex::read(&mut self.input, &limits, data)?
                };
                let matches = self
                    .indexed
                    .iter()
                    .filter(|(cid, offset)| index.contains(cid, *offset))
                    .count();
                validate_coverage(&header, &index, matches, self.blocks.count)?;
            }
        }
        // A bounded index read cannot itself see bytes past the chunk.
        if fact.is_none() && self.chunk_size.is_some() && self.input.read(&mut [0])? != 0 {
            return Err(invalid("trailing chunk bytes"));
        }
        Ok(fact)
    }
}

impl<R: Read> Iterator for CarStreamReader<R> {
    type Item = Result<Fact, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.blocks.done {
            return None;
        }
        let next = self.next_fact().transpose();
        self.blocks.done = !matches!(next, Some(Ok(_)));
        next
    }
}

/// A seekable CARv1 or CARv2 reader with verified block access.
///
/// Opening an indexed archive checks the index against section boundaries and
/// CIDs without reading block bodies. Lookups then use the complete CID.
pub struct CarV2Reader<R> {
    input: R,
    base: u64,
    header: Option<CarV2Header>,
    roots: Vec<Cid>,
    index: Option<CarIndex>,
    lookup: BTreeMap<Cid, u64>,
    blocks: BlockCursor,
}

impl<R: Read + Seek> CarV2Reader<R> {
    /// Read roots and validate any index, interpreting offsets from the current position.
    pub fn open(mut input: R, limits: &CarLimits) -> Result<Self, Error> {
        let base = input.stream_position()?;
        let end = input
            .seek(SeekFrom::End(0))?
            .checked_sub(base)
            .ok_or_else(|| invalid("archive starts past EOF"))?;
        input.seek(SeekFrom::Start(base))?;
        let (header, roots, pos) = match wire::prefix(&mut input, limits)? {
            Prefix::V1(roots, pos) => {
                bound(end, limits.max_total_bytes, "archive data")?;
                (None, roots, pos)
            }
            Prefix::V2(header) => {
                if header.data_offset + header.data_size > end || header.index_offset > end {
                    return Err(invalid("envelope points past EOF"));
                }
                input.seek(SeekFrom::Start(add(base, header.data_offset)?))?;
                let (roots, pos) =
                    wire::v1_header(&mut (&mut input).take(header.data_size), limits)?;
                (Some(header), roots, add(header.data_offset, pos)?)
            }
        };
        let data_end = header.map_or(end, |h| h.data_offset + h.data_size);
        let mut lookup = BTreeMap::new();
        let index = if let Some(h) = header.filter(|h| h.index_offset != 0) {
            bound(end - h.index_offset, limits.max_index_size, "index")?;
            input.seek(SeekFrom::Start(add(base, h.index_offset)?))?;
            let index = CarIndex::read(&mut input, limits, pos - h.data_offset..h.data_size)?;
            let mut cursor = pos;
            let mut count = 0;
            let mut matches = 0;
            while cursor < data_end {
                if count >= limits.max_blocks {
                    return Err(limit("block count"));
                }
                input.seek(SeekFrom::Start(add(base, cursor)?))?;
                let mut data = (&mut input).take(data_end - cursor);
                let (len, width) =
                    wire::varint(&mut data)?.ok_or_else(|| invalid("missing indexed section"))?;
                let size = add(len, width)?;
                bound(len, limits.max_section_size, "section")?;
                bound(size, data_end - cursor, "payload extent")?;
                let cid = wire::section_cid(&mut data.take(len))?;
                if index.contains(&cid, cursor - h.data_offset) {
                    matches += 1;
                    lookup.entry(cid).or_insert(cursor);
                }
                count += 1;
                cursor += size;
            }
            validate_coverage(&h, &index, matches, count)?;
            Some(index)
        } else {
            None
        };
        Ok(Self {
            input,
            base,
            header,
            roots,
            index,
            lookup,
            blocks: BlockCursor::new(pos, Some(data_end), *limits),
        })
    }

    /// The archive version, either 1 or 2.
    pub fn version(&self) -> u8 {
        if self.header.is_some() { 2 } else { 1 }
    }

    /// The envelope header, when the archive is CARv2.
    pub fn header(&self) -> Option<&CarV2Header> {
        self.header.as_ref()
    }

    /// The root CIDs in archive order.
    pub fn roots(&self) -> &[Cid] {
        &self.roots
    }

    /// The validated index, when one is present.
    pub fn index(&self) -> Option<&CarIndex> {
        self.index.as_ref()
    }

    /// Iterate over all blocks from the start of the archive, verifying each digest.
    pub fn blocks(&mut self) -> impl Iterator<Item = Result<Fact, Error>> + '_ {
        let mut blocks = self.blocks;
        std::iter::from_fn(move || {
            if blocks.done {
                return None;
            }
            let item = (|| {
                if blocks.count == 0 {
                    self.input
                        .seek(SeekFrom::Start(add(self.base, blocks.pos)?))?;
                }
                blocks.read(&mut self.input)
            })()
            .transpose();
            blocks.done = !matches!(item, Some(Ok(_)));
            item
        })
    }

    /// Get a verified block by exact CID, using the index when present.
    ///
    /// Indexed lookup takes logarithmic time in the number of distinct indexed
    /// CIDs. An archive without an index is scanned from the start.
    pub fn get_fact(&mut self, cid: &Cid) -> Result<Option<Fact>, Error> {
        if self.index.is_none() {
            for fact in self.blocks() {
                let fact = fact?;
                if fact.claim() == cid {
                    return Ok(Some(fact));
                }
            }
            return Ok(None);
        }
        let Some(&offset) = self.lookup.get(cid) else {
            return Ok(None);
        };
        self.input.seek(SeekFrom::Start(add(self.base, offset)?))?;
        let remaining = self
            .blocks
            .end
            .ok_or_else(|| invalid("missing data extent"))?
            - offset;
        let fact = wire::section(
            &mut (&mut self.input).take(remaining),
            &self.blocks.limits,
            remaining,
            0,
        )?
        .ok_or_else(|| invalid("missing indexed block"))?
        .0;
        if fact.claim() != cid {
            return Err(invalid("indexed CID changed"));
        }
        Ok(Some(fact))
    }

    /// Get verified bytes by exact CID.
    pub fn get_block(&mut self, cid: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact(cid)?.map(|fact| fact.bytes().clone()))
    }
}

#[derive(Clone, Copy)]
struct BlockCursor {
    limits: CarLimits,
    start: u64,
    pos: u64,
    end: Option<u64>,
    count: usize,
    done: bool,
}

impl BlockCursor {
    fn new(pos: u64, end: Option<u64>, limits: CarLimits) -> Self {
        Self {
            limits,
            start: pos,
            pos,
            end,
            count: 0,
            done: false,
        }
    }

    fn read(&mut self, input: &mut impl Read) -> Result<Option<Fact>, Error> {
        if self.end == Some(self.pos) {
            return Ok(None);
        }
        let remaining = self.end.unwrap_or(self.limits.max_total_bytes) - self.pos;
        // CARv1 must still distinguish exact-budget EOF from a following byte.
        let cap = self.end.map_or(remaining.saturating_add(1), |_| remaining);
        match wire::section(&mut input.take(cap), &self.limits, remaining, self.count)? {
            Some((fact, size)) => {
                self.pos += size;
                self.count += 1;
                Ok(Some(fact))
            }
            None if self.end.is_some() => Err(invalid("truncated CARv1 payload")),
            None => Ok(None),
        }
    }
}

fn skip(input: &mut impl Read, size: u64) -> Result<(), Error> {
    if io::copy(&mut input.take(size), &mut io::sink())? != size {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    Ok(())
}

fn validate_coverage(
    header: &CarV2Header,
    index: &CarIndex,
    matches: usize,
    count: usize,
) -> Result<(), Error> {
    if matches != index.len() || (header.is_fully_indexed() && matches != count) {
        return Err(invalid("index does not match CARv1 sections"));
    }
    Ok(())
}
