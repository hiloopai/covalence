use std::io::{self, Read, Write};

use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;
use iroh_car::CarHeader;

use crate::{CarLimits, Error, from_iroh_cid, invalid, limit};

/// The length-prefixed CARv2 version marker.
pub const PRAGMA: [u8; 11] = *b"\x0a\xa1\x67version\x02";
/// The CARv2 fully-indexed flag, bit 0 in MSB-first wire order.
///
/// The first wire byte is 0x80, represented here as a little-endian integer.
pub const FULLY_INDEXED: u128 = 0x80;
// Accept archives from writers that interpreted bit 0 as the low bit.
const LEGACY_FULLY_INDEXED: u128 = 0x01;
pub(crate) const DATA_START: u64 = 51;

/// The fixed CARv2 header following the pragma.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarV2Header {
    /// The characteristic bits as a little-endian integer.
    pub characteristics: u128,
    /// The CARv1 payload's offset from the start of the archive.
    pub data_offset: u64,
    /// The byte length of the CARv1 payload.
    pub data_size: u64,
    /// The index's offset from the start of the archive, or zero if absent.
    pub index_offset: u64,
}

impl CarV2Header {
    /// Whether the archive declares that its index covers every section.
    ///
    /// Also recognizes the legacy low-bit representation (0x01 in wire byte 0).
    pub fn is_fully_indexed(&self) -> bool {
        self.characteristics & (FULLY_INDEXED | LEGACY_FULLY_INDEXED) != 0
    }

    pub(crate) fn read(r: &mut impl Read, limits: &CarLimits) -> Result<Self, Error> {
        let header = Self {
            characteristics: u128::from_le_bytes(array(r)?),
            data_offset: u64::from_le_bytes(array(r)?),
            data_size: u64::from_le_bytes(array(r)?),
            index_offset: u64::from_le_bytes(array(r)?),
        };
        if header.characteristics & !(FULLY_INDEXED | LEGACY_FULLY_INDEXED) != 0 {
            return Err(invalid("unknown characteristics"));
        }
        if header.data_offset < DATA_START || header.data_size == 0 {
            return Err(invalid("data range"));
        }
        let data_end = add(header.data_offset, header.data_size)?;
        if header.index_offset == 0 {
            if header.is_fully_indexed() {
                return Err(invalid("fully indexed flag without an index"));
            }
        } else if header.index_offset < data_end {
            return Err(invalid("index overlaps data"));
        }
        bound(
            data_end.max(header.index_offset),
            limits.max_total_bytes,
            "archive data",
        )?;
        Ok(header)
    }

    pub(crate) fn write(&self, w: &mut impl Write) -> Result<(), Error> {
        w.write_all(&self.characteristics.to_le_bytes())?;
        w.write_all(&self.data_offset.to_le_bytes())?;
        w.write_all(&self.data_size.to_le_bytes())?;
        w.write_all(&self.index_offset.to_le_bytes())?;
        Ok(())
    }
}

pub(crate) fn add(a: u64, b: u64) -> Result<u64, Error> {
    a.checked_add(b).ok_or_else(|| invalid("offset overflow"))
}

pub(crate) fn bound(n: u64, max: u64, resource: &'static str) -> Result<(), Error> {
    if n > max {
        return Err(limit(resource));
    }
    Ok(())
}

