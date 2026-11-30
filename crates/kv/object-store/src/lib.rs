#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::{
    future::Future,
    io::{self, Read, Write},
    sync::LazyLock,
};

use covalence_kv_trait::{Error as KvError, Kv, KvFuture, Op};
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::Snafu;
use futures_util::{StreamExt, stream::FuturesUnordered};
use object_store::{
    Attributes, GetOptions, ObjectStore, ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions,
    PutPayload, path::Path,
};
use tokio_util::context::TokioContext;

/// The exact upstream API version accepted by [`ObjectStoreKv`].
pub use object_store;

const PART: u64 = 8 * 1024 * 1024;

/// Errors introduced by the key-value adapter.
///
/// These appear inside [`KvError::Backend`]. Ordinary upstream failures are
/// boxed directly as [`object_store::Error`]. Reader and writer failures use
/// [`KvError::Io`].
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A key cannot be passed to upstream storage unchanged.
    #[snafu(display("invalid object key: {}", key.escape_ascii()))]
    Key {
        /// The rejected key.
        key: Vec<u8>,
    },
    /// The shared runtime could not start.
    #[snafu(display("could not start the object-store runtime: {message}"))]
    Runtime {
        /// Why runtime construction failed.
        message: String,
    },
    /// A successful read returned a different range or length.
    #[snafu(display("object-store response does not match the requested range or length"))]
    Response,
    /// An upload failed and aborting it failed too.
    #[snafu(display("{cause}; aborting the multipart upload also failed: {source}"))]
    Abort {
        /// Why the upload failed.
        cause: Box<KvError>,
        /// Why aborting failed.
        source: object_store::Error,
    },
}

impl From<Error> for KvError {
    fn from(error: Error) -> Self {
        Self::Backend {
            source: Box::new(error),
        }
    }
}

fn backend(error: object_store::Error) -> KvError {
    KvError::Backend {
        source: Box::new(error),
    }
}

fn missing<T>(result: object_store::Result<T>) -> Result<Option<T>, KvError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(object_store::Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(backend(error)),
    }
}

fn path(key: &[u8]) -> Result<Path, KvError> {
    let parsed = str::from_utf8(key)
        .ok()
        .filter(|key| !key.is_empty() && !key.contains('\\'))
        .and_then(|key| Path::parse(key).ok())
        .filter(|path| path.as_ref().as_bytes() == key);
    parsed.ok_or_else(|| Error::Key { key: key.into() }.into())
}

// Kept for the process lifetime: neither nested Tokio block_on nor dropping a
// runtime on an async thread is needed. The calling thread owns !Send I/O.
static RUNTIME: LazyLock<Result<tokio::runtime::Runtime, io::Error>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("covalence-object-store")
        .enable_all()
        .build()
});

fn runtime() -> Result<&'static tokio::runtime::Runtime, KvError> {
    RUNTIME.as_ref().map_err(|error| {
        Error::Runtime {
            message: error.to_string(),
        }
        .into()
    })
}

fn sync<T>(future: impl Future<Output = Result<T, KvError>>) -> Result<T, KvError> {
    let runtime = runtime()?;
    let _entered = runtime.enter();
    futures_executor::block_on(future)
}

fn asynchronous<'a, T: 'a>(
    future: impl Future<Output = Result<T, KvError>> + Send + 'a,
) -> KvFuture<'a, T> {
    Box::pin(async move { TokioContext::new(future, runtime()?.handle().clone()).await })
}

/// A key-value adapter retaining the full upstream object store.
///
/// The store is held by value. The adapter implements [`Clone`] when the
/// store does.
///
/// Keys and I/O follow the rules on the [crate's front page](crate).
#[derive(Clone, Debug)]
pub struct ObjectStoreKv<S: ObjectStore> {
    store: S,
    attributes: Attributes,
    attributes_min_size: u64,
    part_size: u64,
    concurrency: usize,
}

