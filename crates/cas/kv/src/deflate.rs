//! Private RFC 1950 zlib encoding and decoding for the key-value CAS.

use std::io::{self, Read, Write};

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};

use covalence_cas_trait::Error;

use super::io_error;

pub(super) fn encode(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    level: u32,
) -> Result<(), Error> {
    let mut encoder = ZlibEncoder::new(writer, Compression::new(level));
    io::copy(reader, &mut encoder).map_err(io_error)?;
    encoder.finish().map_err(io_error)?;
    Ok(())
}

/// A single zlib stream, explicitly requiring its checksum and end marker.
struct Decoding<'a> {
    decoder: Decompress,
    writer: &'a mut dyn Write,
    complete: bool,
}

impl Decoding<'_> {
    /// Consume input and forward decoded bytes, without retaining the block.
    fn step(&mut self, bytes: &[u8]) -> io::Result<(usize, usize)> {
        let mut output = [0; 32 * 1024];
        let before_in = self.decoder.total_in();
        let before_out = self.decoder.total_out();
        let status = self
            .decoder
            .decompress(bytes, &mut output, FlushDecompress::None)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let consumed = (self.decoder.total_in() - before_in) as usize;
        let produced = (self.decoder.total_out() - before_out) as usize;
        self.writer.write_all(&output[..produced])?;
        self.complete = status == Status::StreamEnd;
        Ok((consumed, produced))
    }

    fn finish(&mut self) -> io::Result<()> {
        while !self.complete {
            // Drain any pending output; a successful high-level writer finish
            // alone would not prove that a complete zlib stream was supplied.
            let (_, produced) = self.step(&[])?;
            if !self.complete && produced == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete zlib stream",
                ));
            }
        }
        Ok(())
    }
}

impl Write for Decoding<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut consumed = 0;
        while consumed < bytes.len() {
            if self.complete {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes after zlib stream",
                ));
            }
            let (read, produced) = self.step(&bytes[consumed..])?;
            consumed += read;
            if read == 0 && produced == 0 && !self.complete {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "zlib decoder made no progress",
                ));
            }
        }
        Ok(consumed)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// Decode one stream, retaining only what `writer` accepts.
pub(super) fn decode_to(
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    let mut decoding = Decoding {
        decoder: Decompress::new(true),
        writer,
        complete: false,
    };
    let Some(_) = read(&mut decoding)? else {
        return Ok(None);
    };
    decoding.finish().map_err(io_error)?;
    Ok(Some(()))
}
