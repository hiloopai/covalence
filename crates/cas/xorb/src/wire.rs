use std::{
    borrow::Cow,
    collections::HashMap,
    io::{self, Read, Write},
    ops::Range,
};

use covalence_lib_data::Bytes;
use lz4_flex::frame::{FrameDecoder, FrameEncoder};

use crate::Error;

/// Maximum serialized or decoded size of a pack, in bytes.
pub const MAX_XORB_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of chunks in a pack.
pub const MAX_XORB_CHUNKS: usize = 8 * 1024;
/// Maximum decoded size of one chunk, in bytes.
pub const MAX_CHUNK_SIZE: usize = 128 * 1024;

const HEADER: usize = 8;
const FOOTER_FIXED: usize = 92;
const FOOTER_ENTRY: usize = 40;
const TRAILER: usize = 4;
const DATA_KEY: [u8; 32] = [
    102, 151, 245, 119, 91, 149, 80, 222, 49, 53, 203, 172, 165, 151, 24, 28, 157, 228, 33, 16,
    155, 235, 43, 88, 180, 208, 176, 75, 147, 173, 242, 41,
];
const NODE_KEY: [u8; 32] = [
    1, 126, 197, 199, 165, 71, 41, 150, 253, 148, 102, 102, 180, 138, 2, 230, 93, 221, 83, 111, 55,
    199, 109, 210, 248, 99, 82, 230, 74, 83, 113, 63,
];

/// Compression for an individual Xorb chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum CompressionScheme {
    /// Literal bytes.
    None = 0,
    /// One LZ4 frame.
    Lz4 = 1,
    /// Four byte lanes compressed together in one LZ4 frame.
    ByteGrouping4Lz4 = 2,
    /// Pick the smallest of the three encodings, preferring literals then LZ4 on ties.
    #[default]
    Auto = 99,
}

/// A validated eight-byte Xorb chunk header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorbChunkHeader {
    scheme: CompressionScheme,
    compressed: usize,
    uncompressed: usize,
}

impl XorbChunkHeader {
    /// Construct a header from a wire scheme and byte lengths.
    pub fn new(
        scheme: CompressionScheme,
        compressed: usize,
        uncompressed: usize,
    ) -> Result<Self, Error> {
        if uncompressed == 0
            || compressed == 0
            || scheme == CompressionScheme::Auto
            || (scheme == CompressionScheme::None && compressed != uncompressed)
        {
            return Err(Error::Invalid {
                field: "chunk header",
            });
        }
        if uncompressed > MAX_CHUNK_SIZE || compressed > 2 * MAX_CHUNK_SIZE {
            return Err(Error::Limit {
                what: "chunk length",
            });
        }
        Ok(Self {
            scheme,
            compressed,
            uncompressed,
        })
    }

    /// Encode the version, lengths and scheme in wire order.
    pub fn encode(self) -> [u8; HEADER] {
        let mut wire = [0; HEADER];
        wire[1..4].copy_from_slice(&(self.compressed as u32).to_le_bytes()[..3]);
        wire[4] = self.scheme as u8;
        wire[5..8].copy_from_slice(&(self.uncompressed as u32).to_le_bytes()[..3]);
        wire
    }

    /// Decode exactly eight bytes and validate all fields.
    pub fn decode(wire: &[u8]) -> Result<Self, Error> {
        let &[0, a, b, c, scheme, d, e, f] = wire else {
            return Err(Error::Invalid {
                field: "chunk header length or version",
            });
        };
        let scheme = match scheme {
            0 => CompressionScheme::None,
            1 => CompressionScheme::Lz4,
            2 => CompressionScheme::ByteGrouping4Lz4,
            _ => {
                return Err(Error::Invalid {
                    field: "chunk compression scheme",
                });
            }
        };
        Self::new(
            scheme,
            u32::from_le_bytes([a, b, c, 0]) as usize,
            u32::from_le_bytes([d, e, f, 0]) as usize,
        )
    }

    /// Return the wire compression scheme.
    pub fn scheme(self) -> CompressionScheme {
        self.scheme
    }

    /// Return the length of the wire payload.
    pub fn compressed_len(self) -> usize {
        self.compressed
    }

    /// Return the length of the decoded payload.
    pub fn uncompressed_len(self) -> usize {
        self.uncompressed
    }
}

