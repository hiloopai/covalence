//! Private single-member gzip encoding and decoding for the key-value CAS.

use std::io::{self, Read, Write};

use flate2::{
    Compression,
    write::{GzDecoder, GzEncoder},
};

use covalence_cas_trait::Error;

use super::io_error;

pub(super) fn encode(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    level: u32,
) -> Result<(), Error> {
    let mut encoder = GzEncoder::new(writer, Compression::new(level));
    io::copy(reader, &mut encoder).map_err(io_error)?;
    encoder.finish().map_err(io_error)?;
    Ok(())
}

/// `GzDecoder` stops after one member; additional input is an error here.
struct SingleMember<'a>(GzDecoder<&'a mut dyn Write>);

impl Write for SingleMember<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let consumed = self.0.write(bytes)?;
        if consumed == 0 && !bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing bytes after gzip member",
            ));
        }
        Ok(consumed)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(super) fn decode_to(
    writer: &mut dyn Write,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>, Error>,
) -> Result<Option<()>, Error> {
    let mut decoding = SingleMember(GzDecoder::new(writer));
    let Some(_) = read(&mut decoding)? else {
        return Ok(None);
    };
    // GzDecoder requires all eight trailer bytes, which it accepts only after
    // the DEFLATE body reaches StreamEnd, and checks CRC32 and ISIZE here.
    // Its header parser also checks FHCRC when present.
    decoding.0.finish().map_err(io_error)?;
    Ok(Some(()))
}
