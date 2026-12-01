//! Fossil's compressed artifact and delta encodings.

use std::io::Write;

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};

use crate::FossilError;

pub(crate) fn compress(bytes: &[u8]) -> Result<Vec<u8>, FossilError> {
    let size = u32::try_from(bytes.len()).map_err(|_| FossilError::Limit)?;
    let mut encoder = ZlibEncoder::new(size.to_be_bytes().to_vec(), Compression::fast());
    encoder
        .write_all(bytes)
        .map_err(|source| FossilError::Compression { source })?;
    encoder
        .finish()
        .map_err(|source| FossilError::Compression { source })
}

pub(crate) fn inflate(bytes: &[u8], limit: usize) -> Result<Vec<u8>, FossilError> {
    let header = bytes.get(..4).ok_or(FossilError::Corrupt {
        reason: "missing compression header",
    })?;
    let size = u32::from_be_bytes(header.try_into().unwrap()) as usize;
    if size > limit {
        return Err(FossilError::Limit);
    }
    let mut decoder = Decompress::new(true);
    let mut decoded = Vec::with_capacity(size.checked_add(1).ok_or(FossilError::Limit)?);
    let status = decoder
        .decompress_vec(&bytes[4..], &mut decoded, FlushDecompress::Finish)
        .map_err(|_| FossilError::Corrupt {
            reason: "invalid zlib stream",
        })?;
    if status != Status::StreamEnd
        || decoded.len() != size
        || decoder.total_in() != (bytes.len() - 4) as u64
    {
        return Err(FossilError::Corrupt {
            reason: "compressed length or trailing data",
        });
    }
    Ok(decoded)
}

fn invalid_delta() -> FossilError {
    FossilError::Corrupt {
        reason: "invalid delta",
    }
}

fn number(program: &mut &[u8]) -> Result<u32, FossilError> {
    let before = program.len();
    let mut number = 0u32;
    while let Some(&byte) = program.first() {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'A'..=b'Z' => byte - b'A' + 10,
            b'_' => 36,
            b'a'..=b'z' => byte - b'a' + 37,
            b'~' => 63,
            _ => break,
        };
        number = number
            .checked_mul(64)
            .and_then(|n| n.checked_add(digit as u32))
            .ok_or_else(invalid_delta)?;
        *program = &program[1..];
    }
    if program.len() == before {
        return Err(invalid_delta());
    }
    Ok(number)
}

fn consume(program: &mut &[u8], byte: u8) -> Result<(), FossilError> {
    if program.first() != Some(&byte) {
        return Err(invalid_delta());
    }
    *program = &program[1..];
    Ok(())
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

pub(crate) fn apply(base: &[u8], mut program: &[u8], size: usize) -> Result<Vec<u8>, FossilError> {
    if number(&mut program)? as usize != size {
        return Err(invalid_delta());
    }
    consume(&mut program, b'\n')?;
    let mut output = Vec::new();
    loop {
        let count = number(&mut program)?;
        let command = *program.first().ok_or_else(invalid_delta)?;
        program = &program[1..];
        if command == b';' {
            if !program.is_empty() || output.len() != size || checksum(&output) != count {
                return Err(invalid_delta());
            }
            return Ok(output);
        }
        let count = count as usize;
        if count > size - output.len() {
            return Err(invalid_delta());
        }
        match command {
            b'@' => {
                let start = number(&mut program)? as usize;
                consume(&mut program, b',')?;
                let end = start.checked_add(count).ok_or_else(invalid_delta)?;
                output.extend_from_slice(base.get(start..end).ok_or_else(invalid_delta)?);
            }
            b':' => {
                output.extend_from_slice(program.get(..count).ok_or_else(invalid_delta)?);
                program = &program[count..];
            }
            _ => return Err(invalid_delta()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fossil_delta_vector_and_malformed_programs() {
        // Fossil's base-64 integer alphabet: 0x61626300 = 1XObC0.
        assert_eq!(apply(b"abc", b"3\n3@0,1XObC0;", 3).unwrap(), b"abc");
        for program in [
            &b"3\n3@0,0;"[..],
            b"3\n4:abcd0;",
            b"3\n3@1,0;",
            b"3\n3:abc1XObC0;trailing",
            b"3\n~~~~~~~@0,0;",
            b"3\n:abc0;",
            b"3\n3:ab",
            b"3\n3:abc",
        ] {
            assert!(apply(b"abc", program, 3).is_err(), "{program:?}");
        }
    }

    #[test]
    fn compression_checks_limits_lengths_and_trailing_data() {
        let encoded = compress(b"abc").unwrap();
        assert_eq!(inflate(&encoded, 3).unwrap(), b"abc");
        assert!(inflate(&encoded, 2).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(inflate(&trailing, 3).is_err());
        let mut wrong = encoded.clone();
        wrong[3] = 2;
        assert!(inflate(&wrong, 3).is_err());
        assert!(inflate(&encoded[..encoded.len() - 2], 3).is_err());
        assert_eq!(inflate(&compress(b"").unwrap(), 0).unwrap(), b"");
    }
}
