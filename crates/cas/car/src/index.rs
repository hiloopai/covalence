use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Seek, SeekFrom, Write},
    ops::Range,
};

use covalence_lib_cid::Cid;

use crate::{
    CarLimits, Error, invalid, limit,
    wire::{add, array, bound, varint},
};

/// The codec of a standard CARv2 index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexFormat {
    /// Digest-width buckets keyed by digest (multicodec 0x0400).
    IndexSorted,
    /// Multihash-code and digest-width buckets keyed by digest (multicodec 0x0401).
    #[default]
    MultihashIndexSorted,
}

impl IndexFormat {
    fn code(self, cid: &Cid) -> u64 {
        match self {
            Self::IndexSorted => 0,
            Self::MultihashIndexSorted => cid.hash().0,
        }
    }
}

/// A validated, sorted CARv2 index.
#[derive(Debug)]
pub struct CarIndex {
    format: IndexFormat,
    buckets: BTreeMap<(u64, usize), Range<usize>>,
    bytes: Vec<u8>,
    len: usize,
}

impl CarIndex {
    /// Return the index's wire format.
    pub fn format(&self) -> IndexFormat {
        self.format
    }

    /// Count indexed sections, including duplicates of a CID.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the index has no entries.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Locate sections with the same index key as `cid`.
    ///
    /// Offsets are relative to the CARv1 payload. CID codecs share an index
    /// key, and IndexSorted also shares keys across hash algorithms.
    pub fn offsets(&self, cid: &Cid) -> impl Iterator<Item = u64> + '_ {
        let digest = cid.digest();
        let width = digest.len() + 8;
        let bytes = self.bucket(cid);
        let start = lower_bound(bytes, width, |(key, _)| key < digest);
        let end = lower_bound(bytes, width, |(key, _)| key <= digest);
        bytes[start * width..end * width]
            .chunks_exact(width)
            .map(|record| entry(record).1)
    }

    fn bucket(&self, cid: &Cid) -> &[u8] {
        self.buckets
            .get(&(self.format.code(cid), cid.digest().len()))
            .map_or(&[], |range| &self.bytes[range.clone()])
    }

    pub(crate) fn contains(&self, cid: &Cid, offset: u64) -> bool {
        let digest = cid.digest();
        let bytes = self.bucket(cid);
        let width = digest.len() + 8;
        let idx = lower_bound(bytes, width, |record| record < (digest, offset));
        bytes[idx * width..]
            .get(..width)
            .is_some_and(|record| entry(record) == (digest, offset))
    }

    pub(crate) fn read(
        r: &mut impl Read,
        limits: &CarLimits,
        data: Range<u64>,
    ) -> Result<Self, Error> {
        // Read through EOF to reject trailing data and bound all subsequent parsing.
        let mut bytes = Vec::new();
        let size = r
            .take(limits.max_index_size.saturating_add(1))
            .read_to_end(&mut bytes)?;
        bound(size as u64, limits.max_index_size, "index")?;
        let mut r = Cursor::new(bytes.as_slice());
        let format = match varint(&mut r)?.map(|(code, _)| code) {
            Some(0x0400) => IndexFormat::IndexSorted,
            Some(0x0401) => IndexFormat::MultihashIndexSorted,
            _ => return Err(invalid("unsupported index codec")),
        };
        let mut buckets = BTreeMap::new();
        let mut len = 0;
        let groups = if format == IndexFormat::MultihashIndexSorted {
            bucket_count(&mut r)?
        } else {
            1
        };
        let mut previous_code = None;
        for _ in 0..groups {
            let code = if format == IndexFormat::MultihashIndexSorted {
                u64::from_le_bytes(array(&mut r)?)
            } else {
                0
            };
            if previous_code.is_some_and(|previous| code <= previous) {
                return Err(invalid("unsorted index hash codes"));
            }
            previous_code = Some(code);
            let mut previous_width = None;
            for _ in 0..bucket_count(&mut r)? {
                let width = u32::from_le_bytes(array(&mut r)?) as usize;
                if width < 8 || previous_width.is_some_and(|previous| width <= previous) {
                    return Err(invalid("invalid or unsorted index width"));
                }
                previous_width = Some(width);
                let size = u64::from_le_bytes(array(&mut r)?);
                let available = bytes.len() as u64 - r.position();
                if size == 0 || size > available || !size.is_multiple_of(width as u64) {
                    return Err(invalid("invalid index bucket length"));
                }
                let count = (size / width as u64) as usize;
                if count > limits.max_blocks - len {
                    return Err(limit("index entries"));
                }
                let start = r.position();
                let end = start + size;
                let range = start as usize..end as usize;
                let bucket = &bytes[range.clone()];
                r.seek(SeekFrom::Start(end))?;
                let mut previous = None;
                for record in bucket.chunks_exact(width).map(entry) {
                    if !data.contains(&record.1) || previous.is_some_and(|p| record <= p) {
                        return Err(invalid("invalid offset or unsorted index entries"));
                    }
                    previous = Some(record);
                }
                len += count;
                buckets.insert((code, width - 8), range);
            }
        }
        if r.position() != size as u64 {
            return Err(invalid("trailing index bytes"));
        }
        Ok(Self {
            format,
            buckets,
            bytes,
            len,
        })
    }
}

