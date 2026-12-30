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
        raw::{Decoder, InBuffer, Operation, OutBuffer},
        write::Encoder,
    },
    zstd_safe::{CCtx, CParameter, DCtx, ResetDirective},
};

use covalence_cas_trait::Error;

use super::io_error;

// Larger writes can increase allocator overhead if we retain their
// workspaces. Make an exception for Lake's level-1 streams, but only
// when the actual allocation still fits a small shared slot.
const SMALL_BLOCK_LIMIT: u64 = 16 * 1024;

// Leave four shared slots for publishers that outnumber the local slots.
// Split the rest of the 64 MiB idle budget evenly (3.5 MiB per worker).
const LOCAL_SLOTS: usize = 16;
const SHARED_SLOTS: usize = 4;
const MAX_SHARED_BYTES: usize = 2 * 1024 * 1024;
const MAX_IDLE_BYTES: usize = (64 * 1024 * 1024 - SHARED_SLOTS * MAX_SHARED_BYTES) / LOCAL_SLOTS;
static AVAILABLE: AtomicUsize = AtomicUsize::new(LOCAL_SLOTS);
static SHARED: SharedEncoders = SharedEncoders(Mutex::new(Vec::new()));

// Contention is a cache miss. Never hold this lock across a codec call or I/O.
struct SharedEncoders(Mutex<Vec<CCtx<'static>>>);

impl SharedEncoders {
    fn take(&self) -> Option<CCtx<'static>> {
        self.0.try_lock().ok()?.pop()
    }

    fn offer(&self, context: CCtx<'static>) {
        if context.sizeof() <= MAX_SHARED_BYTES
            && let Ok(mut idle) = self.0.try_lock()
            && idle.len() < SHARED_SLOTS
        {
            idle.push(context);
        }
    }
}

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
    let context = context.or_else(|| SHARED.take()).unwrap_or_default();
    if let Some(context) = encode_frame(context, reader, writer, level)? {
        if let Some(permit) = permit.or_else(Permit::acquire) {
            let _ = IDLE.try_with(|slot| slot.set(Some((context, permit))));
        } else {
            SHARED.offer(context);
        }
    }
    Ok(())
}

// Return only reusable scratch. Failed streams drop their context.
fn encode_frame(
    mut context: CCtx<'static>,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    level: i32,
) -> Result<Option<CCtx<'static>>, Error> {
    let mut encoder = Encoder::with_context(writer, &mut context);
    encoder
        .set_parameter(CParameter::CompressionLevel(level))
        .map_err(io_error)?;
    let bytes = io::copy(reader, &mut encoder).map_err(io_error)?;
    encoder.finish().map_err(io_error)?;

    let limit = if bytes < SMALL_BLOCK_LIMIT {
        MAX_IDLE_BYTES
    } else if level == 1 {
        MAX_SHARED_BYTES
    } else {
        return Ok(None);
    };
    // Reuse only the allocation, never frame history or parameters.
    if context.sizeof() <= limit && context.reset(ResetDirective::SessionAndParameters).is_ok() {
        Ok(Some(context))
    } else {
        Ok(None)
    }
}

// A small level-1 frame without a declared size can still need almost
// 1 MiB of decoder scratch. Share up to eight such workspaces across
// readers. Never wait for scratch or hold a lock across a codec call or I/O.
const MAX_DECODER_BYTES: usize = 1024 * 1024;
const MAX_IDLE_DECODERS: usize = 8;
// Keep the same output chunk size as zstd's streaming writer, but return
// the allocation with the context. At most eight idle buffers (256 KiB).
const OUTPUT_CHUNK: usize = 32 * 1024;

struct Scratch {
    context: DCtx<'static>,
    output: Vec<u8>,
    complete: bool,
}

type IdleDecoders = Mutex<Vec<Scratch>>;

struct Decoding<'a> {
    idle: &'a IdleDecoders,
    writer: &'a mut dyn Write,
    scratch: Option<Scratch>,
    offset: usize,
}

