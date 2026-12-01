use std::{
    io::{self, Read},
    time::Duration,
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_lib_cid::{Blake3, Cid, Fact, HashFn};
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::Snafu;
use ureq::{
    Agent, Body,
    config::AutoHeaderValue,
    http::{Method, Response, StatusCode, header},
};

use crate::{Origin, tag::b32};

/// The default per-response body limit in bytes (32 MiB).
pub const DEFAULT_BODY_LIMIT: u64 = 32 * 1024 * 1024;

/// A read-only client for the public BLAKE3 byte routes.
///
/// HEAD returns unverified metadata. Every GET checks its full body against
/// the requested digest. Async trait methods perform blocking I/O.
#[derive(Clone)]
pub struct HttpCas {
    origin: String,
    max_bytes: u64,
    agent: Agent,
}

/// A failure from the HTTP CAS backend.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum HttpError {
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

    fn client(origin: String, max_bytes: u64, https_only: bool) -> Self {
        let agent = Agent::config_builder()
            .https_only(https_only)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .user_agent(AutoHeaderValue::None)
            .accept_encoding(AutoHeaderValue::None)
            .build()
            .new_agent();
        Self {
            origin,
            max_bytes,
            agent,
        }
    }

    fn request(&self, method: Method, key: &Cid) -> Result<Option<Response<Body>>, HttpError> {
        if key.hash() != HashFn::Blake3.code() {
            return Err(HttpError::UnsupportedHash);
        }
        if key.digest().len() != 32 {
            return Err(HttpError::InvalidDigest);
        }
        let url = format!("{}/blake3/{}/bytes", self.origin, b32(key.digest()));
        let request = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .body(())
            .map_err(|source| HttpError::Request {
                source: Box::new(source.into()),
            })?;
        let reply = self
            .agent
            .run(request)
            .map_err(|source| HttpError::Request {
                source: Box::new(source),
            })?;
        match reply.status() {
            StatusCode::OK => Ok(Some(reply)),
            StatusCode::NOT_FOUND => Ok(None),
            status => Err(HttpError::Status { status }),
        }
    }

    fn length(&self, reply: &Response<Body>) -> Result<Option<u64>, HttpError> {
        let length = reply
            .headers()
            .get(header::CONTENT_LENGTH)
            .map(|header| {
                header
                    .to_str()
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or(HttpError::Length)
            })
            .transpose()?;
        if length.is_some_and(|length| length > self.max_bytes) {
            return Err(HttpError::TooLarge {
                limit: self.max_bytes,
            });
        }
        Ok(length)
    }

    fn fetch(&self, key: &Cid) -> Result<Option<Fact>, HttpError> {
        let Some(mut reply) = self.request(Method::GET, key)? else {
            return Ok(None);
        };
        let length = self.length(&reply)?;
        let mut bytes = Vec::new();
        reply
            .body_mut()
            .as_reader()
            .take(self.max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| HttpError::Body { source })?;
        if bytes.len() as u64 > self.max_bytes {
            return Err(HttpError::TooLarge {
                limit: self.max_bytes,
            });
        }
        if length.is_some_and(|len| len != bytes.len() as u64) {
            return Err(HttpError::Length);
        }
        Fact::new(*key, bytes.into())
            .map(Some)
            .map_err(|source| HttpError::DigestMismatch { cid: *key, source })
    }
}

impl Get for HttpCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.fetch(key)?.map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        Ok(self.fetch(key)?)
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        let Some(reply) = self.request(Method::HEAD, key)? else {
            return Ok(None);
        };
        Ok(Some(self.length(&reply)?.ok_or(HttpError::Length)?))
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
    fn put(&self, _: Bytes) -> Result<Cid, Error> {
        Err(HttpError::ReadOnly.into())
    }
}

impl AsyncPut for HttpCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for HttpCas {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.request(Method::HEAD, key)?.is_some())
    }

    fn put_from(&self, _: Blake3, _: &mut dyn Read, _: u64) -> Result<Cid, Error> {
        Err(HttpError::ReadOnly.into())
    }

    fn aput_from<'a>(&'a self, _: Blake3, _: ByteStream<'static>, _: u64) -> CasFuture<'a, Cid> {
        ready(Err(HttpError::ReadOnly.into()))
    }
}
