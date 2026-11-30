//! Git packfiles, read in place: [`Pack`] reads entries from any [`ReadAt`]
//! source and resolves deltas, and [`Idx`] finds where entries start.
//!
//! Use `CachedPack` with the default `gix` feature for complete local pack
//! and index files validated by Git. Use [`Pack`] and [`Idx`] for byte buffers
//! or caller-provided range sources, or when resolving thin packs against
//! caller-authorized bases through [`covalence_git_object::Objects`].
//!
//! A pack (version 2 or 3) is `PACK`, its version and its number of entries
//! (each 4 bytes, big-endian), the entries, and a checksum of the ID's width.
//! An entry starts with a header: its type in bits 4–6 of the first byte and
//! its inflated size, 4 bits in the first byte and then 7 bits per byte while
//! the top bit is set. An offset delta then gives the distance back to its
//! base, 7 bits per byte, most significant first, adding 1 before each
//! continuation; a reference delta gives its base's ID. Then comes the zlib
//! stream of the object's content, or of the delta ([`apply_delta`]).
//!
//! Nothing here trusts the pack or its index: their IDs are claims, the
//! checksums are not checked, and a reader hashes what it reads before
//! relying on it. The [`ObjectFormat`] is chosen at runtime.
#![deny(missing_docs)]

#[cfg(feature = "gix")]
mod cached;
#[cfg(feature = "gix")]
pub use cached::CachedPack;

mod delta;
mod idx;
mod indexed;
mod read_at;

use std::io::{self, BufReader, Read};

use covalence_lib_cid::{Cid, Git};
use covalence_lib_error::snafu::{OptionExt, ResultExt, Snafu, ensure};
use covalence_lib_git::Kind;

pub use covalence_git_object::ObjectFormat;
pub use delta::apply_delta;
pub use idx::Idx;
pub use read_at::ReadAt;

/// A delta budget for [`Pack::object`]: the longest chain it follows.
pub const MAX_DEPTH: usize = 10_000;

/// An error reading a pack or its index.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// Reading or checking a named delta base failed.
    #[snafu(context(false), display("{source}"))]
    Base {
        /// The object reader or hash check that failed.
        source: covalence_git_object::Error,
    },
    /// The cached reader could not open or decode a complete local pack.
    #[cfg(feature = "gix")]
    #[snafu(display("cached pack: {source}"))]
    Cached {
        /// The decoder's error.
        source: covalence_lib_error::BoxError,
    },
    /// The source could not be read.
    #[snafu(display("could not read the pack: {source}"))]
    Read {
        /// The I/O error.
        source: io::Error,
    },
    /// The pack is malformed.
    #[snafu(display("malformed pack: {what}"))]
    Malformed {
        /// What is wrong.
        what: &'static str,
    },
    /// An entry's zlib stream is malformed or has the wrong size.
    #[snafu(display("malformed zlib stream at offset {offset}"))]
    Inflate {
        /// The entry's offset.
        offset: u64,
    },
    /// A delta does not apply to its base.
    #[snafu(display("malformed delta"))]
    Delta,
    /// A delta's base was not found.
    #[snafu(display("delta base of the entry at offset {offset} not found"))]
    MissingBase {
        /// The delta's offset.
        offset: u64,
    },
    /// A delta chain is longer than its budget.
    #[snafu(display("delta chain too long at offset {offset}"))]
    TooDeep {
        /// The offset of the delta past the budget.
        offset: u64,
    },
    /// The pack index is malformed.
    #[snafu(display("malformed pack index: {what}"))]
    Idx {
        /// What is wrong.
        what: &'static str,
    },
}

/// An object read whole: its kind and content.
pub type Resolved = (Kind, Vec<u8>);

/// Reads the base of a reference delta by its ID, if it can be found, with
/// the delta budget left. A resolver reading from a pack passes the budget on
/// to [`Pack::object`], which bounds the whole chain, cycles included.
pub type Bases<'a> = dyn Fn(&Cid<Git>, usize) -> Result<Option<Resolved>, Error> + 'a;

/// What an entry holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// An object of this kind.
    Object(Kind),
    /// A delta against the entry at this offset, which is earlier.
    OfsDelta {
        /// The base's offset.
        base: u64,
    },
    /// A delta against the object with this ID.
    RefDelta {
        /// The base's ID.
        base: Cid<Git>,
    },
}

/// An entry's header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Where the entry starts.
    pub offset: u64,
    /// What it holds.
    pub content: Content,
    /// The inflated size of its object or delta.
    pub size: u64,
    /// Where its zlib stream starts.
    pub data: u64,
}

/// A pack, read in place from `R`.
pub struct Pack<R> {
    source: R,
    format: ObjectFormat,
    count: u32,
    /// Where entries end and the checksum starts.
    end: u64,
}

/// The longest entry header: a 10-byte size, then a 10-byte offset or an ID.
const HEADER_MAX: usize = 10 + 32;

impl<R: ReadAt> Pack<R> {
    /// The pack in `source`, with IDs of `format`, after checking its header.
    pub fn open(source: R, format: ObjectFormat) -> Result<Self, Error> {
        let mut header = [0; 12];
        let n = source.read_at(0, &mut header).context(ReadSnafu)?;
        let malformed = MalformedSnafu { what: "header" };
        ensure!(n == 12 && header.starts_with(b"PACK"), malformed);
        let version = u32::from_be_bytes(header[4..8].try_into().expect("4 bytes"));
        ensure!(matches!(version, 2 | 3), malformed);
        let count = u32::from_be_bytes(header[8..12].try_into().expect("4 bytes"));
        let end = source
            .size()
            .context(ReadSnafu)?
            .checked_sub(format.id_len() as u64)
            .filter(|&end| end >= 12)
            .context(MalformedSnafu { what: "length" })?;
        Ok(Pack {
            source,
            format,
            count,
            end,
        })
    }

