//! Git deltas.

use covalence_lib_error::snafu::{OptionExt, ensure};

use crate::{DeltaSnafu, Error, varint_bits};

/// Apply `delta` to `base`.
///
/// A delta is the base's size and the result's size, each 7 bits per byte,
/// least significant first, then instructions. An instruction with the top
/// bit set copies from the base: bits 0–3 say which of 4 offset bytes follow,
/// bits 4–6 which of 3 size bytes, least significant first, and a size of 0
/// means `0x10000`. Any other nonzero instruction inserts that many bytes,
/// which follow it.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, Error> {
    let (base_len, len, mut rest) = sizes(delta)?;
    ensure!(base_len == base.len(), DeltaSnafu);
    let mut out = Vec::with_capacity(len.min(1 << 26));
    while let Some((&op, tail)) = rest.split_first() {
        rest = tail;
        if op & 0x80 != 0 {
            let mut field = |bits: u8, count: usize| -> Result<usize, Error> {
                let mut value = 0;
                for i in 0..count {
                    if bits & (1 << i) != 0 {
                        let (&byte, tail) = rest.split_first().context(DeltaSnafu)?;
                        rest = tail;
                        value |= usize::from(byte) << (8 * i);
                    }
                }
                Ok(value)
            };
            let offset = field(op, 4)?;
            let size = match field(op >> 4, 3)? {
                0 => 0x10000,
                size => size,
            };
            let end = offset.checked_add(size).context(DeltaSnafu)?;
            out.extend_from_slice(base.get(offset..end).context(DeltaSnafu)?);
        } else {
            ensure!(op != 0, DeltaSnafu);
            let (insert, tail) = rest.split_at_checked(op.into()).context(DeltaSnafu)?;
            out.extend_from_slice(insert);
            rest = tail;
        }
        ensure!(out.len() <= len, DeltaSnafu);
    }
    ensure!(out.len() == len, DeltaSnafu);
    Ok(out)
}

/// The base's and the result's sizes at the start of `delta`, and the rest.
fn sizes(delta: &[u8]) -> Result<(usize, usize, &[u8]), Error> {
    let mut rest = delta;
    let mut size = || -> Result<usize, Error> {
        let (mut value, mut shift) = (0u64, 0);
        loop {
            let (&byte, tail) = rest.split_first().context(DeltaSnafu)?;
            rest = tail;
            value |= varint_bits(byte, shift).context(DeltaSnafu)?;
            shift += 7;
            if byte & 0x80 == 0 {
                return usize::try_from(value).ok().context(DeltaSnafu);
            }
        }
    };
    let (base, result) = (size()?, size()?);
    Ok((base, result, rest))
}
