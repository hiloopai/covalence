//! The layout that packs one segment's files into one blob.
//!
//! | Bytes | Content |
//! | --- | --- |
//! | any | the files, end to end, in byte order of their names |
//! | `n` | the directory: a DRISL list of `[name, length]`, in the same order |
//! | 4 | `n`, little-endian |
//! | 8 | [`MAGIC`], whose last byte is the version |
//!
//! - One read returns a whole segment, and [`unpack`] copies none of it.
//! - A file's offset is the sum of the lengths before it. With the blob's size,
//!   which the manifest has, a reader can fetch the end first and then ranges.
//! - Equal files make equal bytes. The names and content belong to the engine.
//! - A new layout takes a new version. Readers refuse versions they do not know.

use std::collections::BTreeMap;

use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::Error;

/// A segment's files by name.
pub type Files = BTreeMap<String, Bytes>;

/// The last 8 bytes of a bundle.
pub const MAGIC: [u8; 8] = *b"covseg\0\x01";

const TRAILER: usize = 4 + MAGIC.len();

fn invalid(reason: &'static str) -> Error {
    Error::Bundle { reason }
}

/// Pack files into one blob.
///
/// ```
/// use covalence_cas_search::bundle::{Files, pack, unpack};
///
/// let files = Files::from([("a".into(), "one".into()), ("b".into(), "".into())]);
/// let blob = pack(&files)?;
/// assert_eq!(blob, &b"one\x82\x82\x61a\x03\x82\x61b\x00\x09\0\0\0covseg\0\x01"[..]);
/// assert_eq!(unpack(&blob)?, files);
/// # Ok::<(), covalence_cas_search::Error>(())
/// ```
pub fn pack(files: &Files) -> Result<Bytes, Error> {
    let entry = |(name, bytes): (&String, &Bytes)| {
        Value::List(vec![
            Value::String(name.clone()),
            Value::Integer(bytes.len() as i64),
        ])
    };
    let directory = Value::List(files.iter().map(entry).collect())
        .encode()
        .map_err(|_| invalid("the directory cannot be encoded"))?;
    let length =
        u32::try_from(directory.len()).map_err(|_| invalid("the directory is too long"))?;
    let mut blob: Vec<u8> = Vec::with_capacity(
        files.values().map(Bytes::len).sum::<usize>() + directory.len() + TRAILER,
    );
    files
        .values()
        .for_each(|bytes| blob.extend_from_slice(bytes));
    blob.extend_from_slice(&directory);
    blob.extend_from_slice(&length.to_le_bytes());
    blob.extend_from_slice(&MAGIC);
    Ok(blob.into())
}

/// Read a bundle. The files share its memory.
pub fn unpack(blob: &Bytes) -> Result<Files, Error> {
    let rest = blob
        .strip_suffix(&MAGIC)
        .ok_or_else(|| invalid("unknown layout or version"))?;
    let (rest, length) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| invalid("truncated"))?;
    let end = rest
        .len()
        .checked_sub(u32::from_le_bytes(*length) as usize)
        .ok_or_else(|| invalid("truncated"))?;
    let Ok(Value::List(entries)) = Value::decode(&rest[end..]) else {
        return Err(invalid("unreadable directory"));
    };
    let mut files = Files::new();
    let mut start = 0usize;
    for entry in entries {
        let Value::List(entry) = entry else {
            return Err(invalid("unreadable directory"));
        };
        let [Value::String(name), Value::Integer(length)] = entry.as_slice() else {
            return Err(invalid("unreadable directory"));
        };
        let stop = usize::try_from(*length)
            .ok()
            .and_then(|length| start.checked_add(length))
            .filter(|stop| *stop <= end)
            .ok_or_else(|| invalid("a file is outside the bundle"))?;
        if files.last_key_value().is_some_and(|(last, _)| last >= name) {
            return Err(invalid("files are out of order"));
        }
        files.insert(name.clone(), blob.slice(start..stop));
        start = stop;
    }
    if start == end {
        Ok(files)
    } else {
        Err(invalid("bytes belong to no file"))
    }
}
