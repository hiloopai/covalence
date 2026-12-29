//! Private Zstandard encoding and decoding for the key-value CAS.

use std::{
    cell::Cell,
    io::{self, Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ::zstd::{
    stream::{
        raw::{Decoder, InBuffer, Operation, OutBuffer, WriteBuf},
        write::Encoder,
        zio::Writer,
    },
    zstd_safe::{CCtx, CParameter, DCtx, ResetDirective},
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

// A small level-1 frame without a declared size can still need almost
// 1 MiB of decoder scratch. Share up to eight such workspaces across
// readers. Never wait for scratch or hold a lock across a codec call or I/O.
const MAX_DECODER_BYTES: usize = 1024 * 1024;
const MAX_IDLE_DECODERS: usize = 8;
type IdleDecoders = Mutex<Vec<DCtx<'static>>>;

// Reserve scratch on first use, not while waiting on a GET. Delegate all
// frame handling, including resets between concatenated frames, to zstd.
struct LazyDecoder<'a> {
    idle: &'a IdleDecoders,
    context: Option<DCtx<'static>>,
}

impl LazyDecoder<'_> {
    fn decoder(&mut self) -> Decoder<'_> {
        let context = self.context.get_or_insert_with(|| {
            self.idle
                .try_lock()
                .ok()
                .and_then(|mut idle| idle.pop())
                .unwrap_or_default()
        });
        Decoder::with_context(context)
    }

    fn recycle(self) {
        if let Some(mut context) = self.context
            && context.sizeof() <= MAX_DECODER_BYTES
            && context.reset(ResetDirective::SessionAndParameters).is_ok()
            && let Ok(mut idle) = self.idle.try_lock()
            && idle.len() < MAX_IDLE_DECODERS
        {
            idle.push(context);
        }
    }
}

impl Operation for LazyDecoder<'_> {
    fn run<C: WriteBuf + ?Sized>(
        &mut self,
        input: &mut InBuffer<'_>,
        output: &mut OutBuffer<'_, C>,
    ) -> io::Result<usize> {
        self.decoder().run(input, output)
    }

    fn flush<C: WriteBuf + ?Sized>(&mut self, output: &mut OutBuffer<'_, C>) -> io::Result<usize> {
        self.decoder().flush(output)
    }

    fn reinit(&mut self) -> io::Result<()> {
        self.decoder().reinit()
    }

    fn finish<C: WriteBuf + ?Sized>(
        &mut self,
        output: &mut OutBuffer<'_, C>,
        finished: bool,
    ) -> io::Result<usize> {
        self.decoder().finish(output, finished)
    }
}

/// Decode all frames, retaining only what `writer` accepts.
pub(super) fn decode_to(
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    static IDLE_DECODERS: IdleDecoders = Mutex::new(Vec::new());
    decode_with(&IDLE_DECODERS, writer, read)
}

fn decode_with(
    idle: &IdleDecoders,
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    let decoder = LazyDecoder {
        idle,
        context: None,
    };
    let mut decoding = Writer::new(writer, decoder);
    let Some(_) = read(&mut decoding)? else {
        return Ok(None);
    };
    decoding.finish().map_err(io_error)?;
    decoding.into_inner().1.recycle();
    Ok(Some(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_checkout_is_lazy_and_nested_reads_have_independent_frames() {
        fn nested(idle: &IdleDecoders, depth: usize) {
            let payload = vec![depth as u8; 512];
            let frame = ::zstd::stream::encode_all(payload.as_slice(), 1).unwrap();
            let mut decoded = Vec::new();
            let available = idle.try_lock().unwrap().len();
            decode_with(idle, &mut decoded, |sink| {
                // Even a slow first GET doesn't reserve a workspace.
                assert_eq!(idle.try_lock().unwrap().len(), available);
                sink.write_all(&frame[..1]).map_err(io_error)?;
                assert_eq!(idle.try_lock().unwrap().len(), available.saturating_sub(1));
                if depth > 0 {
                    nested(idle, depth - 1);
                }
                sink.write_all(&frame[1..]).map_err(io_error)?;
                sink.write_all(&frame).map_err(io_error)?;
                Ok(Some(2 * frame.len() as u64))
            })
            .unwrap();
            assert_eq!(decoded, payload.repeat(2));
        }
        let idle = IdleDecoders::default();
        nested(&idle, MAX_IDLE_DECODERS);
        assert_eq!(idle.lock().unwrap().len(), MAX_IDLE_DECODERS);
        nested(&idle, 1);
        assert_eq!(idle.lock().unwrap().len(), MAX_IDLE_DECODERS);
    }

    #[test]
    fn only_finished_small_decoder_workspaces_are_reused() {
        let idle = IdleDecoders::default();
        let decode = |bytes: &[u8]| {
            let mut decoded = Vec::new();
            decode_with(&idle, &mut decoded, |sink| {
                sink.write_all(bytes).map_err(io_error)?;
                Ok(Some(bytes.len() as u64))
            })?;
            Ok::<_, Error>(decoded)
        };
        // No content size: the streaming decoder needs the declared window.
        let mut frame = *b"\x28\xb5\x2f\xfd\x00\x48\x29\x00\x00hello";
        assert_eq!(decode(&frame).unwrap(), b"hello");
        assert_eq!(idle.lock().unwrap().len(), 1);
        assert!(decode(&frame[..frame.len() - 1]).is_err());
        assert!(idle.lock().unwrap().is_empty());
        assert_eq!(decode(&frame).unwrap(), b"hello");
        frame[5] = 0x90; // 256 MiB still exceeds the decoder's window limit.
        assert!(decode(&frame).is_err());
        assert!(idle.lock().unwrap().is_empty());
        frame[5] = 0x58; // A valid 2 MiB window, too large to retain.
        assert_eq!(decode(&frame).unwrap(), b"hello");
        assert!(idle.lock().unwrap().is_empty());
    }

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
