//! Private Zstandard encoding and decoding for the key-value CAS.

use ::zstd::{
    stream::{raw::Decoder, write::Encoder, zio::Writer},
    zstd_safe::{CCtx, CParameter, DCtx, ResetDirective},
};
use covalence_lib_data::Idle;
use std::cell::LazyCell;
use std::io::{self, Read, Write};

use covalence_cas_trait::Error;

use super::io_error;

// One shared bound for all publishers. A pledge selects the window from
// the actual block length; no separate level-1 or thread-local reserve.
pub(super) fn encode(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    level: i32,
    size: u64,
) -> Result<(), Error> {
    static IDLE: Idle<CCtx<'static>> = Idle::new(16);
    let mut context = IDLE.take().unwrap_or_default();
    let mut encoder = Encoder::with_context(writer, &mut context);
    encoder
        .set_parameter(CParameter::CompressionLevel(level))
        .map_err(io_error)?;
    encoder.set_pledged_src_size(Some(size)).map_err(io_error)?;
    io::copy(reader, &mut encoder).map_err(io_error)?;
    encoder.finish().map_err(io_error)?;
    // Never retain failed frames, frame history or parameters. At most
    // 16 × 4 MiB of idle encoder allocations across the process.
    if context.sizeof() <= 4 * 1024 * 1024
        && context.reset(ResetDirective::SessionAndParameters).is_ok()
    {
        IDLE.offer(context);
    }
    Ok(())
}

// A small level-1 frame without a declared size can still need almost
// 1 MiB of decoder scratch. Share up to eight such workspaces across
// readers. Never wait for scratch or hold a lock across a codec call or I/O.
const MAX_DECODER_BYTES: usize = 1024 * 1024;
const MAX_IDLE_DECODERS: usize = 8;
type IdleDecoders = Idle<DCtx<'static>>;

// Delay checkout until the first write. In particular, a pending or missing
// GET doesn't tie up a context or allocate an output buffer.
struct OnDemand<W, F: FnOnce() -> W>(LazyCell<W, F>);
impl<W: Write, F: FnOnce() -> W> Write for OnDemand<W, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Decode all frames, retaining only what `writer` accepts.
pub(super) fn decode_to(
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    static IDLE_DECODERS: IdleDecoders = Idle::new(MAX_IDLE_DECODERS);
    decode_with(&IDLE_DECODERS, writer, read)
}

