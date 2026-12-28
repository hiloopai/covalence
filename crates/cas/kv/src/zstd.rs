//! Private Zstandard encoding and decoding for the key-value CAS.

use std::{
    cell::Cell,
    io::{self, Read, Write},
    sync::atomic::{AtomicUsize, Ordering},
};

use ::zstd::{
    stream::write::Encoder,
    zstd_safe::{CCtx, CParameter, ResetDirective},
};

use covalence_cas_trait::Error;

use super::io_error;

// Keep scratch space only for runs of small objects. Holding it across
// larger writes increased allocator overhead on parallel uploads.
const SMALL_BLOCK_LIMIT: u64 = 16 * 1024;

// At most 16 workers retain a context, each no larger than 4 MiB.
// Larger workspaces (e.g. high compression levels) are never kept.
const MAX_IDLE_BYTES: usize = 4 * 1024 * 1024;
static AVAILABLE: AtomicUsize = AtomicUsize::new(16);

// A permit travels with the workspace, not the thread. Discarding a
// workspace or exiting the thread makes room for another worker.
struct Permit;

impl Permit {
    fn acquire() -> Option<Self> {
        AVAILABLE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        AVAILABLE.fetch_add(1, Ordering::Relaxed);
    }
}

thread_local! {
    static IDLE: Cell<Option<(CCtx<'static>, Permit)>> = const { Cell::new(None) };
}

pub(super) fn encode(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    level: i32,
) -> Result<(), Error> {
    // Take ownership before calling user I/O: a nested put gets its own
    // context. During thread-local teardown the slot may be unavailable.
    let (context, permit) = IDLE.try_with(Cell::take).ok().flatten().unzip();
    let mut context = context.unwrap_or_default();
    let mut encoder = Encoder::with_context(writer, &mut context);
    encoder
        .set_parameter(CParameter::CompressionLevel(level))
        .map_err(io_error)?;
    let bytes = io::copy(reader, &mut encoder).map_err(io_error)?;
    encoder.finish().map_err(io_error)?;

    // Failed streams drop their context. Reuse only the allocation, never
    // the frame history or parameters (including the compression level).
    if bytes < SMALL_BLOCK_LIMIT
        && context.sizeof() <= MAX_IDLE_BYTES
        && context.reset(ResetDirective::SessionAndParameters).is_ok()
        && let Some(permit) = permit.or_else(Permit::acquire)
    {
        let _ = IDLE.try_with(|slot| slot.set(Some((context, permit))));
    }
    Ok(())
}

/// Decode all frames, retaining only what `writer` accepts.
pub(super) fn decode_to(
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    let decoder = ::zstd::stream::raw::Decoder::new().map_err(io_error)?;
    let mut decoding = ::zstd::stream::zio::Writer::new(writer, decoder);
    let Some(_) = read(&mut decoding)? else {
        return Ok(None);
    };
    decoding.finish().map_err(io_error)?;
    Ok(Some(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_frame(mut bytes: &[u8], level: i32) {
        let mut fresh = Encoder::new(Vec::new(), level).unwrap();
        fresh.write_all(bytes).unwrap();
        let mut stored = Vec::new();
        encode(&mut bytes, &mut stored, level).unwrap();
        assert_eq!(stored, fresh.finish().unwrap());
    }

    #[test]
    fn successive_blocks_match_fresh_encoders() {
        let large = b"repeated across frames".repeat(20_000);
        for level in [3, 3, 1, -2, 0, 6, 1] {
            check_frame(&large, level);
            check_frame(b"", level);
            check_frame(&large[..1000], level);
        }
    }

    #[test]
    fn a_large_block_releases_the_idle_workspace() {
        check_frame(b"small", 3);
        check_frame(&[42; 16 * 1024], 3);
        assert!(IDLE.take().is_none());
        check_frame(b"small again", 1);
    }

    #[test]
    fn a_nested_put_and_a_failed_stream_leave_the_next_frame_independent() {
        struct Fail;
        impl Read for Fail {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                check_frame(b"nested", 3);
                Err(io::Error::other("source failed"))
            }
        }

        check_frame(b"before", 1);
        let mut reader = io::repeat(42).take(200_000).chain(Fail);
        assert!(matches!(
            encode(&mut reader, &mut io::sink(), 1),
            Err(Error::Io { .. })
        ));
        check_frame(b"after", 1);
    }
}
