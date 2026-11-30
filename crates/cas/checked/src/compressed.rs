use std::io::{self, Write};
use std::sync::Arc;

use covalence_cas_kv::{Compression, KvCas};
use covalence_cas_trait::Error as CasError;
use covalence_kv_memory::MemoryKv;
use covalence_kv_trait::{Error as KvError, Kv, KvFuture, Op, ready};
use covalence_lib_data::Bytes;

use crate::Error;

/// A key-value source that can bound a stored payload before decoding.
pub trait BoundedKv: Kv {
    /// Write the complete stored value, or return `None` without writing on a miss.
    ///
    /// Return [`Error::Budget`] if the value exceeds `max_bytes`. Enforce
    /// the limit before fetching an oversized payload, not just at the
    /// sink. Stop on sink failure. The default returns [`Error::Unsupported`]
    /// without accessing storage.
    fn get_to_bounded(
        &self,
        _key: &[u8],
        _writer: &mut dyn Write,
        _max_bytes: u64,
    ) -> Result<Option<u64>, Error> {
        Err(Error::Unsupported)
    }
}

impl BoundedKv for MemoryKv {
    fn get_to_bounded(
        &self,
        key: &[u8],
        writer: &mut dyn Write,
        max_bytes: u64,
    ) -> Result<Option<u64>, Error> {
        let Some(value) = self.get(key).map_err(kv_error)? else {
            return Ok(None);
        };
        let len = value.len() as u64;
        if len > max_bytes {
            return Err(Error::Budget);
        }
        writer.write_all(&value)?;
        Ok(Some(len))
    }
}

fn kv_error(source: KvError) -> Error {
    CasError::Backend {
        source: Box::new(source),
    }
    .into()
}

pub(crate) fn bounded_cas(
    source: Arc<dyn BoundedKv>,
    compression: Compression,
    max_stored_bytes: u64,
) -> KvCas {
    KvCas::new(Arc::new(ReadBound {
        source,
        max_stored_bytes,
    }))
    .with_compression(compression)
}

pub(crate) fn decode_error(error: CasError) -> Error {
    match error {
        CasError::Io { source } => source
            .downcast()
            .unwrap_or_else(|source| Error::Io { source }),
        error => error.into(),
    }
}

struct ReadBound {
    source: Arc<dyn BoundedKv>,
    max_stored_bytes: u64,
}

impl Kv for ReadBound {
    fn get(&self, _: &[u8]) -> Result<Option<Bytes>, KvError> {
        Err(Op::Get.unsupported())
    }

    fn get_to(&self, key: &[u8], writer: &mut dyn Write) -> Result<Option<u64>, KvError> {
        self.source
            .get_to_bounded(key, writer, self.max_stored_bytes)
            .map_err(|error| KvError::Io {
                source: io::Error::other(error),
            })
    }

    fn put(&self, key: &[u8], value: Bytes) -> Result<(), KvError> {
        self.source.put(key, value)
    }

    fn put_new(&self, key: &[u8], value: Bytes) -> Result<bool, KvError> {
        self.source.put_new(key, value)
    }

    fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
        ready(self.get(key))
    }

    fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
        self.source.aput(key, value)
    }
}
