use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Mutex,
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

pub(super) struct Store(Mutex<Archive>);

struct Archive {
    blocks: HashMap<Blake3, (u64, usize)>,
    bytes: u64,
    writer: BufWriter<File>,
    reader: File,
}

impl Store {
    pub(super) fn new(directory: &Path) -> io::Result<Self> {
        let file = tempfile::NamedTempFile::new_in(directory)?;
        let reader = file.reopen()?;
        Ok(Self(Mutex::new(Archive {
            blocks: HashMap::new(),
            bytes: 0,
            writer: BufWriter::with_capacity(8 << 20, file.into_file()),
            reader,
        })))
    }

    pub(super) fn finish(&self) -> io::Result<(usize, u64)> {
        let mut archive = self.0.lock().unwrap();
        archive.writer.flush()?;
        assert_eq!(archive.bytes, archive.reader.metadata()?.len());
        Ok((archive.blocks.len(), archive.bytes))
    }
}

impl Get for Store {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        let mut archive = self.0.lock().unwrap();
        let Some(&(offset, len)) = key.raw_blake3().and_then(|raw| archive.blocks.get(&raw)) else {
            return Ok(None);
        };
        let buffer = archive.writer.buffer();
        let flushed = archive.bytes - buffer.len() as u64;
        if offset >= flushed {
            let start = (offset - flushed) as usize;
            return Ok(Some(Bytes::copy_from_slice(&buffer[start..start + len])));
        }
        let mut data = vec![0; len];
        archive
            .reader
            .seek(SeekFrom::Start(offset))
            .and_then(|_| archive.reader.read_exact(&mut data))
            .map_err(|source| Error::Io { source })?;
        Ok(Some(data.into()))
    }
}

impl Put for Store {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        let key = Blake3::of(&bytes);
        let mut archive = self.0.lock().unwrap();
        let Archive {
            blocks,
            bytes: offset,
            writer,
            ..
        } = &mut *archive;
        if let std::collections::hash_map::Entry::Vacant(slot) = blocks.entry(key) {
            writer
                .write_all(&bytes)
                .map_err(|source| Error::Io { source })?;
            slot.insert((*offset, bytes.len()));
            *offset += bytes.len() as u64;
        }
        Ok(key.into())
    }
}

impl AsyncGet for Store {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for Store {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Store {}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_lib_error::BoxError;

    #[test]
    fn retained_blocks_survive_flush_and_are_counted_once() -> Result<(), BoxError> {
        let scratch = tempfile::tempdir()?;
        let store = Store::new(scratch.path())?;
        let first = Bytes::from_static(b"first");
        let second = Bytes::from_static(b"second");
        let first_key = store.put(first.clone())?;
        assert_eq!(store.get_unchecked(&first_key)?, Some(first.clone()));
        assert_eq!(store.finish()?, (1, 5));
        let second_key = store.put(second.clone())?;
        assert_eq!(store.put(first.clone())?, first_key);
        assert_eq!(store.get_unchecked(&first_key)?, Some(first));
        assert_eq!(store.get_unchecked(&second_key)?, Some(second));
        assert_eq!(store.finish()?, (2, 11));
        Ok(())
    }
}
