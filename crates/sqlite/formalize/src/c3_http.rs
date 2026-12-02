//! Read-only access to C3 blocks over synchronous HTTP.

use std::{
    collections::HashMap,
    io::{self, Read},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Op, Put, ready};
use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;
use covalence_wasm_analyzer::{
    BlockId, ExecOutcome,
    wit::{BlobChunks, CasBlobHandle, CasRangeBlobSource, RangeVerifiedBlobSource},
};
use data_encoding::BASE32_NOPAD;
use ureq::http::{Response, header};

pub use covalence_wasm_analyzer::wit::MAX_IDENTITY_BLOCK_BYTES;

/// HTTP activity recorded by a client and its clones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct C3HttpMetrics {
    /// Metadata requests attempted.
    pub head_requests: u64,
    /// Range requests attempted.
    pub range_requests: u64,
    /// Whole-body requests attempted.
    pub full_requests: u64,
    /// Body bytes read by the client.
    pub bytes_received: u64,
}

#[derive(Default)]
struct Counters {
    head: AtomicU64,
    range: AtomicU64,
    full: AtomicU64,
    bytes: AtomicU64,
}

/// A read-only C3 client with identity verification for whole-block reads.
///
/// The default client reads from `https://public-cas.autoresearch.inc`.
///
/// Raw ranges are transport-checked. Use a trusted SQLite manifest to
/// authenticate them before SQLite consumes them.
#[derive(Clone)]
pub struct C3HttpRangeCas {
    base: String,
    agent: ureq::Agent,
    counters: Arc<Counters>,
    layouts: HashMap<BlockId, Arc<BlobChunks>>,
}

impl Default for C3HttpRangeCas {
    fn default() -> Self {
        Self::new("https://public-cas.autoresearch.inc")
    }
}

impl C3HttpRangeCas {
    /// Create a client for a base URL with the C3 BLAKE3 layout.
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').into(),
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .timeout_global(Some(Duration::from_secs(30)))
                .build()
                .into(),
            counters: Arc::default(),
            layouts: HashMap::new(),
        }
    }

    /// Bind a trusted BLAKE3 manifest to the CID whose ranges it authenticates.
    pub fn with_manifest(
        mut self,
        cid: BlockId,
        manifest: &covalence_sqlite_cas::verify::Manifest,
    ) -> Result<Self, ExecOutcome> {
        let digests = (0..manifest.chunks())
            .map(|index| manifest.digest(index)?.try_into().ok())
            .collect::<Option<Vec<[u8; 32]>>>();
        if manifest.hash() != covalence_lib_cid::Multicodec::BLAKE3 {
            return Err(ExecOutcome::CorruptBlob { cid });
        }
        let digests = digests.ok_or(ExecOutcome::CorruptBlob { cid })?;
        self.layouts.insert(
            cid,
            Arc::new(BlobChunks::new(
                manifest.size(),
                manifest.chunk_size(),
                digests,
            )?),
        );
        Ok(self)
    }

    /// Read the current request counters.
    pub fn metrics(&self) -> C3HttpMetrics {
        C3HttpMetrics {
            head_requests: self.counters.head.load(Relaxed),
            range_requests: self.counters.range.load(Relaxed),
            full_requests: self.counters.full.load(Relaxed),
            bytes_received: self.counters.bytes.load(Relaxed),
        }
    }

    fn url(&self, key: &Cid) -> Result<String, Error> {
        let raw = key.raw_blake3().ok_or_else(|| Op::Get.unsupported())?;
        let digest = BASE32_NOPAD.encode(raw.digest()).to_ascii_lowercase();
        Ok(format!("{}/blake3/{digest}/bytes", self.base))
    }

    fn body(&self, response: Response<ureq::Body>, expected: u64) -> Result<Bytes, Error> {
        if response.headers().contains_key(header::CONTENT_ENCODING) {
            return Err(protocol("unexpected C3 content encoding"));
        }
        if response.headers().contains_key(header::CONTENT_LENGTH) && length(&response)? != expected
        {
            return Err(protocol("unexpected C3 content length"));
        }
        let mut bytes = Vec::new();
        let result = response
            .into_body()
            .into_reader()
            .take(expected + 1)
            .read_to_end(&mut bytes);
        self.counters.bytes.fetch_add(bytes.len() as u64, Relaxed);
        result.map_err(backend)?;
        if bytes.len() as u64 != expected {
            return Err(protocol("unexpected C3 body length"));
        }
        Ok(bytes.into())
    }
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Backend {
        source: Box::new(error),
    }
}