fn decode_with(
    idle: &IdleDecoders,
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    let mut context = None;
    {
        let slot = &mut context;
        let mut stream = OnDemand(LazyCell::new(move || {
            let decoder = Decoder::with_context(slot.insert(idle.take().unwrap_or_default()));
            Writer::new(writer, decoder)
        }));
        if read(&mut stream)?.is_none() {
            return Ok(None);
        }
        // Unlike flush, finish rejects a missing or truncated frame. zio
        // also keeps the write offset across partial drains and retries.
        stream.0.finish().map_err(io_error)?;
    }
    if let Some(mut context) = context
        && context.sizeof() <= MAX_DECODER_BYTES
        && context.reset(ResetDirective::SessionAndParameters).is_ok()
    {
        idle.offer(context);
    }
    Ok(Some(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spare_count(idle: &IdleDecoders) -> usize {
        let slots: Vec<_> = std::iter::from_fn(|| idle.take()).collect();
        let count = slots.len();
        for slot in slots {
            assert!(idle.offer(slot));
        }
        count
    }

    #[test]
    fn new_frames_declare_their_size_and_small_reads_need_no_large_window() {
        use ::zstd::zstd_safe::get_frame_content_size;
        let payload = [7; 1024];
        let mut frame = Vec::new();
        encode(&mut &payload[..], &mut frame, 1, 1024).unwrap();
        assert_eq!(get_frame_content_size(&frame).unwrap(), Some(1024));
        let legacy = ::zstd::encode_all(&payload[..], 1).unwrap();
        assert_eq!(get_frame_content_size(&legacy).unwrap(), None);
        for bytes in [&frame, &legacy] {
            let idle = Idle::new(1);
            let mut output = Vec::new();
            decode_with(&idle, &mut output, |sink| {
                for part in bytes.chunks(3) {
                    sink.write_all(part).map_err(io_error)?;
                }
                Ok(Some(bytes.len() as u64))
            })
            .unwrap();
            assert_eq!(output, payload);
            if bytes == &frame {
                assert!(idle.take().unwrap().sizeof() <= 128 * 1024);
            }
        }
    }

    #[test]
    fn decoder_checkout_is_lazy_and_nested_reads_have_independent_frames() {
        fn nested(idle: &IdleDecoders, depth: usize) {
            let payload = vec![depth as u8; 512];
            let frame = ::zstd::stream::encode_all(payload.as_slice(), 1).unwrap();
            let mut decoded = Vec::new();
            let available = spare_count(idle);
            decode_with(idle, &mut decoded, |sink| {
                // Even a slow first GET doesn't reserve a workspace.
                assert_eq!(spare_count(idle), available);
                sink.write_all(&frame[..1]).map_err(io_error)?;
                assert_eq!(spare_count(idle), available.saturating_sub(1));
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
        let idle = Idle::new(MAX_IDLE_DECODERS);
        nested(&idle, MAX_IDLE_DECODERS);
        assert_eq!(spare_count(&idle), MAX_IDLE_DECODERS);
        nested(&idle, 1);
        assert_eq!(spare_count(&idle), MAX_IDLE_DECODERS);
    }

    #[test]
    fn only_finished_small_decoder_workspaces_are_reused() {
        let idle = Idle::new(MAX_IDLE_DECODERS);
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
        assert_eq!(spare_count(&idle), 1);
        assert!(decode(&frame[..frame.len() - 1]).is_err());
        assert!(idle.take().is_none());
        assert_eq!(decode(&frame).unwrap(), b"hello");
        frame[5] = 0x90; // 256 MiB still exceeds the decoder's window limit.
        assert!(decode(&frame).is_err());
        assert!(idle.take().is_none());
        frame[5] = 0x58; // A valid 2 MiB window, too large to retain.
        assert_eq!(decode(&frame).unwrap(), b"hello");
        assert!(idle.take().is_none());
    }

    #[test]
    fn reused_context_handles_split_frames_and_rejects_incomplete_streams() {
        let idle = Idle::new(MAX_IDLE_DECODERS);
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
            assert_eq!(spare_count(&idle), 1);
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
            assert!(idle.take().is_none());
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
        let idle = Idle::new(MAX_IDLE_DECODERS);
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
        assert!(idle.take().is_none());
    }

    fn check_frame(mut bytes: &[u8], level: i32) {
        let mut fresh = Encoder::new(Vec::new(), level).unwrap();
        let size = bytes.len() as u64;
        fresh.set_pledged_src_size(Some(size)).unwrap();
        fresh.write_all(bytes).unwrap();
        let mut stored = Vec::new();
        encode(&mut bytes, &mut stored, level, size).unwrap();
        assert_eq!(stored, fresh.finish().unwrap());
    }

    #[test]
    fn concurrent_publishers_produce_independent_frames() {
        let workers = 20;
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
    fn failing_to_finish_a_large_frame_is_not_a_successful_put() {
        let payload = [42; 16_384];
        let error = encode(
            &mut &payload[..],
            &mut &mut [0; 2][..],
            1,
            payload.len() as u64,
        )
        .unwrap_err();
        assert!(matches!(error, Error::Io { source } if source.kind() == io::ErrorKind::WriteZero));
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
            encode(&mut reader, &mut io::sink(), 1, 200_001),
            Err(Error::Io { .. })
        ));
        check_frame(b"after", 1);
    }
}
