//! Pack indexes (`.idx`, version 2).

use covalence_lib_cid::{Cid, Git};
use covalence_lib_error::snafu::{OptionExt, ResultExt, ensure};

use crate::{Error, IdxSnafu, ObjectFormat, ReadAt, ReadSnafu};

/// The magic number and the version, then 256 counts.
const FANOUT_END: u64 = 8 + 256 * 4;

/// A pack index (`.idx` version 2), read in place.
///
/// The index is `\xfftOc`, version 2, 256 cumulative counts by first ID byte,
/// then for its `n` objects the sorted IDs, CRC-32s and 4-byte offsets, all
/// big-endian, then 8-byte offsets, then the pack's and its own checksums. An
/// offset with the top bit set is instead an index into the 8-byte offsets.
///
/// The index is a claim: an ID found here names an entry, but what the entry
/// holds is only known once it is read and hashed.
pub struct Idx<R> {
    source: R,
    format: ObjectFormat,
    fanout: Box<[u32; 256]>,
    /// Where the large offsets end.
    end: u64,
}

impl<R: ReadAt> Idx<R> {
    /// The index in `source`, with IDs of `format`, after checking its header
    /// and length.
    pub fn open(source: R, format: ObjectFormat) -> Result<Self, Error> {
        let mut header = [0; FANOUT_END as usize];
        read_exact(&source, 0, &mut header)?;
        ensure!(
            header[..8] == *b"\xfftOc\0\0\0\x02",
            IdxSnafu { what: "header" }
        );
        let mut fanout = Box::new([0; 256]);
        for (count, bytes) in fanout.iter_mut().zip(header[8..].as_chunks().0) {
            *count = u32::from_be_bytes(*bytes);
        }
        ensure!(
            fanout.is_sorted(),
            IdxSnafu {
                what: "fanout table"
            }
        );
        let id_len = format.id_len() as u64;
        let count = u64::from(fanout[255]);
        let small_end = FANOUT_END + count * (id_len + 8);
        let end = source
            .size()
            .context(ReadSnafu)?
            .checked_sub(2 * id_len)
            .filter(|&end| end >= small_end)
            .context(IdxSnafu { what: "length" })?;
        Ok(Idx {
            source,
            format,
            fanout,
            end,
        })
    }

    /// The number of objects.
    pub fn count(&self) -> u32 {
        self.fanout[255]
    }

    /// The format of its IDs.
    pub fn format(&self) -> ObjectFormat {
        self.format
    }

    /// The `i`th ID, in sorted order.
    pub fn id(&self, i: u32) -> Result<Cid<Git>, Error> {
        ensure!(i < self.count(), IdxSnafu { what: "index" });
        let mut digest = [0; 32];
        let digest = &mut digest[..self.format.id_len()];
        read_exact(&self.source, self.id_at(i), digest)?;
        Ok(self.format.id(digest))
    }

    /// Where the entry of the `i`th ID starts in the pack.
    pub fn offset(&self, i: u32) -> Result<u64, Error> {
        ensure!(i < self.count(), IdxSnafu { what: "index" });
        let mut word = [0; 4];
        read_exact(
            &self.source,
            self.offsets_at() + 4 * u64::from(i),
            &mut word,
        )?;
        self.resolve(u32::from_be_bytes(word))
    }

    /// Where every entry starts, in the order of their IDs.
    pub fn offsets(&self) -> Result<Vec<u64>, Error> {
        let len = usize::try_from(4 * u64::from(self.count()));
        let mut words = vec![0; len.ok().context(IdxSnafu { what: "count" })?];
        read_exact(&self.source, self.offsets_at(), &mut words)?;
        words
            .as_chunks()
            .0
            .iter()
            .map(|&word| self.resolve(u32::from_be_bytes(word)))
            .collect()
    }

    /// Where the entry with `id` starts, if the index lists it.
    pub fn find(&self, id: &Cid<Git>) -> Result<Option<u64>, Error> {
        if id.format() != self.format.cid_format() {
            return Ok(None);
        }
        let digest = id.digest();
        let first = usize::from(digest[0]);
        let mut low = first.checked_sub(1).map_or(0, |prev| self.fanout[prev]);
        let mut high = self.fanout[first];
        let mut found = [0; 32];
        let found = &mut found[..digest.len()];
        while low < high {
            let mid = low + (high - low) / 2;
            read_exact(&self.source, self.id_at(mid), found)?;
            match (*found).cmp(digest) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return self.offset(mid).map(Some),
            }
        }
        Ok(None)
    }

    /// Where the `i`th ID starts.
    fn id_at(&self, i: u32) -> u64 {
        FANOUT_END + u64::from(i) * self.format.id_len() as u64
    }

    /// Where the 4-byte offsets start.
    fn offsets_at(&self) -> u64 {
        FANOUT_END + u64::from(self.count()) * (self.format.id_len() as u64 + 4)
    }

    /// The offset a 4-byte offset stands for.
    fn resolve(&self, word: u32) -> Result<u64, Error> {
        if word & 0x8000_0000 == 0 {
            return Ok(word.into());
        }
        let large = self.offsets_at() + 4 * u64::from(self.count());
        let at = large + 8 * u64::from(word & 0x7fff_ffff);
        ensure!(
            at + 8 <= self.end,
            IdxSnafu {
                what: "large offset"
            }
        );
        let mut bytes = [0; 8];
        read_exact(&self.source, at, &mut bytes)?;
        Ok(u64::from_be_bytes(bytes))
    }
}

/// Fill `buf` from `offset` of `source`, or fail.
fn read_exact<R: ReadAt + ?Sized>(source: &R, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
    let n = source.read_at(offset, buf).context(ReadSnafu)?;
    ensure!(n == buf.len(), IdxSnafu { what: "length" });
    Ok(())
}