impl<S: ObjectStore> ObjectStoreKv<S> {
    /// Wrap an upstream store without changing its configuration.
    pub fn new(store: S) -> Self {
        Self {
            store,
            attributes: Attributes::new(),
            attributes_min_size: 0,
            part_size: PART,
            concurrency: 1,
        }
    }

    /// Set upstream object attributes for values of at least `min_size` bytes.
    ///
    /// Both whole-value and multipart uploads pass these exact [`Attributes`]
    /// at or above the threshold. Smaller values use empty attributes, leaving
    /// backend defaults in effect. Replaces any earlier configuration.
    pub fn with_attributes(mut self, attributes: Attributes, min_size: u64) -> Self {
        self.attributes = attributes;
        self.attributes_min_size = min_size;
        self
    }

    /// Set multipart part size and the maximum number of uploads in flight.
    ///
    /// Defaults to 8 MiB parts and one upload at a time. Zero counts as one.
    /// Values no larger than the part size use a single PUT. The caller must
    /// choose sizes within the backend's part-size and part-count limits.
    /// Multipart uploads buffer at most `concurrency` parts in this adapter;
    /// the backend may allocate additional buffers.
    pub fn with_multipart(mut self, part_size: u64, concurrency: usize) -> Self {
        self.part_size = part_size.max(1);
        self.concurrency = concurrency.max(1);
        self
    }

    /// The upstream store for operations beyond the key-value trait.
    pub fn object_store(&self) -> &S {
        &self.store
    }

    fn put_attributes(&self, size: u64) -> Attributes {
        if size >= self.attributes_min_size {
            self.attributes.clone()
        } else {
            Attributes::new()
        }
    }

    async fn read(&self, path: &Path) -> Result<Option<Bytes>, KvError> {
        let Some(result) = missing(self.store.get(path).await)? else {
            return Ok(None);
        };
        let size = result.meta.size;
        if result.range != (0..size) {
            return Err(Error::Response.into());
        }
        let bytes = result.bytes().await.map_err(backend)?;
        if bytes.len() as u64 != size {
            return Err(Error::Response.into());
        }
        Ok(Some(bytes))
    }

    async fn read_size(&self, path: &Path) -> Result<Option<u64>, KvError> {
        Ok(missing(self.store.head(path).await)?.map(|meta| meta.size))
    }

