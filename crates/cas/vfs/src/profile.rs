//! Profiles: the choices that fix a tree's CIDs.

use std::{fmt, str::FromStr};

use covalence_lib_error::snafu::ensure;

use crate::{Error, ParametersSnafu, UnsupportedSnafu};

const PREFIX: &str = "vc.cov.fs.x1.source.";
const TIMES_PREFIX: &str = "vc.cov.fs.x2.times.";
const WORKER_PREFIX: &str = "vc.cov.fs.x3.worker.";

/// A filesystem tree profile fixing the file geometry and inode metadata encoding.
///
/// A source profile ID is `vc.cov.fs.x1.source.c<chunk bits>.f<fan-out bits>`.
/// The two numbers are base-2 logarithms. The same files can produce different
/// roots under different profiles.
///
/// ```
/// use covalence_cas_vfs::Profile;
///
/// let profile = Profile::CANDIDATE;
/// assert_eq!(profile.to_string(), "vc.cov.fs.x1.source.c20.f10");
/// assert_eq!((profile.chunk_size(), profile.fanout()), (1 << 20, 1024));
/// assert_eq!("vc.cov.fs.x1.source.c4.f2".parse::<Profile>()?, Profile::new(4, 2)?);
/// assert!("vc.cov.fs.source.v1".parse::<Profile>().is_err());
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Profile {
    chunk_bits: u8,
    fanout_bits: u8,
    times: bool,
    modes: bool,
}

impl Profile {
    /// The candidate profile: 1 MiB chunks and a fan-out of 1024.
    pub const CANDIDATE: Profile = Profile {
        chunk_bits: 20,
        fanout_bits: 10,
        times: false,
        modes: false,
    };

    /// The timestamp profile with 1 MiB chunks and a fan-out of 1024.
    pub const TIMESTAMPS: Profile = Profile {
        times: true,
        ..Self::CANDIDATE
    };

    /// The timestamp profile with 32 KiB chunks and a fan-out of 1024.
    pub const TIMESTAMPS_32K: Profile = Profile {
        chunk_bits: 15,
        ..Self::TIMESTAMPS
    };

    /// The single-owner worker profile with portable times and nine permission bits.
    pub const WORKER: Profile = Profile {
        modes: true,
        ..Self::TIMESTAMPS
    };

    /// Whether directory and leaf metadata must carry an exact mode.
    pub fn has_modes(self) -> bool {
        self.modes
    }

    /// Whether the profile persists timestamps in tree records.
    pub fn has_timestamps(self) -> bool {
        self.times
    }

    /// The largest chunk size, as a number of bits: 1 GiB.
    pub const MAX_CHUNK_BITS: u8 = 30;

    /// The largest fan-out, as a number of bits: 65536.
    pub const MAX_FANOUT_BITS: u8 = 16;

    /// The profile with chunks of `2^chunk_bits` bytes and index nodes of up
    /// to `2^fanout_bits` children.
    ///
    /// Fails with [`Error::Parameters`] unless `chunk_bits` is at most
    /// [`Profile::MAX_CHUNK_BITS`] and `fanout_bits` is between 1 and
    /// [`Profile::MAX_FANOUT_BITS`].
    pub fn new(chunk_bits: u8, fanout_bits: u8) -> Result<Self, Error> {
        ensure!(
            chunk_bits <= Self::MAX_CHUNK_BITS
                && (1..=Self::MAX_FANOUT_BITS).contains(&fanout_bits),
            ParametersSnafu {
                chunk_bits,
                fanout_bits
            }
        );
        Ok(Profile {
            chunk_bits,
            fanout_bits,
            times: false,
            modes: false,
        })
    }

    /// The base-2 logarithm of the chunk size.
    pub fn chunk_bits(self) -> u8 {
        self.chunk_bits
    }

    /// The base-2 logarithm of the fan-out.
    pub fn fanout_bits(self) -> u8 {
        self.fanout_bits
    }

    /// The chunk size in bytes: the most a file holds in one block.
    pub fn chunk_size(self) -> u64 {
        1 << self.chunk_bits
    }

    /// The most children an index node has.
    pub fn fanout(self) -> usize {
        1 << self.fanout_bits
    }

    /// The bytes under a full node of `level`, where a chunk is level 0, or
    /// `None` if that is 2^63 or more, which no file reaches.
    pub(crate) fn span(self, level: u32) -> Option<u64> {
        let bits = u32::from(self.chunk_bits) + u32::from(self.fanout_bits) * level;
        (bits < 63).then(|| 1 << bits)
    }

    /// The height of the index of a file of `size` bytes: 0 for one block,
    /// and otherwise the least level whose full node holds the file.
    pub(crate) fn height(self, size: u64) -> u32 {
        let mut height = 0;
        while self.span(height).is_some_and(|span| span < size) {
            height += 1;
        }
        height
    }
}

/// The profile ID.
impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = if self.modes {
            WORKER_PREFIX
        } else if self.times {
            TIMES_PREFIX
        } else {
            PREFIX
        };
        write!(f, "{prefix}c{}.f{}", self.chunk_bits, self.fanout_bits)
    }
}

/// Parse a profile ID: exactly what `Display` writes.
///
/// Fails with [`Error::Unsupported`] for any other text, such as the ID of
/// another family or generation, and for parameters out of range.
impl FromStr for Profile {
    type Err = Error;

    fn from_str(id: &str) -> Result<Self, Error> {
        if id == "vc.cov.fs.x3.worker.c20.f10" {
            return Ok(Self::WORKER);
        }
        if id == "vc.cov.fs.x2.times.c20.f10" {
            return Ok(Self::TIMESTAMPS);
        }
        if id == "vc.cov.fs.x2.times.c15.f10" {
            return Ok(Self::TIMESTAMPS_32K);
        }
        let parsed = (|| {
            let (chunk, fanout) = id.strip_prefix(PREFIX)?.split_once('.')?;
            let chunk_bits = number(chunk.strip_prefix('c')?)?;
            let fanout_bits = number(fanout.strip_prefix('f')?)?;
            Profile::new(chunk_bits, fanout_bits).ok()
        })();
        parsed.ok_or_else(|| {
            UnsupportedSnafu {
                what: "profile",
                found: id,
            }
            .build()
        })
    }
}

/// A decimal number without a sign or leading zeros.
fn number(text: &str) -> Option<u8> {
    let canonical =
        text.bytes().all(|b| b.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
    canonical.then(|| text.parse().ok()).flatten()
}