fn protocol(message: &'static str) -> Error {
    backend(io::Error::new(io::ErrorKind::InvalidData, message))
}

fn length(response: &Response<ureq::Body>) -> Result<u64, Error> {
    response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| protocol("C3 response lacks a valid content length"))
}

impl Get for C3HttpRangeCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        let url = self.url(key)?;
        self.counters.full.fetch_add(1, Relaxed);
        let response = self
            .agent
            .get(&url)
            .header(header::ACCEPT_ENCODING, "identity")
            .call()
            .map_err(backend)?;
        match response.status().as_u16() {
            404 => Ok(None),
            200 => {
                let size = length(&response)?;
                if response.headers().contains_key(header::CONTENT_RANGE) {
                    return Err(protocol("unexpected C3 content range on whole block"));
                }
                if size > MAX_IDENTITY_BLOCK_BYTES {
                    return Err(protocol("C3 identity block exceeds 32 MiB"));
                }
                let fact = Fact::new(*key, self.body(response, size)?)?;
                Ok(Some(fact.bytes().clone()))
            }
            _ => Err(protocol("unexpected C3 GET status")),
        }
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        let url = self.url(key)?;
        self.counters.head.fetch_add(1, Relaxed);
        let response = self
            .agent
            .head(&url)
            .header(header::ACCEPT_ENCODING, "identity")
            .call()
            .map_err(backend)?;
        match response.status().as_u16() {
            404 => Ok(None),
            200 => Ok(Some(length(&response)?)),
            _ => Err(protocol("unexpected C3 HEAD status")),
        }
    }

    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        let Some(size) = self.size_unchecked(key)? else {
            return Ok(None);
        };
        let expected = len.min(size.saturating_sub(start));
        if expected == 0 {
            return Ok(Some(Bytes::new()));
        }
        if expected > MAX_IDENTITY_BLOCK_BYTES {
            return Err(protocol("C3 range exceeds 32 MiB"));
        }
        let end = start + expected - 1;
        let url = self.url(key)?;
        self.counters.range.fetch_add(1, Relaxed);
        let response = self
            .agent
            .get(&url)
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::RANGE, format!("bytes={start}-{end}"))
            .call()
            .map_err(backend)?;
        let range = format!("bytes {start}-{end}/{size}");
        if response.status().as_u16() != 206
            || response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                != Some(&range)
        {
            return Err(protocol("C3 response does not match requested range"));
        }
        Ok(Some(self.body(response, expected)?))
    }
}

impl AsyncGet for C3HttpRangeCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        ready(self.size_unchecked(key))
    }

    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_range_unchecked(key, start, len))
    }
}

impl Put for C3HttpRangeCas {
    fn put(&self, _: Bytes) -> Result<Cid, Error> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncPut for C3HttpRangeCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for C3HttpRangeCas {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.size_unchecked(key)?.is_some())
    }
}

impl RangeVerifiedBlobSource for C3HttpRangeCas {
    type Handle = CasBlobHandle;
    type Error = ExecOutcome;

    fn open(&self, cid: BlockId) -> Result<Self::Handle, Self::Error> {
        let source = CasRangeBlobSource::new(Arc::new(self.clone()));
        match self.layouts.get(&cid) {
            Some(layout) => source.with_chunks(cid, layout.clone()).open(cid),
            None => source.open(cid),
        }
    }
}