    async fn read_range(
        &self,
        path: &Path,
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, KvError> {
        let Some(meta) = missing(self.store.head(path).await)? else {
            return Ok(None);
        };
        if len == 0 || start >= meta.size {
            return Ok(Some(Bytes::new()));
        }
        let end = start.saturating_add(len).min(meta.size);
        let options = GetOptions {
            range: Some((start..end).into()),
            if_match: meta.e_tag,
            version: meta.version,
            ..Default::default()
        };
        let Some(result) = missing(self.store.get_opts(path, options).await)? else {
            return Ok(None);
        };
        if result.range != (start..end) {
            return Err(Error::Response.into());
        }
        let bytes = result.bytes().await.map_err(backend)?;
        if bytes.len() as u64 != end - start {
            return Err(Error::Response.into());
        }
        Ok(Some(bytes))
    }

    async fn write(&self, path: &Path, value: Bytes, mode: PutMode) -> Result<(), KvError> {
        let options = PutOptions {
            mode,
            attributes: self.put_attributes(value.len() as u64),
            ..Default::default()
        };
        self.store
            .put_opts(path, value.into(), options)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn write_bytes(&self, path: &Path, value: Bytes) -> Result<(), KvError> {
        let len = value.len() as u64;
        if len <= self.part_size {
            self.write(path, value, PutMode::Overwrite).await
        } else {
            let mut offset = 0;
            self.multipart(path, len, |count| {
                let end = offset + count as usize;
                let part = value.slice(offset..end);
                offset = end;
                Ok(part)
            })
            .await
        }
    }

    async fn write_from<R: Read + ?Sized>(
        &self,
        path: &Path,
        reader: &mut R,
        len: u64,
    ) -> Result<(), KvError> {
        if len <= self.part_size {
            return self
                .write(path, part(reader, len)?, PutMode::Overwrite)
                .await;
        }
        self.multipart(path, len, |count| part(reader, count)).await
    }

    async fn multipart(
        &self,
        path: &Path,
        len: u64,
        mut part: impl FnMut(u64) -> Result<Bytes, KvError>,
    ) -> Result<(), KvError> {
        let options = PutMultipartOptions {
            attributes: self.put_attributes(len),
            ..Default::default()
        };
        let mut upload = self
            .store
            .put_multipart_opts(path, options)
            .await
            .map_err(backend)?;
        let mut pending = FuturesUnordered::<object_store::UploadPart>::new();
        let result = async {
            let mut remaining = len;
            while remaining != 0 {
                if pending.len() == self.concurrency {
                    pending
                        .next()
                        .await
                        .expect("nonempty uploads")
                        .map_err(backend)?;
                }
                let count = remaining.min(self.part_size);
                pending.push(upload.put_part(part(count)?.into()));
                remaining -= count;
            }
            while let Some(result) = pending.next().await {
                result.map_err(backend)?;
            }
            upload.complete().await.map_err(backend)?;
            Ok(())
        }
        .await;
        if let Err(cause) = result {
            // Finish in-flight requests before aborting: a late part must not
            // race cleanup. Preserve the first failure if others fail too.
            while pending.next().await.is_some() {}
            if let Err(source) = upload.abort().await {
                return Err(Error::Abort {
                    cause: Box::new(cause),
                    source,
                }
                .into());
            }
            return Err(cause);
        }
        Ok(())
    }

    async fn stream(&self, path: &Path) -> Result<Option<(u64, ByteStream<'static>)>, KvError> {
        let Some(result) = missing(self.store.get(path).await)? else {
            return Ok(None);
        };
        let size = result.meta.size;
        if result.range != (0..size) {
            return Err(Error::Response.into());
        }
        let handle = runtime()?.handle().clone();
        let stream = futures_util::stream::unfold(
            Some((result.into_stream(), size, handle)),
            |state| async move {
                let (mut stream, remaining, handle) = state?;
                match TokioContext::new(stream.next(), handle.clone()).await {
                    Some(Ok(bytes)) if bytes.len() as u64 <= remaining => {
                        let left = remaining - bytes.len() as u64;
                        Some((Ok(bytes), Some((stream, left, handle))))
                    }
                    Some(Ok(_)) => Some((Err(io::ErrorKind::InvalidData.into()), None)),
                    Some(Err(error)) => Some((Err(io::Error::other(error)), None)),
                    None if remaining != 0 => {
                        Some((Err(io::ErrorKind::UnexpectedEof.into()), None))
                    }
                    None => None,
                }
            },
        );
        Ok(Some((size, Box::pin(stream))))
    }

    async fn create(&self, path: &Path, len: u64, payload: PutPayload) -> Result<bool, KvError> {
        let options = PutOptions {
            mode: PutMode::Create,
            attributes: self.put_attributes(len),
            ..Default::default()
        };
        match self.store.put_opts(path, payload, options).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
            Err(error) => Err(backend(error)),
        }
    }

    async fn read_to(&self, path: &Path, writer: &mut dyn Write) -> Result<Option<u64>, KvError> {
        let Some(result) = missing(self.store.get(path).await)? else {
            return Ok(None);
        };
        let size = result.meta.size;
        if result.range != (0..size) {
            return Err(Error::Response.into());
        }
        let mut stream = result.into_stream();
        let mut written = 0u64;
        while let Some(bytes) = stream.next().await {
            let bytes = bytes.map_err(backend)?;
            if bytes.len() as u64 > size - written {
                return Err(Error::Response.into());
            }
            writer
                .write_all(&bytes)
                .map_err(|source| KvError::Io { source })?;
            written += bytes.len() as u64;
        }
        if written != size {
            return Err(Error::Response.into());
        }
        Ok(Some(written))
    }
}

fn part<R: Read + ?Sized>(reader: &mut R, len: u64) -> Result<Bytes, KvError> {
    let mut bytes = Vec::new();
    let read = reader
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(|source| KvError::Io { source })?;
    if read as u64 != len {
        return Err(KvError::Io {
            source: io::ErrorKind::UnexpectedEof.into(),
        });
    }
    Ok(bytes.into())
}

impl<S: ObjectStore> Kv for ObjectStoreKv<S> {
    fn get(&self, key: &[u8]) -> Result<Option<Bytes>, KvError> {
        sync(self.read(&path(key)?))
    }

