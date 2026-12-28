//! Private single-stream Brotli encoding and decoding for the key-value CAS.

use std::io::{self, Read, Write};

use ::brotli::{BrotliCompress, DecompressorWriter, enc::BrotliEncoderParams};

use covalence_cas_trait::Error;

use super::io_error;

fn params(level: u32) -> BrotliEncoderParams {
    BrotliEncoderParams {
        quality: level as i32,
        // The ordinary Brotli window, rather than the large-window extension.
        lgwin: 22,
        ..BrotliEncoderParams::default()
    }
}

pub(super) fn encode(
    mut reader: &mut dyn Read,
    mut writer: &mut dyn Write,
    level: u32,
) -> Result<(), Error> {
    BrotliCompress(&mut reader, &mut writer, &params(level)).map_err(io_error)?;
    Ok(())
}

/// The decoder stops at one stream; additional input is an error here.
struct SingleStream<'a> {
    decoder: DecompressorWriter<&'a mut dyn Write>,
    first: bool,
}

impl Write for SingleStream<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.first
            && let Some(first) = bytes.first()
        {
            self.first = false;
            // RFC 7932 reserves the seven-bit WBITS prefix 0x11.
            // The library otherwise accepts the nonstandard large-window
            // extension using that prefix. Reject it before large-window allocation.
            if first & 0x7f == 0x11 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "large-window Brotli is not an RFC 7932 stream",
                ));
            }
        }
        let consumed = self.decoder.write(bytes)?;
        if consumed == 0 && !bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing bytes after Brotli stream",
            ));
        }
        Ok(consumed)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.decoder.flush()
    }
}

/// Decode one stream, retaining only what `writer` accepts.
pub(super) fn decode_to(
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    let mut decoding = SingleStream {
        decoder: DecompressorWriter::new(writer, 32 * 1024),
        first: true,
    };
    let Some(_) = read(&mut decoding)? else {
        return Ok(None);
    };
    // close requires ResultSuccess and preserves any sink I/O error during
    // its final drain. into_inner alone would discard that error's details.
    decoding.decoder.close().map_err(io_error)?;
    decoding.decoder.into_inner().map_err(|_| {
        io_error(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete or invalid Brotli stream",
        ))
    })?;
    Ok(Some(()))
}