fn lower_bound(bytes: &[u8], width: usize, mut before: impl FnMut((&[u8], u64)) -> bool) -> usize {
    let mut start = 0;
    let mut end = bytes.len() / width;
    while start < end {
        let mid = start + (end - start) / 2;
        if before(entry(&bytes[mid * width..][..width])) {
            start = mid + 1;
        } else {
            end = mid;
        }
    }
    start
}

fn bucket_count(r: &mut impl Read) -> Result<u32, Error> {
    let count = i32::from_le_bytes(array(r)?);
    u32::try_from(count).map_err(|_| invalid("negative index bucket count"))
}

fn entry(record: &[u8]) -> (&[u8], u64) {
    let (digest, offset) = record
        .split_last_chunk::<8>()
        .expect("validated record width");
    (digest, u64::from_le_bytes(*offset))
}

pub(crate) fn write_index(
    w: &mut impl Write,
    format: IndexFormat,
    mut records: Vec<(Cid, u64)>,
    limits: &CarLimits,
) -> Result<(), Error> {
    records.sort_unstable_by(|(a, x), (b, y)| {
        (format.code(a), a.digest().len(), a.digest(), x).cmp(&(
            format.code(b),
            b.digest().len(),
            b.digest(),
            y,
        ))
    });
    let groups = || records.chunk_by(|(a, _), (b, _)| format.code(a) == format.code(b));
    let widths = |a: &(Cid, u64), b: &(Cid, u64)| a.0.digest().len() == b.0.digest().len();
    let mut size = 6;
    for group in groups() {
        if format == IndexFormat::MultihashIndexSorted {
            size = add(size, 12)?;
        }
        for bucket in group.chunk_by(widths) {
            let width = bucket[0].0.digest().len() + 8;
            size = add(add(size, 12)?, bucket_size(width as u64, bucket.len())?)?;
        }
    }
    bound(size, limits.max_index_size, "index")?;

    let write_count = |w: &mut dyn Write, count: usize| -> Result<(), Error> {
        let count = i32::try_from(count).map_err(|_| limit("index bucket count"))?;
        Ok(w.write_all(&count.to_le_bytes())?)
    };
    match format {
        IndexFormat::IndexSorted => {
            w.write_all(&[0x80, 0x08])?;
            write_count(w, records.chunk_by(widths).count())?;
        }
        IndexFormat::MultihashIndexSorted => {
            w.write_all(&[0x81, 0x08])?;
            write_count(w, groups().count())?;
        }
    }
    for group in groups() {
        if format == IndexFormat::MultihashIndexSorted {
            w.write_all(&format.code(&group[0].0).to_le_bytes())?;
            write_count(w, group.chunk_by(widths).count())?;
        }
        for bucket in group.chunk_by(widths) {
            let width = bucket[0].0.digest().len() as u32 + 8;
            w.write_all(&width.to_le_bytes())?;
            w.write_all(&bucket_size(u64::from(width), bucket.len())?.to_le_bytes())?;
            for (cid, offset) in bucket {
                w.write_all(cid.digest())?;
                w.write_all(&offset.to_le_bytes())?;
            }
        }
    }
    Ok(())
}

fn bucket_size(width: u64, count: usize) -> Result<u64, Error> {
    width
        .checked_mul(count as u64)
        .ok_or_else(|| limit("index"))
}
