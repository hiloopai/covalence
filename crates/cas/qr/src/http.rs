use std::{
    io::{self, Read},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_lib_cid::{Blake3, BlockBuffer, BlockError, Cid, Codec, Fact, HashFn};
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::Snafu;
use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use ureq::{
    Agent, Body,
    config::AutoHeaderValue,
    http::{HeaderValue, Method, Response, StatusCode, header},
};

use crate::{Origin, tag::b32};

/// The default per-response body limit in bytes (32 MiB).
pub const DEFAULT_BODY_LIMIT: u64 = 32 * 1024 * 1024;

/// A bounded BLAKE3 client for public reads or bearer-authenticated blocks.
///
/// HEAD returns unverified metadata. Every GET checks its full body against
/// the requested digest. Async trait methods perform blocking I/O.
#[derive(Clone)]
pub struct HttpCas {
    origin: String,
    max_bytes: u64,
    agent: Agent,
    workers: Option<Arc<ThreadPool>>,
    authorization: Option<HeaderValue>,
}

/// A failure from the HTTP CAS backend.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum HttpError {
    /// The block endpoint or bearer credential is invalid.
    #[snafu(display("invalid CAS endpoint or bearer credential"))]
    InvalidConfig,
    /// The batch worker pool could not start.
    #[snafu(display("HTTP CAS worker pool failed: {source}"))]
    Pool {
        /// The thread creation error.
        source: rayon::ThreadPoolBuildError,
    },
    /// The bearer route accepts only raw and DRISL blocks.
    #[snafu(display("expected a raw or DRISL CID"))]
    UnsupportedCodec,
    /// A successful write was missing on read-back.
    #[snafu(display("HTTP CAS block missing after PUT"))]
    MissingAfterPut,
    /// The server applied a content coding to a block.
    #[snafu(display("expected an identity-encoded HTTP CAS block"))]
    Encoding,
    /// The requested CID did not use BLAKE3.
    #[snafu(display("the HTTP CAS only serves BLAKE3 blocks"))]
    UnsupportedHash,
    /// The requested BLAKE3 CID does not carry a full 32-byte digest.
    #[snafu(display("the HTTP CAS requires a 32-byte BLAKE3 digest"))]
    InvalidDigest,
    /// The store refuses writes.
    #[snafu(display("the HTTP CAS is read-only"))]
    ReadOnly,
    /// The server returned an unexpected status.
    #[snafu(display("unexpected HTTP status {status}"))]
    Status {
        /// The HTTP status code.
        status: StatusCode,
    },
    /// HEAD omitted the length or a length header was invalid.
    #[snafu(display("missing or invalid HTTP Content-Length"))]
    Length,
    /// The body exceeds the configured byte limit.
    #[snafu(display("HTTP CAS body exceeds the {limit}-byte limit"))]
    TooLarge {
        /// The configured byte limit.
        limit: u64,
    },
    /// The response bytes did not match the requested digest.
    #[snafu(display("HTTP CAS digest mismatch for {cid}: {source}"))]
    DigestMismatch {
        /// The requested CID.
        cid: Cid,
        /// The failed digest check.
        source: covalence_lib_cid::Error,
    },
    /// The HTTP exchange failed.
    #[snafu(display("HTTP CAS request failed: {source}"))]
    Request {
        /// The transport error.
        source: Box<ureq::Error>,
    },
    /// The HTTP body could not be read.
    #[snafu(display("HTTP CAS body read failed: {source}"))]
    Body {
        /// The read error.
        source: io::Error,
    },
}

impl From<HttpError> for Error {
    fn from(error: HttpError) -> Self {
        Self::Backend {
            source: Box::new(error),
        }
    }
}

impl Default for HttpCas {
    fn default() -> Self {
        Self::new(Origin::default(), DEFAULT_BODY_LIMIT)
    }
}

impl HttpCas {
    /// Construct a client with a canonical HTTPS origin and a per-body limit.
    pub fn new(origin: Origin, max_bytes: u64) -> Self {
        Self::client(origin.to_string(), max_bytes, true)
    }

    /// Construct a cleartext client restricted to the IPv4 loopback address.
    ///
    /// Useful for local fixtures. Canonical tags still require HTTPS origins.
    pub fn loopback(port: u16, max_bytes: u64) -> Self {
        Self::client(format!("http://127.0.0.1:{port}"), max_bytes, false)
    }

