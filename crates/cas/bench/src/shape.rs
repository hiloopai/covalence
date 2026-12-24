use std::ops::Range;

use covalence_lib_rand::{Rng, RngCore, SeedableRng, rngs::StdRng};

use crate::Case;

/// A workload: how many reads of one blob, and how much of it each read wants.
///
/// The four corners in [`Shape::ALL`] each stress a different cost. Use the
/// same ones everywhere, so that results compare across crates and languages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// The last part of a benchmark's name.
    pub name: &'static str,
    /// The size of the blob in bytes.
    pub blob: usize,
    /// How many reads one iteration makes.
    pub reads: usize,
    /// The length of each read at a random offset, or `None` for whole reads.
    pub range: Option<usize>,
}

impl Shape {
    /// 1,000 whole reads of 128 bytes: the fixed cost of a call.
    pub const TINY: Self = Self {
        name: "tiny",
        blob: 128,
        reads: 1000,
        range: None,
    };
    /// 20 random 64 KiB ranges of 2 MiB: work repeated for each request.
    pub const RANDOM: Self = Self {
        name: "random",
        blob: 2 << 20,
        reads: 20,
        range: Some(64 << 10),
    };
    /// One whole read of 16 MiB: the cost of a byte.
    pub const FAT: Self = Self {
        name: "fat",
        blob: 16 << 20,
        reads: 1,
        range: None,
    };
    /// One 4 KiB range of 1 MiB: what a cache miss costs, and a hit saves.
    pub const CACHE: Self = Self {
        name: "cache",
        blob: 1 << 20,
        reads: 1,
        range: Some(4 << 10),
    };
    /// The four corners.
    pub const ALL: [Self; 4] = [Self::TINY, Self::RANDOM, Self::FAT, Self::CACHE];

    /// The blob: pseudorandom bytes, the same on every run.
    pub fn payload(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.blob];
        StdRng::seed_from_u64(42).fill_bytes(&mut bytes);
        bytes
    }

    /// The part of the blob that each read wants, the same on every run.
    pub fn windows(&self) -> Vec<Range<usize>> {
        let mut rng = StdRng::seed_from_u64(206);
        (0..self.reads)
            .map(|_| match self.range {
                Some(len) => {
                    let start = rng.random_range(0..=self.blob - len);
                    start..start + len
                }
                None => 0..self.blob,
            })
            .collect()
    }

    /// The case of making every read once.
    pub fn read(&self, operation: &'static str) -> Case {
        Case {
            operation,
            shape: self.name,
            ops: self.reads as u64,
            payload_bytes: (self.reads * self.range.unwrap_or(self.blob)) as u64,
        }
    }

    /// The case of writing the blob once.
    pub fn write(&self, operation: &'static str) -> Case {
        Case {
            operation,
            shape: self.name,
            ops: 1,
            payload_bytes: self.blob as u64,
        }
    }
}
