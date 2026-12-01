use std::io::{self, ErrorKind, Read};

use fastcdc::v2020::{self, FastCDC, StreamCDC};

use crate::{Error, MAX_CHUNK_SIZE};

/// Validated FastCDC v2020 chunk sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkerConfig {
    min: usize,
    avg: usize,
    max: usize,
}

impl Default for ChunkerConfig {
    fn default() -> Self {
        Self {
            min: 8 * 1024,
            avg: 64 * 1024,
            max: MAX_CHUNK_SIZE,
        }
    }
}

impl ChunkerConfig {
    /// Set minimum, target average and maximum chunk sizes in bytes.
    ///
    /// Sizes must be even, ordered, fit FastCDC's supported ranges, and fit the
    /// Xorb chunk size limit. The final chunk may be shorter than the minimum.
    pub fn new(min: usize, avg: usize, max: usize) -> Result<Self, Error> {
        if !(v2020::MINIMUM_MIN..=v2020::MINIMUM_MAX).contains(&min)
            || !(v2020::AVERAGE_MIN..=v2020::AVERAGE_MAX).contains(&avg)
            || !(v2020::MAXIMUM_MIN..=MAX_CHUNK_SIZE).contains(&max)
            || min > avg
            || avg > max
            || !min.is_multiple_of(2)
            || !avg.is_multiple_of(2)
            || !max.is_multiple_of(2)
        {
            return Err(Error::Invalid {
                field: "FastCDC sizes",
            });
        }
        Ok(Self { min, avg, max })
    }
}

/// Split a slice into borrowed FastCDC chunks.
pub fn chunk_bytes(data: &[u8], config: ChunkerConfig) -> impl Iterator<Item = &[u8]> {
    FastCDC::new(data, config.min, config.avg, config.max)
        .map(move |chunk| &data[chunk.offset..chunk.offset + chunk.length])
}

/// Read owned FastCDC chunks using a bounded window, stopping on error.
pub fn chunk_reader(
    reader: impl Read,
    config: ChunkerConfig,
) -> impl Iterator<Item = Result<Vec<u8>, Error>> {
    struct RetryInterrupted<R>(R);
    impl<R: Read> Read for RetryInterrupted<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                match self.0.read(buf) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    result => return result,
                }
            }
        }
    }
    let mut chunks = StreamCDC::new(RetryInterrupted(reader), config.min, config.avg, config.max);
    let mut failed = false;
    std::iter::from_fn(move || {
        if failed {
            return None;
        }
        let result = chunks.next()?.map(|chunk| chunk.data).map_err(|e| match e {
            v2020::Error::IoError(source) => source.into(),
            other => io::Error::other(other).into(),
        });
        failed = result.is_err();
        Some(result)
    })
}