    /// Open a read-write block endpoint with a bearer credential.
    ///
    /// Use an HTTPS base URL without credentials, query or fragment. HTTP is
    /// allowed only on 127.0.0.1 for local fixtures. Requests append the raw
    /// CID, including for DRISL blocks. Writes read back and verify the block.
    pub fn bearer(endpoint: &str, token: &str, max_bytes: u64) -> Result<Self, HttpError> {
        let url = url::Url::parse(endpoint).map_err(|_| HttpError::InvalidConfig)?;
        let https = url.scheme() == "https";
        if !(https || url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
            || endpoint.trim_end_matches('/') != url.as_str().trim_end_matches('/')
            || token.is_empty()
            || !token.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(HttpError::InvalidConfig);
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| HttpError::InvalidConfig)?;
        auth.set_sensitive(true);
        let mut client = Self::client(endpoint.trim_end_matches('/').into(), max_bytes, https);
        client.authorization = Some(auth);
        Ok(client)
    }

    fn client(origin: String, max_bytes: u64, https_only: bool) -> Self {
        Self {
            origin,
            max_bytes,
            agent: Self::agent(https_only, None),
            workers: None,
            authorization: None,
        }
    }

    /// Size the shared worker and idle connection pools for blocking batches.
    ///
    /// Clones share this limit across read and write batches. Each write
    /// occupies one worker through its verified GET. Single reads and
    /// writes run outside the pool.
    pub fn with_read_concurrency(
        mut self,
        max_concurrency: NonZeroUsize,
    ) -> Result<Self, HttpError> {
        let n = max_concurrency.get();
        if n > rayon::max_num_threads() {
            return Err(HttpError::InvalidConfig);
        }
        let pool = ThreadPoolBuilder::new()
            .num_threads(n)
            .build()
            .map_err(|source| HttpError::Pool { source })?;
        self.workers = Some(Arc::new(pool));
        self.agent = Self::agent(self.agent.config().https_only(), Some(n));
        Ok(self)
    }

    fn agent(https_only: bool, concurrency: Option<usize>) -> Agent {
        let mut config = Agent::config_builder()
            .https_only(https_only)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .user_agent(AutoHeaderValue::None)
            .accept_encoding(AutoHeaderValue::None);
        if let Some(n) = concurrency {
            config = config
                .max_idle_connections(n)
                .max_idle_connections_per_host(n);
        }
        config.build().new_agent()
    }

    fn request(
        &self,
        method: Method,
        key: &Cid,
        body: impl ureq::AsSendBody,
    ) -> Result<Option<Response<Body>>, HttpError> {
        if key.hash() != HashFn::Blake3.code() {
            return Err(HttpError::UnsupportedHash);
        }
        if key.digest().len() != 32 {
            return Err(HttpError::InvalidDigest);
        }
        let mut request = ureq::http::Request::builder().method(method.clone());
        let url = if let Some(auth) = &self.authorization {
            if Codec::from_code(key.codec()).is_none() {
                return Err(HttpError::UnsupportedCodec);
            }
            request = request
                .header(header::AUTHORIZATION, auth)
                .header(header::ACCEPT_ENCODING, "identity");
            let raw = key.raw_blake3().ok_or(HttpError::InvalidDigest)?;
            format!("{}/{raw}", self.origin)
        } else {
            format!("{}/blake3/{}/bytes", self.origin, b32(key.digest()))
        };
        let request = request
            .uri(url)
            .body(body)
            .map_err(|source| HttpError::Request {
                source: Box::new(source.into()),
            })?;
        let reply = self
            .agent
            .run(request)
            .map_err(|source| HttpError::Request {
                source: Box::new(source),
            })?;
        match (method, reply.status()) {
            (Method::PUT, StatusCode::CREATED) => Ok(Some(reply)),
            (Method::PUT, status) => Err(HttpError::Status { status }),
            (_, StatusCode::OK) => Ok(Some(reply)),
            (_, StatusCode::NOT_FOUND) => Ok(None),
            (_, status) => Err(HttpError::Status { status }),
        }
    }