/// Group bytes by their position modulo four, including any trailing bytes.
pub fn bg4_split(data: &[u8]) -> Vec<u8> {
    let mut grouped = Vec::with_capacity(data.len());
    for lane in 0..4 {
        grouped.extend(data.iter().skip(lane).step_by(4).copied());
    }
    grouped
}

/// Restore interleaved bytes from the four contiguous byte lanes.
pub fn bg4_regroup(grouped: &[u8]) -> Vec<u8> {
    let mut data = vec![0; grouped.len()];
    let mut source = grouped.iter();
    for lane in 0..4 {
        for byte in data.iter_mut().skip(lane).step_by(4) {
            *byte = *source.next().expect("one grouped byte per output byte");
        }
    }
    data
}

fn encode_frame(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut encoder = FrameEncoder::new(Vec::new());
    encoder.write_all(data)?;
    encoder.finish().map_err(|e| io::Error::from(e).into())
}

fn encode_chunk(
    data: &[u8],
    preference: CompressionScheme,
) -> Result<(XorbChunkHeader, Cow<'_, [u8]>), Error> {
    use CompressionScheme::{Auto, ByteGrouping4Lz4, Lz4};
    let mut scheme = CompressionScheme::None;
    let mut best = None::<Vec<u8>>;
    if matches!(preference, Auto | Lz4) {
        let frame = encode_frame(data)?;
        if frame.len() < data.len() {
            scheme = Lz4;
            best = Some(frame);
        }
    }
    if matches!(preference, Auto | ByteGrouping4Lz4) {
        let frame = encode_frame(&bg4_split(data))?;
        if frame.len() < best.as_ref().map_or(data.len(), Vec::len) {
            scheme = ByteGrouping4Lz4;
            best = Some(frame);
        }
    }
    let payload = best.map_or(Cow::Borrowed(data), Cow::Owned);
    Ok((
        XorbChunkHeader::new(scheme, payload.len(), data.len())?,
        payload,
    ))
}

// The frame decoder treats an UnexpectedEof while reading the next block
// marker as clean EOF. Require the marker even when output length matches.
struct StrictFrame<'a>(&'a [u8]);