impl Decoding<'_> {
    // Check out scratch only when the GET produces data. Drain the previous
    // chunk before consuming more input, keeping the offset across retries.
    fn ready(&mut self) -> io::Result<&mut Scratch> {
        let scratch = self.scratch.get_or_insert_with(|| {
            self.idle
                .try_lock()
                .ok()
                .and_then(|mut idle| idle.pop())
                .unwrap_or_else(|| Scratch {
                    context: DCtx::default(),
                    output: Vec::with_capacity(OUTPUT_CHUNK),
                    complete: false,
                })
        });
        while self.offset < scratch.output.len() {
            match self.writer.write(&scratch.output[self.offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.offset += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.offset = 0;
        scratch.output.clear();
        Ok(scratch)
    }

    fn finish(mut self) -> io::Result<()> {
        let scratch = self.ready()?;
        Decoder::with_context(&mut scratch.context).finish(
            &mut OutBuffer::around(&mut scratch.output),
            scratch.complete,
        )?;
        scratch.complete = false;
        if let Some(mut scratch) = self.scratch
            && scratch.context.sizeof() <= MAX_DECODER_BYTES
            && scratch
                .context
                .reset(ResetDirective::SessionAndParameters)
                .is_ok()
            && let Ok(mut idle) = self.idle.try_lock()
            && idle.len() < MAX_IDLE_DECODERS
        {
            idle.push(scratch);
        }
        Ok(())
    }
}

impl Write for Decoding<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut input = InBuffer::around(bytes);
        loop {
            let scratch = self.ready()?;
            let mut decoder = Decoder::with_context(&mut scratch.context);
            if std::mem::take(&mut scratch.complete) {
                decoder.reinit()?;
            }
            scratch.complete =
                decoder.run(&mut input, &mut OutBuffer::around(&mut scratch.output))? == 0;
            // Report consumed bytes before any fallible downstream write.
            // A full chunk may need draining without consuming any input.
            if input.pos() > 0 || bytes.is_empty() {
                return Ok(input.pos());
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut scratch = self.ready()?;
        loop {
            let remaining = Decoder::with_context(&mut scratch.context)
                .flush(&mut OutBuffer::around(&mut scratch.output))?;
            scratch = self.ready()?;
            if remaining == 0 {
                return self.writer.flush();
            }
        }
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
    let mut decoding = Decoding {
        idle,
        writer,
        scratch: None,
        offset: 0,
    };
    let Some(_) = read(&mut decoding)? else {
        return Ok(None);
    };
    decoding.finish().map_err(io_error)?;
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

    #[test]
    fn reused_output_handles_split_frames_and_rejects_incomplete_streams() {
        let idle = IdleDecoders::default();
        let payload = b"0123456789".repeat(20_000);
        let frame = ::zstd::stream::encode_all(payload.as_slice(), 1).unwrap();
        let stream = [frame.as_slice(), &frame].concat();
        let mut decoded = Vec::new();
        for split in 0..=stream.len() {
            decoded.clear();
            decode_with(&idle, &mut decoded, |sink| {
                sink.write_all(&stream[..split]).map_err(io_error)?;
                sink.flush().map_err(io_error)?;
                sink.write_all(&stream[split..]).map_err(io_error)?;
                Ok(Some(stream.len() as u64))
            })
            .unwrap();
            assert_eq!(decoded.len(), 2 * payload.len());
            assert!(decoded.chunks(payload.len()).all(|chunk| chunk == payload));
            let pool = idle.lock().unwrap();
            assert_eq!(pool.len(), 1);
            assert!(pool[0].output.is_empty());
            assert_eq!(pool[0].output.capacity(), OUTPUT_CHUNK);
        }
        // No bytes in a present object must not inherit the last frame's
        // completion. A partial second frame must not count as EOF either.
        for invalid in [&[][..], &stream[..stream.len() - 1]] {
            let error = decode_with(&idle, &mut io::sink(), |sink| {
                sink.write_all(invalid).map_err(io_error)?;
                Ok(Some(invalid.len() as u64))
            })
            .unwrap_err();
            assert!(
                matches!(error, Error::Io { source } if source.kind() == io::ErrorKind::UnexpectedEof)
            );
            assert!(idle.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn retry_after_a_partial_drain_does_not_repeat_the_prefix() {
        #[derive(Default)]
        struct Sink {
            calls: usize,
            bytes: Vec<u8>,
        }
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                match self.calls {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => self.bytes.write(&bytes[..2]),
                    3 => Err(io::ErrorKind::WouldBlock.into()),
                    _ => self.bytes.write(bytes),
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let idle = IdleDecoders::default();
        let frame = ::zstd::stream::encode_all(&b"hello"[..], 1).unwrap();
        let mut output = Sink::default();
        decode_with(&idle, &mut output, |sink| {
            sink.write_all(&frame).map_err(io_error)?;
            assert_eq!(
                sink.write(&frame).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            sink.write_all(&frame).map_err(io_error)?;
            Ok(Some(2 * frame.len() as u64))
        })
        .unwrap();
        assert_eq!(output.bytes, b"hellohello");
        let error = decode_with(&idle, &mut &mut [][..], |sink| {
            sink.write_all(&frame).map_err(io_error)?;
            Ok(Some(frame.len() as u64))
        })
        .unwrap_err();
        assert!(matches!(error, Error::Io { source } if source.kind() == io::ErrorKind::WriteZero));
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
    fn overflow_scratch_is_bounded_and_contention_is_a_miss() {
        let shared = SharedEncoders(Mutex::new(Vec::new()));
        for _ in 0..=SHARED_SLOTS {
            shared.offer(CCtx::default());
        }
        let guard = shared.0.lock().unwrap();
        assert_eq!(guard.len(), SHARED_SLOTS);
        assert!(shared.take().is_none());
        drop(guard);
        for _ in 0..SHARED_SLOTS {
            assert!(shared.take().is_some());
        }
        let guard = shared.0.lock().unwrap();
        shared.offer(CCtx::default());
        drop(guard);
        assert!(shared.take().is_none());

        let mut large = CCtx::default();
        let mut encoder = Encoder::with_context(io::sink(), &mut large);
        encoder
            .set_parameter(CParameter::CompressionLevel(6))
            .unwrap();
        encoder.write_all(b"large workspace").unwrap();
        encoder.finish().unwrap();
        large.reset(ResetDirective::SessionAndParameters).unwrap();
        assert!(large.sizeof() > MAX_SHARED_BYTES);
        shared.offer(large);
        assert!(shared.take().is_none());
    }

    #[test]
    fn more_publishers_than_local_slots_still_produce_independent_frames() {
        let workers = LOCAL_SLOTS + 4;
        std::thread::scope(|scope| {
            for worker in 0..workers {
                scope.spawn(move || {
                    let payload = [worker as u8; 1024];
                    for level in [1, 1, -2, 1, 3, 1] {
                        check_frame(&payload, level);
                    }
                });
            }
        });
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
    fn a_large_level_three_block_releases_the_idle_workspace() {
        check_frame(b"small", 3);
        check_frame(&[42; 16 * 1024], 3);
        assert!(IDLE.take().is_none());
        check_frame(b"small again", 1);
    }

    #[test]
    fn large_level_one_streams_return_independent_bounded_scratch() {
        // Exercise the retention boundary without competing for global permits.
        let payload = b"large streamed artifact".repeat(32_000);
        let mut context = CCtx::default();
        for mut bytes in [&payload[..16_384], &payload, b"", &payload] {
            let mut stored = Vec::new();
            let expected = ::zstd::encode_all(bytes, 1).unwrap();
            context = encode_frame(context, &mut bytes, &mut stored, 1)
                .unwrap()
                .unwrap();
            assert!(context.sizeof() <= MAX_SHARED_BYTES);
            assert_eq!(stored, expected);
        }
        // A level change must still encode a fresh frame, and other levels
        // must discard even compact workspaces at the large-block boundary.
        let mut stored = Vec::new();
        let bytes = &payload[..16_384];
        let idle = encode_frame(context, &mut &payload[..16_384], &mut stored, -1).unwrap();
        assert!(idle.is_none());
        assert_eq!(stored, ::zstd::encode_all(bytes, -1).unwrap());
    }

    #[test]
    fn failing_to_finish_a_large_frame_is_not_a_successful_put() {
        let payload = [42; 16_384];
        let error = encode(&mut &payload[..], &mut &mut [0; 2][..], 1).unwrap_err();
        assert!(matches!(error, Error::Io { source } if source.kind() == io::ErrorKind::WriteZero));
        assert!(IDLE.take().is_none());
        check_frame(b"after", 1);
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
