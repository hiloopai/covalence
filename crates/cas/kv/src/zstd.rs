//! Private Zstandard encoding and decoding for the key-value CAS.

use std::io::{self, Read, Write};

use covalence_cas_trait::Error;

use super::io_error;

pub(super) fn encode(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    level: i32,
) -> Result<(), Error> {
    let mut encoder = ::zstd::stream::write::Encoder::new(writer, level).map_err(io_error)?;
    io::copy(reader, &mut encoder).map_err(io_error)?;
    encoder.finish().map_err(io_error)?;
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
