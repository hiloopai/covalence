use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

pub struct DirectoryCas(pub PathBuf);

pub(super) fn backend(error: io::Error) -> Error {
    Error::Backend {
        source: Box::new(error),
    }
}

impl DirectoryCas {
    fn path(&self, key: Blake3) -> PathBuf {
        self.0.join(key.to_string())
    }

    fn write(directory: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut block = tempfile::NamedTempFile::new_in(directory)?;
        block.write_all(bytes)?;
        block.persist(path)?;
        Ok(())
    }
}

impl Get for DirectoryCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        let Some(key) = key.raw_blake3() else {
            return Ok(None);
        };
        match fs::read(self.path(key)) {
            Ok(bytes) => Ok(Some(bytes.into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }
}

impl AsyncGet for DirectoryCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for DirectoryCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        let key = Blake3::of(&bytes);
        Self::write(&self.0, &self.path(key), &bytes).map_err(backend)?;
        Ok(key.into())
    }
}

impl AsyncPut for DirectoryCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for DirectoryCas {}