    fn size(&self, key: &[u8]) -> Result<Option<u64>, KvError> {
        sync(self.read_size(&path(key)?))
    }

    fn get_range(&self, key: &[u8], start: u64, len: u64) -> Result<Option<Bytes>, KvError> {
        sync(self.read_range(&path(key)?, start, len))
    }

    fn put(&self, key: &[u8], value: Bytes) -> Result<(), KvError> {
        sync(self.write_bytes(&path(key)?, value))
    }

    fn put_from(&self, key: &[u8], reader: &mut dyn Read, len: u64) -> Result<(), KvError> {
        sync(self.write_from(&path(key)?, reader, len))
    }

    fn get_to(&self, key: &[u8], writer: &mut dyn Write) -> Result<Option<u64>, KvError> {
        sync(self.read_to(&path(key)?, writer))
    }

    fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
        asynchronous(async move { self.read(&path(key)?).await })
    }

    fn asize<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<u64>> {
        asynchronous(async move { self.read_size(&path(key)?).await })
    }

    fn aget_range<'a>(
        &'a self,
        key: &'a [u8],
        start: u64,
        len: u64,
    ) -> KvFuture<'a, Option<Bytes>> {
        asynchronous(async move { self.read_range(&path(key)?, start, len).await })
    }

    fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
        asynchronous(async move { self.write_bytes(&path(key)?, value).await })
    }

    fn aput_new<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, bool> {
        asynchronous(async move {
            self.create(&path(key)?, value.len() as u64, value.into())
                .await
        })
    }

    fn aput_new_from<'a>(
        &'a self,
        key: &'a [u8],
        mut stream: ByteStream<'static>,
        len: u64,
    ) -> KvFuture<'a, bool> {
        asynchronous(async move {
            // The portable multipart API can only publish by overwriting.
            if len > self.part_size || len > isize::MAX as u64 {
                return Err(Op::PutNew.unsupported());
            }
            let path = path(key)?;
            let mut remaining = len;
            let mut chunks = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|source| KvError::Io { source })?;
                remaining =
                    remaining
                        .checked_sub(chunk.len() as u64)
                        .ok_or_else(|| KvError::Io {
                            source: io::ErrorKind::InvalidData.into(),
                        })?;
                if !chunk.is_empty() {
                    chunks.push(chunk);
                }
            }
            if remaining != 0 {
                return Err(KvError::Io {
                    source: io::ErrorKind::UnexpectedEof.into(),
                });
            }
            self.create(&path, len, chunks.into_iter().collect()).await
        })
    }

    fn aget_stream<'a>(
        &'a self,
        key: &'a [u8],
    ) -> KvFuture<'a, Option<(u64, ByteStream<'static>)>> {
        asynchronous(async move { self.stream(&path(key)?).await })
    }

    fn exists(&self, key: &[u8]) -> Result<bool, KvError> {
        Ok(self.size(key)?.is_some())
    }

    fn aexists<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, bool> {
        asynchronous(async move { Ok(self.read_size(&path(key)?).await?.is_some()) })
    }
}