impl Read for StrictFrame<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.0
            .read_exact(buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

fn decode_chunk(header: XorbChunkHeader, payload: Bytes) -> Result<Bytes, Error> {
    if header.scheme == CompressionScheme::None {
        return Ok(payload);
    }
    if !payload.starts_with(&[0x04, 0x22, 0x4d, 0x18]) {
        return Err(Error::Invalid {
            field: "LZ4 frame magic",
        });
    }
    let mut decoder = FrameDecoder::new(StrictFrame(&payload));
    let mut out = vec![0; header.uncompressed];
    decoder.read_exact(&mut out)?;
    if decoder.read(&mut [0])? != 0 || !decoder.into_inner().0.is_empty() {
        return Err(Error::Integrity {
            what: "LZ4 frame extent",
        });
    }
    if header.scheme == CompressionScheme::ByteGrouping4Lz4 {
        out = bg4_regroup(&out);
    }
    Ok(out.into())
}

fn chunk_hash(data: &[u8]) -> [u8; 32] {
    *blake3::keyed_hash(&DATA_KEY, data).as_bytes()
}

fn root_hash(chunks: &[Chunk]) -> [u8; 32] {
    let mut nodes: Vec<_> = chunks.iter().map(|c| (c.digest, c.raw.len())).collect();
    if nodes.is_empty() {
        return [0; 32];
    }
    while nodes.len() > 1 {
        let mut parents = Vec::with_capacity(nodes.len().div_ceil(2));
        let mut remaining = nodes.as_slice();
        while !remaining.is_empty() {
            let max = remaining.len().min(9);
            let end = (2..max)
                .find(|&i| remaining[i].0[24] & 3 == 0)
                .map_or(max, |i| i + 1);
            let mut hasher = blake3::Hasher::new_keyed(&NODE_KEY);
            let mut total = 0;
            for (hash, len) in &remaining[..end] {
                // Xet formats the digest as four little-endian u64 words.
                use std::fmt::Write as _;
                let mut line = String::with_capacity(80);
                for &word in hash.as_chunks::<8>().0 {
                    write!(&mut line, "{:016x}", u64::from_le_bytes(word)).unwrap();
                }
                writeln!(&mut line, " : {len}").unwrap();
                hasher.update(line.as_bytes());
                total += len;
            }
            parents.push((*hasher.finalize().as_bytes(), total));
            remaining = &remaining[end..];
        }
        nodes = parents;
    }
    nodes[0].0
}

#[derive(Debug)]
struct Chunk {
    wire: Range<usize>,
    raw: Range<usize>,
    digest: [u8; 32],
}

/// A builder that stores each distinct chunk once per pack.
pub struct XorbBuilder {
    scheme: CompressionScheme,
    data: Vec<u8>,
    chunks: Vec<Chunk>,
    by_digest: HashMap<[u8; 32], u32>,
    raw_len: usize,
}

impl XorbBuilder {
    /// Create an empty builder with the selected compression preference.
    ///
    /// Chunks use literal bytes when the selected encoding does not shrink them.
    pub fn new(scheme: CompressionScheme) -> Self {
        Self {
            scheme,
            data: Vec::new(),
            chunks: Vec::new(),
            by_digest: HashMap::new(),
            raw_len: 0,
        }
    }

    /// Add a chunk and return its index, or `None` if a fresh pack is needed.
    ///
    /// An existing chunk's index is returned even when the pack is full.
    /// A chunk rejected for capacity leaves the builder unchanged.
    pub fn push_chunk(&mut self, data: &[u8]) -> Result<Option<u32>, Error> {
        if data.is_empty() {
            return Err(Error::Invalid {
                field: "empty chunk",
            });
        }
        if data.len() > MAX_CHUNK_SIZE {
            return Err(Error::Limit {
                what: "chunk length",
            });
        }
        let digest = chunk_hash(data);
        if let Some(&index) = self.by_digest.get(&digest) {
            return Ok(Some(index));
        }
        let index = self.chunks.len();
        let raw_end = self.raw_len + data.len();
        if index == MAX_XORB_CHUNKS || raw_end > MAX_XORB_BYTES {
            return Ok(None);
        }
        let (header, payload) = encode_chunk(data, self.scheme)?;
        let wire_end = self.data.len() + HEADER + payload.len();
        if wire_end + FOOTER_FIXED + FOOTER_ENTRY * (index + 1) + TRAILER > MAX_XORB_BYTES {
            return Ok(None);
        }
        self.chunks.push(Chunk {
            wire: self.data.len()..wire_end,
            raw: self.raw_len..raw_end,
            digest,
        });
        self.by_digest.insert(digest, index as u32);
        self.raw_len = raw_end;
        self.data.extend_from_slice(&header.encode());
        self.data.extend_from_slice(&payload);
        Ok(Some(index as u32))
    }

    /// Finish the pack with a deterministic Xorb v1 footer.
    pub fn finish(mut self) -> XorbObject {
        let footer_start = self.data.len();
        let n = self.chunks.len();
        let footer_len = FOOTER_FIXED + FOOTER_ENTRY * n;
        let boundary_offset = 40 + 8 * n;
        let hash_offset = boundary_offset + 12 + 32 * n;
        self.data.extend_from_slice(b"XETBLOB\x01");
        self.data.extend_from_slice(&root_hash(&self.chunks));
        self.data.extend_from_slice(b"XBLBHSH\x00");
        push_u32(&mut self.data, n);
        for c in &self.chunks {
            self.data.extend_from_slice(&c.digest);
        }
        self.data.extend_from_slice(b"XBLBBND\x01");
        push_u32(&mut self.data, n);
        for c in &self.chunks {
            push_u32(&mut self.data, c.wire.end);
        }
        for c in &self.chunks {
            push_u32(&mut self.data, c.raw.end);
        }
        for value in [n, hash_offset, boundary_offset] {
            push_u32(&mut self.data, value);
        }
        self.data.extend_from_slice(&[0; 16]);
        push_u32(&mut self.data, footer_len);
        XorbObject {
            reader: XorbReader {
                bytes: self.data.into(),
                chunks: self.chunks,
                footer_start: Some(footer_start),
            },
        }
    }
}

fn push_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// A built or fully validated Xorb v1 object.
#[derive(Debug)]
pub struct XorbObject {
    reader: XorbReader,
}

impl XorbObject {
    /// Parse all chunks and verify their digests when a footer is present.
    pub fn parse(bytes: Bytes) -> Result<Self, Error> {
        let reader = XorbReader::open(bytes)?;
        for index in 0..reader.chunk_count() {
            reader.decompress_chunk(index)?;
        }
        Ok(Self { reader })
    }

    /// Return the original wire bytes, including the footer if present.
    pub fn to_bytes(&self) -> Bytes {
        self.reader.bytes.clone()
    }

    /// Return the wire bytes of the chunk stream alone.
    pub fn chunk_stream(&self) -> Bytes {
        self.reader
            .bytes
            .slice(..self.reader.footer_start.unwrap_or(self.reader.bytes.len()))
    }

    /// Borrow the indexed reader.
    pub fn reader(&self) -> &XorbReader {
        &self.reader
    }
}

/// An indexed reader that decodes and verifies individual chunks on demand.
#[derive(Debug)]
pub struct XorbReader {
    bytes: Bytes,
    chunks: Vec<Chunk>,
    footer_start: Option<usize>,
}

impl XorbReader {
    /// Open either a footer-indexed object or a bare stream of chunk records.
    ///
    /// The footer index is checked without decompressing. Bare streams are
    /// indexed by scanning their headers and carry no expected chunk digests.
    pub fn open(bytes: Bytes) -> Result<Self, Error> {
        check_wire_size(&bytes)?;
        if let Some(start) = footer_start(&bytes) {
            match Self::with_footer(bytes.clone(), start) {
                Ok(reader) => return Ok(reader),
                Err(error) => return Self::open_bare(bytes).map_err(|_| error),
            }
        }
        Self::open_bare(bytes)
    }

    /// Open a bare stream, even if payload bytes resemble a footer.
    pub fn open_bare(bytes: Bytes) -> Result<Self, Error> {
        check_wire_size(&bytes)?;
        let chunks = scan_headers(&bytes)?;
        Ok(Self {
            bytes,
            chunks,
            footer_start: None,
        })
    }

    /// Open a v1 object and require its indexed footer.
    pub fn open_indexed(bytes: Bytes) -> Result<Self, Error> {
        check_wire_size(&bytes)?;
        let start = footer_start(&bytes).ok_or(Error::Invalid {
            field: "missing Xorb v1 footer",
        })?;
        Self::with_footer(bytes, start)
    }

    fn with_footer(bytes: Bytes, start: usize) -> Result<Self, Error> {
        let chunks = read_footer(&bytes[start..], start)?;
        Ok(Self {
            bytes,
            chunks,
            footer_start: Some(start),
        })
    }

    /// Return the number of physical chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Return the total decoded length of the physical chunks.
    pub fn len(&self) -> usize {
        self.chunks.last().map_or(0, |c| c.raw.end)
    }

    /// Return whether there are no physical chunks.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Return the decoded byte span of a half-open range of physical chunks.
    pub fn chunk_span(&self, range: Range<usize>) -> Result<Range<usize>, Error> {
        if range.start > range.end || range.end > self.chunks.len() {
            return Err(Error::Invalid {
                field: "chunk range",
            });
        }
        let start = |index: usize| self.chunks.get(index).map_or(self.len(), |c| c.raw.start);
        Ok(start(range.start)..start(range.end))
    }

    /// Decode one physical chunk and verify its digest if indexed by a footer.
    pub fn decompress_chunk(&self, index: usize) -> Result<Bytes, Error> {
        let c = self.chunks.get(index).ok_or(Error::Invalid {
            field: "chunk index",
        })?;
        let wire = self.bytes.slice(c.wire.clone());
        let header = XorbChunkHeader::decode(wire.get(..HEADER).unwrap_or_default())?;
        if header.compressed != wire.len() - HEADER || header.uncompressed != c.raw.len() {
            return Err(Error::Integrity {
                what: "chunk boundary",
            });
        }
        let data = decode_chunk(header, wire.slice(HEADER..))?;
        if self.footer_start.is_some() && chunk_hash(&data) != c.digest {
            return Err(Error::Integrity {
                what: "chunk digest",
            });
        }
        Ok(data)
    }

    /// Decode and join the physical chunks in a half-open index range.
    pub fn read_chunk_range(&self, range: Range<usize>) -> Result<Bytes, Error> {
        let span = self.chunk_span(range)?;
        self.read_byte_range(span.start, span.len())
    }

    /// Read decoded bytes, clipping at the end, with binary-search chunk lookup.
    pub fn read_byte_range(&self, offset: usize, len: usize) -> Result<Bytes, Error> {
        let start = offset.min(self.len());
        let end = offset.saturating_add(len).min(self.len());
        let mut out = Vec::with_capacity(end - start);
        self.write_range(start..end, &mut out)?;
        Ok(out.into())
    }

    pub(crate) fn write_range(
        &self,
        range: Range<usize>,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        if range.is_empty() {
            return Ok(());
        }
        let first = self.chunks.partition_point(|c| c.raw.end <= range.start);
        for (index, c) in self.chunks.iter().enumerate().skip(first) {
            if c.raw.start >= range.end {
                break;
            }
            let data = self.decompress_chunk(index)?;
            let from = range.start.saturating_sub(c.raw.start);
            let to = (range.end - c.raw.start).min(data.len());
            out.write_all(&data[from..to])?;
        }
        Ok(())
    }
}

fn check_wire_size(bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() > MAX_XORB_BYTES {
        return Err(Error::Limit {
            what: "serialized pack size",
        });
    }
    Ok(())
}

fn footer_start(bytes: &[u8]) -> Option<usize> {
    let trailer = bytes.len().checked_sub(TRAILER)?;
    let start = trailer.checked_sub(u32_at(bytes, trailer))?;
    bytes[start..trailer]
        .starts_with(b"XETBLOB")
        .then_some(start)
}

fn scan_headers(bytes: &[u8]) -> Result<Vec<Chunk>, Error> {
    let mut chunks = Vec::new();
    let mut wire = 0;
    let mut raw = 0;
    while wire < bytes.len() {
        let header = XorbChunkHeader::decode(bytes.get(wire..wire + HEADER).unwrap_or_default())?;
        let wire_end = wire + HEADER + header.compressed;
        let raw_end = raw + header.uncompressed;
        push_index(
            &mut chunks,
            wire..wire_end,
            raw..raw_end,
            [0; 32],
            bytes.len(),
        )?;
        wire = wire_end;
        raw = raw_end;
    }
    Ok(chunks)
}

fn read_footer(footer: &[u8], data_end: usize) -> Result<Vec<Chunk>, Error> {
    let invalid = || Error::Invalid {
        field: "Xorb v1 footer",
    };
    if footer.len() < FOOTER_FIXED + TRAILER || !footer.starts_with(b"XETBLOB\x01") {
        return Err(invalid());
    }
    let tail = footer.len() - (28 + TRAILER);
    let n = u32_at(footer, tail);
    if n > MAX_XORB_CHUNKS {
        return Err(Error::Limit {
            what: "pack chunk count",
        });
    }
    let boundary = 52 + 32 * n;
    if footer.len() != FOOTER_FIXED + FOOTER_ENTRY * n + TRAILER
        || &footer[40..48] != b"XBLBHSH\x00"
        || &footer[boundary..boundary + 8] != b"XBLBBND\x01"
        || u32_at(footer, 48) != n
        || u32_at(footer, boundary + 8) != n
        || u32_at(footer, tail + 4) != footer.len() - TRAILER - 40
        || u32_at(footer, tail + 8) != footer.len() - TRAILER - boundary
    {
        return Err(invalid());
    }
    let mut chunks = Vec::with_capacity(n);
    let mut wire = 0;
    let mut raw = 0;
    for i in 0..n {
        let wire_end = u32_at(footer, boundary + 12 + 4 * i);
        let raw_end = u32_at(footer, boundary + 12 + 4 * (n + i));
        let digest = footer[52 + 32 * i..84 + 32 * i].try_into().unwrap();
        push_index(&mut chunks, wire..wire_end, raw..raw_end, digest, data_end)?;
        wire = wire_end;
        raw = raw_end;
    }
    if wire != data_end || footer[8..40] != root_hash(&chunks) {
        return Err(Error::Integrity {
            what: "Xorb footer extent or root",
        });
    }
    Ok(chunks)
}

fn push_index(
    chunks: &mut Vec<Chunk>,
    wire: Range<usize>,
    raw: Range<usize>,
    digest: [u8; 32],
    data_end: usize,
) -> Result<(), Error> {
    if chunks.len() == MAX_XORB_CHUNKS || raw.end > MAX_XORB_BYTES {
        return Err(Error::Limit {
            what: "decoded pack size or chunk count",
        });
    }
    if wire.end > data_end
        || !(HEADER + 1..=HEADER + 2 * MAX_CHUNK_SIZE).contains(&wire.len())
        || !(1..=MAX_CHUNK_SIZE).contains(&raw.len())
    {
        return Err(Error::Invalid {
            field: "chunk bounds",
        });
    }
    chunks.push(Chunk { wire, raw, digest });
    Ok(())
}