    fn length(reply: &Response<Body>) -> Result<Option<u64>, HttpError> {
        if reply
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return Err(HttpError::Encoding);
        }
        let mut lengths = reply.headers().get_all(header::CONTENT_LENGTH).iter();
        let length = lengths
            .next()
            .map(|header| {
                header
                    .to_str()
                    .ok()
                    .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or(HttpError::Length)
            })
            .transpose()?;
        if length.is_some()
            && (lengths.next().is_some() || reply.headers().contains_key(header::TRANSFER_ENCODING))
        {
            return Err(HttpError::Length);
        }
        Ok(length)
    }

    fn check_size(&self, size: u64) -> Result<(), HttpError> {
        if size > self.max_bytes {
            return Err(HttpError::TooLarge {
                limit: self.max_bytes,
            });
        }
        Ok(())
    }

    fn check_upload(&self, size: u64) -> Result<(), HttpError> {
        if self.authorization.is_none() {
            return Err(HttpError::ReadOnly);
        }
        self.check_size(size)
    }

    fn upload(&self, fact: Fact<Blake3>) -> Result<Cid, Error> {
        let cid = (*fact.claim()).into();
        self.request(Method::PUT, &cid, fact.bytes().as_ref())?;
        self.fetch(&cid, None)?.ok_or(HttpError::MissingAfterPut)?;
        Ok(cid)
    }

    fn fetch(&self, key: &Cid, remaining: Option<&AtomicU64>) -> Result<Option<Fact>, Error> {
        let Some(mut reply) = self.request(Method::GET, key, ())? else {
            return Ok(None);
        };
        let length = Self::length(&reply)?;
        let invalid = |err| match err {
            BlockError::TooLarge { .. } => HttpError::TooLarge {
                limit: self.max_bytes,
            },
            BlockError::Length => HttpError::Length,
            BlockError::Check { source } => HttpError::DigestMismatch { cid: *key, source },
        };
        let mut block = BlockBuffer::new(self.max_bytes, length).map_err(invalid)?;
        let mut body = reply
            .body_mut()
            .as_reader()
            .take(length.unwrap_or(self.max_bytes).saturating_add(1));
        let reserve = |budget: &AtomicU64, n| {
            budget
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(n)
                })
                .map_err(|_| Error::ByteLimit)
        };
        if let (Some(budget), Some(n)) = (remaining, length) {
            reserve(budget, n)?;
        }
        let mut buf = [0; 8192];
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => return Err(HttpError::Body { source }.into()),
            };
            if let (Some(budget), None) = (remaining, length) {
                reserve(budget, n as u64)?;
            }
            block = block.push(&buf[..n]).map_err(invalid)?;
        }
        Ok(Some(block.verify(*key).map_err(invalid)?))
    }
}

impl Get for HttpCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.fetch(key, None)?.map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.fetch(key, None)
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        let Some(reply) = self.request(Method::HEAD, key, ())? else {
            return Ok(None);
        };
        let size = Self::length(&reply)?.ok_or(HttpError::Length)?;
        self.check_size(size)?;
        Ok(Some(size))
    }
}

impl AsyncGet for HttpCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        ready(self.size_unchecked(key))
    }

    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        ready(self.get_fact_unchecked(key))
    }
}

impl Put for HttpCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.check_upload(bytes.len() as u64)?;
        self.upload(Fact::of(bytes))
    }

    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        let write = |bytes| self.put(bytes);
        match &self.workers {
            Some(pool) => pool.install(|| values.into_par_iter().map(write).collect()),
            None => values.into_iter().map(write).collect(),
        }
    }
}

impl AsyncPut for HttpCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for HttpCas {
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        let remaining = AtomicU64::new(max_bytes);
        let read = |key: &Cid| self.fetch(key, Some(&remaining));
        match &self.workers {
            Some(pool) => pool.install(|| keys.par_iter().map(read).collect()),
            None => keys.iter().map(read).collect(),
        }
    }

    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.request(Method::HEAD, key, ())?.is_some())
    }

    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        self.check_upload(len)?;
        let fact =
            Fact::read_from(reader.take(len), |_| {}).map_err(|source| Error::Io { source })?;
        if fact.bytes().len() as u64 != len {
            return Err(Error::Io {
                source: io::ErrorKind::UnexpectedEof.into(),
            });
        }
        if *fact.claim() != cid {
            return Err(covalence_lib_cid::Error::Mismatch.into());
        }
        self.upload(fact)
    }

    fn aput_from<'a>(&'a self, _: Blake3, _: ByteStream<'static>, _: u64) -> CasFuture<'a, Cid> {
        if self.authorization.is_some() {
            return ready(Err(covalence_cas_trait::Op::Put.unsupported()));
        }
        ready(Err(HttpError::ReadOnly.into()))
    }
}