    /// The number of entries, as the header claims.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The format of its IDs.
    pub fn format(&self) -> ObjectFormat {
        self.format
    }

    /// The header of the entry at `offset`.
    pub fn entry(&self, offset: u64) -> Result<Entry, Error> {
        let mut buf = [0; HEADER_MAX];
        let n = self.source.read_at(offset, &mut buf).context(ReadSnafu)?;
        let malformed = || {
            MalformedSnafu {
                what: "entry header",
            }
            .build()
        };
        let mut bytes = buf[..n].iter().copied();
        let mut next = || bytes.next().ok_or_else(malformed);
        let first = next()?;
        let mut size = u64::from(first & 0x0f);
        let (mut byte, mut shift, mut used) = (first, 4, 1);
        while byte & 0x80 != 0 {
            byte = next()?;
            size |= varint_bits(byte, shift).context(MalformedSnafu { what: "entry size" })?;
            (shift, used) = (shift + 7, used + 1);
        }
        let content = match (first >> 4) & 7 {
            1 => Content::Object(Kind::Commit),
            2 => Content::Object(Kind::Tree),
            3 => Content::Object(Kind::Blob),
            4 => Content::Object(Kind::Tag),
            6 => {
                let mut byte = next()?;
                let mut distance = u64::from(byte & 0x7f);
                used += 1;
                while byte & 0x80 != 0 {
                    byte = next()?;
                    distance = distance
                        .checked_add(1)
                        .and_then(|d| d.checked_mul(128))
                        .ok_or_else(malformed)?
                        | u64::from(byte & 0x7f);
                    used += 1;
                }
                let base = offset.checked_sub(distance).filter(|_| distance > 0);
                Content::OfsDelta {
                    base: base.ok_or_else(malformed)?,
                }
            }
            7 => {
                let start = used;
                used += self.format.id_len();
                let base = buf[..n].get(start..used).ok_or_else(malformed)?;
                Content::RefDelta {
                    base: self.format.id(base),
                }
            }
            _ => return Err(malformed()),
        };
        Ok(Entry {
            offset,
            content,
            size,
            data: offset.checked_add(used as u64).ok_or_else(malformed)?,
        })
    }

    /// The inflated data of `entry`.
    fn inflate(&self, entry: &Entry) -> Result<Vec<u8>, Error> {
        let inflate = InflateSnafu {
            offset: entry.offset,
        };
        let size = usize::try_from(entry.size).ok().context(inflate)?;
        let end = self.end;
        let span = end.saturating_sub(entry.data);
        // zlib rarely grows data by much.
        let capacity = span
            .min(entry.size.saturating_add(64).max(4096))
            .min(1 << 24);
        let cursor = Cursor {
            source: &self.source,
            pos: entry.data,
            end,
        };
        let reader = BufReader::with_capacity(capacity as usize, cursor);
        let mut z = flate2::bufread::ZlibDecoder::new(reader);
        let mut out = Vec::with_capacity(size.min(1 << 26));
        // Reading stops short of the limit only at the end of the stream, so
        // one byte more than expected shows a stream that is too long.
        (&mut z)
            .take(entry.size.saturating_add(1))
            .read_to_end(&mut out)
            .ok()
            .context(inflate)?;
        ensure!(out.len() == size, inflate);
        Ok(out)
    }

    /// The object at `offset`, applying at most `depth` deltas, such as
    /// [`MAX_DEPTH`]. `base` reads the base of a reference delta by its ID,
    /// from this pack or anywhere else, with the budget left.
    pub fn object(&self, offset: u64, depth: usize, base: &Bases<'_>) -> Result<Resolved, Error> {
        let mut deltas = Vec::new();
        let mut at = offset;
        let (kind, mut data) = loop {
            let entry = self.entry(at)?;
            let too_deep = TooDeepSnafu {
                offset: entry.offset,
            };
            match &entry.content {
                Content::Object(kind) => break (*kind, self.inflate(&entry)?),
                Content::OfsDelta { base } => at = *base,
                Content::RefDelta { base: id } => {
                    let left = depth.checked_sub(deltas.len() + 1).context(too_deep)?;
                    let missing = MissingBaseSnafu {
                        offset: entry.offset,
                    };
                    let found = base(id, left)?.context(missing)?;
                    deltas.push(entry);
                    break found;
                }
            }
            ensure!(deltas.len() < depth, too_deep);
            deltas.push(entry);
        };
        for entry in deltas.iter().rev() {
            data = apply_delta(&data, &self.inflate(entry)?)?;
        }
        Ok((kind, data))
    }
}

/// The 7 bits of a varint's `byte` at `shift`, if none fall past bit 63.
fn varint_bits(byte: u8, shift: u32) -> Option<u64> {
    let bits = u64::from(byte & 0x7f);
    let shifted = bits.checked_shl(shift)?;
    (shifted >> shift == bits).then_some(shifted)
}

/// A [`ReadAt`] source read in order from `pos`, up to `end`.
struct Cursor<'a, R: ?Sized> {
    source: &'a R,
    pos: u64,
    end: u64,
}

impl<R: ReadAt + ?Sized> Read for Cursor<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A malformed entry can start past `end`: nothing is left to read.
        let room = usize::try_from(self.end.saturating_sub(self.pos)).unwrap_or(usize::MAX);
        let n = buf.len().min(room);
        let n = self.source.read_at(self.pos, &mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}