pub(crate) fn array<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    r.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn varint(r: &mut impl Read) -> Result<Option<(u64, u64)>, Error> {
    let mut value = 0;
    for i in 0_u32..10 {
        let byte = match array::<1>(r) {
            Ok([b]) => b,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && i == 0 => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if i == 9 && byte > 1 {
            return Err(invalid("varint overflow"));
        }
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte < 0x80 {
            if i > 0 && byte == 0 {
                return Err(invalid("noncanonical varint"));
            }
            return Ok(Some((value, u64::from(i + 1))));
        }
    }
    Err(invalid("varint overflow"))
}

pub(crate) fn varint_len(value: u64) -> u64 {
    u64::from((64 - value.leading_zeros()).div_ceil(7).max(1))
}

pub(crate) fn blob(r: &mut impl Read, len: u64) -> Result<Vec<u8>, Error> {
    // Read common sections in one request, but don't allocate an arbitrarily
    // large buffer on the strength of an untrusted length prefix alone.
    if len <= 128 * 1024 {
        let mut bytes = vec![0; len as usize];
        r.read_exact(&mut bytes)?;
        return Ok(bytes);
    }
    let mut bytes = Vec::new();
    if r.take(len).read_to_end(&mut bytes)? as u64 != len {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    Ok(bytes)
}

pub(crate) enum Prefix {
    V1(Vec<Cid>, u64),
    V2(CarV2Header),
}

pub(crate) fn prefix(r: &mut impl Read, limits: &CarLimits) -> Result<Prefix, Error> {
    let (len, width) = varint(r)?.ok_or_else(|| invalid("missing header"))?;
    if len == 10 && width == 1 {
        let bytes = array::<10>(r)?;
        if bytes == PRAGMA[1..] {
            return Ok(Prefix::V2(CarV2Header::read(r, limits)?));
        }
        bound(len, limits.max_header_size, "header")?;
        bound(width + len, limits.max_total_bytes, "archive data")?;
        return Ok(Prefix::V1(roots(&bytes)?, width + len));
    }
    let (roots, size) = read_header_body(r, limits, len, width)?;
    Ok(Prefix::V1(roots, size))
}

pub(crate) fn v1_header(r: &mut impl Read, limits: &CarLimits) -> Result<(Vec<Cid>, u64), Error> {
    let (len, width) = varint(r)?.ok_or_else(|| invalid("missing CARv1 header"))?;
    read_header_body(r, limits, len, width)
}

fn read_header_body(
    r: &mut impl Read,
    limits: &CarLimits,
    len: u64,
    width: u64,
) -> Result<(Vec<Cid>, u64), Error> {
    bound(len, limits.max_header_size, "header")?;
    let size = add(width, len)?;
    bound(size, limits.max_total_bytes, "archive data")?;
    Ok((roots(&blob(r, len)?)?, size))
}

fn roots(bytes: &[u8]) -> Result<Vec<Cid>, Error> {
    CarHeader::decode(bytes)?
        .roots()
        .iter()
        .map(from_iroh_cid)
        .collect()
}

pub(crate) fn section(
    r: &mut impl Read,
    limits: &CarLimits,
    remaining: u64,
    count: usize,
) -> Result<Option<(Fact, u64)>, Error> {
    let Some((len, width)) = varint(r)? else {
        return Ok(None);
    };
    if count >= limits.max_blocks {
        return Err(limit("block count"));
    }
    bound(len, limits.max_section_size, "section")?;
    let size = add(width, len)?;
    bound(size, remaining, "archive data or payload extent")?;
    let bytes = Bytes::from(blob(r, len)?);
    let mut tail = bytes.as_ref();
    let cid = section_cid(&mut tail)?;
    let used = bytes.len() - tail.len();
    Ok(Some((Fact::new(cid, bytes.slice(used..))?, size)))
}

pub(crate) fn section_cid(r: &mut impl Read) -> Result<Cid, Error> {
    // A supported CID has at most four ten-byte varints and a 32-byte digest.
    let mut raw = [0_u8; 72];
    let mut reader = std::io::Cursor::new(raw.as_mut_slice());
    let mut capture = Capture {
        input: r,
        output: &mut reader,
    };
    let parsed = cid::Cid::read_bytes(&mut capture).map_err(iroh_car::Error::from)?;
    let len = reader.position() as usize;
    if parsed.to_bytes() != raw[..len] {
        return Err(invalid("noncanonical section CID"));
    }
    from_iroh_cid(&parsed)
}

struct Capture<'a, R, W> {
    input: &'a mut R,
    output: &'a mut W,
}

impl<R: Read, W: Write> Read for Capture<'_, R, W> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(bytes)?;
        self.output.write_all(&bytes[..n])?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_requests_the_whole_small_frame_without_reading_ahead() {
        struct Requests<'a> {
            input: &'a [u8],
            sizes: Vec<usize>,
        }
        impl Read for Requests<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.sizes.push(buf.len());
                self.input.read(buf)
            }
        }

        let frame = vec![42; 128 * 1024];
        let mut input = frame.clone();
        input.push(99);
        let mut reader = Requests {
            input: &input,
            sizes: Vec::new(),
        };
        assert_eq!(blob(&mut reader, frame.len() as u64).unwrap(), frame);
        assert_eq!(reader.sizes, [frame.len()]);
        assert_eq!(reader.input, [99]);
    }

    #[test]
    fn short_blobs_fail_even_with_an_extreme_length_prefix() {
        for len in [128 * 1024, 128 * 1024 + 1, u64::MAX] {
            assert!(matches!(
                blob(&mut &b"short"[..], len),
                Err(Error::Io { source }) if source.kind() == io::ErrorKind::UnexpectedEof
            ));
        }
    }
}
