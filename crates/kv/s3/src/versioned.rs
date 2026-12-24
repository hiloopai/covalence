//! Async S3 operations on whole keys and exact object versions.
//!
//! [`VersionedS3`] is a small async client for one bucket. Unlike
//! [`S3Kv`](crate::S3Kv), it uses no key prefix, exposes S3 version IDs and
//! leaves version policy (such as rejecting the `null` version) to callers.
//!
//! ```
//! use covalence_kv_s3::{
//!     Credentials,
//!     versioned::{Identity, Presign, VersionedS3},
//! };
//! use std::time::{Duration, SystemTime};
//!
//! let endpoint = "http://127.0.0.1:9000".parse()?;
//! let identity = Identity::Static(Credentials::new("key", "secret"));
//! let s3 = VersionedS3::at("bucket", "us-east-1", &endpoint, identity)?;
//! # let runtime = tokio::runtime::Builder::new_current_thread().build()?;
//! let lease = runtime.block_on(s3.lease())?;
//! let request = Presign {
//!     method: "PUT",
//!     key: "a b/c",
//!     query: &[("partNumber", "1"), ("uploadId", "u+/=")],
//!     signed_headers: &[("content-length", "5")],
//! };
//! let url = s3.presign(&lease, &request, SystemTime::now(), Duration::from_secs(600))?;
//! assert_eq!(url.path(), "/bucket/a%20b/c");
//! assert!(url.query().unwrap().starts_with("partNumber=1&uploadId=u%2B%2F%3D&X-Amz-"));
//!
//! // Plain HTTP is accepted only for loopback and private addresses.
//! let public = "http://s3.example.com".parse()?;
//! let identity = Identity::Static(Credentials::new("key", "secret"));
//! assert!(VersionedS3::at("bucket", "us-east-1", &public, identity).is_err());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    ops::Range,
    sync::Arc,
    time::{Duration, SystemTime},
};

use aws_credential_types::provider::SharedCredentialsProvider;
use aws_sigv4::http_request::SignableBody;
use covalence_lib_data::Bytes;
use futures_util::{StreamExt, stream::BoxStream};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, Response, header::HeaderMap};
use roxmltree::{Document, Node};
use sha2::{Digest, Sha256};
use ureq::tls::TlsConfig;
use url::{Host, Url};

use crate::{
    Ambient, AwsOptions, Cached, Credentials, Error, MAX_ERROR, RETRIES, Runtime, S3Location,
    Source, TransportKind, default_endpoint,
    error::{error_code, s3_element},
    sign::{self, Location},
};

/// Characters escaped in a query name or value: all but RFC 3986 unreserved.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
/// Characters escaped in an object path: as [`QUERY`], keeping `/`.
const PATH: &AsciiSet = &QUERY.remove(b'/');
/// The largest listing response read, in bytes.
pub(crate) const MAX_LISTING: u64 = 8 << 20;
/// The longest lifetime of a SigV4 presigned URL: 7 days.
const MAX_PRESIGN: u64 = 7 * 24 * 60 * 60;

/// How a [`VersionedS3`] signs its requests.
pub enum Identity {
    /// The same credentials for every request.
    Static(Credentials),
    /// An AWS SDK credential provider, such as
    /// `SdkConfig::credentials_provider()`. Its credentials are reused until
    /// 5 minutes before they expire.
    Provider(SharedCredentialsProvider),
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Static(_) => f.write_str("Identity::Static(..)"),
            Self::Provider(_) => f.write_str("Identity::Provider(..)"),
        }
    }
}

/// Credentials leased for presigning, and when they expire.
///
/// Its `Debug` output shows only the expiry.
#[derive(Clone)]
pub struct Lease {
    credentials: Credentials,
    expiry: Option<SystemTime>,
}

impl Lease {
    /// When the credentials expire: `None` for credentials that do not.
    pub fn expiry(&self) -> Option<SystemTime> {
        self.expiry
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("expiry", &self.expiry)
            .finish_non_exhaustive()
    }
}

/// A request to presign with [`VersionedS3::presign`].
#[derive(Clone, Copy, Debug)]
pub struct Presign<'a> {
    /// `GET`, `HEAD`, `PUT`, `POST` or `DELETE`.
    pub method: &'a str,
    /// The object key, or empty for a bucket request such as `PUT ?versioning`.
    pub key: &'a str,
    /// Query parameters, in order. An empty value is sent as a bare name.
    pub query: &'a [(&'a str, &'a str)],
    /// Headers the client must send with exactly these values, besides `host`.
    pub signed_headers: &'a [(&'a str, &'a str)],
}

/// Options for [`VersionedS3::put`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PutOptions {
    /// Store the object only if the key has no current version
    /// (`If-None-Match: *`).
    pub if_none_match: bool,
    /// The body's MD5 digest, sent as `Content-MD5` for S3 to check.
    pub content_md5: Option<[u8; 16]>,
    /// Ask S3 to encrypt the object with S3-managed keys (`AES256`).
    pub sse_aes256: bool,
    /// The object's `Content-Type`.
    pub content_type: Option<String>,
}

/// The result of [`VersionedS3::put`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PutOutcome {
    /// S3 stored the body.
    Stored {
        /// The new version's ID, if S3 sent one. Unversioned buckets send
        /// none, and suspended ones send `null`.
        version: Option<String>,
        /// The new version's ETag, if S3 sent one.
        etag: Option<String>,
    },
    /// [`PutOptions::if_none_match`] was set and the key already has a
    /// current version.
    Exists,
}

/// Object metadata from response headers.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Head {
    /// `x-amz-version-id`, unchecked; `null` for objects stored unversioned.
    pub version: Option<String>,
    /// The `ETag`, as sent.
    pub etag: Option<String>,
    /// The object's whole size in bytes, even for a range read.
    pub length: u64,
    /// `x-amz-server-side-encryption`, such as `AES256` or `aws:kms`.
    pub sse: Option<String>,
}

/// An object read by [`VersionedS3::get`], returned once the headers arrive.
#[non_exhaustive]
pub struct Object {
    /// The object's metadata.
    pub head: Head,
    /// The number of body bytes: the range's length for a range read.
    pub content_length: u64,
    /// For a range read, the `Content-Range`: first byte, last byte and the
    /// object's size. `None` for a whole-object read.
    pub content_range: Option<(u64, u64, u64)>,
    /// The body. It yields exactly `content_length` bytes, or ends with an
    /// error.
    pub body: BoxStream<'static, Result<Bytes, Error>>,
}

impl fmt::Debug for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Object")
            .field("head", &self.head)
            .field("content_length", &self.content_length)
            .field("content_range", &self.content_range)
            .finish_non_exhaustive()
    }
}

/// Where a version listing continues: after this key and version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionMarker {
    /// The last key listed.
    pub key: String,
    /// The last version listed under that key, or `None` to continue after
    /// every version of it.
    pub version: Option<String>,
}

/// One version of an object.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectVersion {
    /// The object's key.
    pub key: String,
    /// The version ID, unchecked; `null` for an object stored unversioned.
    pub version: String,
    /// The version's size in bytes.
    pub size: u64,
    /// The version's ETag, if listed.
    pub etag: Option<String>,
    /// Whether this is the key's current version.
    pub is_latest: bool,
}

/// A delete marker: a version recording that a key was deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeleteMarker {
    /// The deleted key.
    pub key: String,
    /// The marker's version ID.
    pub version: String,
    /// Whether the marker is the key's current version.
    pub is_latest: bool,
}

/// A page of [`VersionedS3::list_versions`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct VersionPage {
    /// Object versions, in S3's order: by key, then newest first.
    pub versions: Vec<ObjectVersion>,
    /// Delete markers, kept apart from `versions`.
    pub delete_markers: Vec<DeleteMarker>,
    /// Where the next page starts, or `None` after the last page.
    pub next: Option<VersionMarker>,
}

/// A bucket's versioning state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Versioning {
    /// New writes get unique version IDs.
    Enabled,
    /// Versioning was enabled and then suspended: new writes get `null`.
    Suspended,
    /// Versioning was never enabled.
    Unversioned,
}

/// A bucket default-encryption rule.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SseRule {
    /// The algorithm, such as `AES256` or `aws:kms`.
    pub algorithm: String,
    /// The KMS key for `aws:kms`, if one is set.
    pub kms_key_id: Option<String>,
    /// Whether S3 Bucket Keys are enabled.
    pub bucket_key_enabled: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum Style {
    /// `<endpoint>/<bucket>/<key>`.
    Path,
    /// `<bucket>.<endpoint>/<key>`, with the bucket already in the endpoint.
    VirtualHost,
}

impl From<rusty_s3::UrlStyle> for Style {
    fn from(style: rusty_s3::UrlStyle) -> Self {
        match style {
            rusty_s3::UrlStyle::Path => Self::Path,
            rusty_s3::UrlStyle::VirtualHost => Self::VirtualHost,
        }
    }
}

/// Async S3 requests on full keys and exact versions in one bucket.
///
/// - Keys are sent unchanged, without a prefix. They must be nonempty and
///   have no `.` or `..` segment, which URLs would rewrite; otherwise
///   [`Error::Key`].
/// - Requests are signed with SigV4 in headers, binding the body's SHA-256,
///   at the local clock's time: a clock S3 finds too far off fails with
///   status 403 (`RequestTimeTooSkewed`), without correction.
/// - Responses are not decompressed and redirects are not followed.
/// - Connections are direct: proxy variables such as `HTTPS_PROXY` are
///   ignored. HTTPS servers are checked against the platform's trusted
///   certificates.
/// - A request is tried up to 4 times, waiting 0.5, 1 and 2 seconds between
///   attempts, when it gets status 429 or 5xx or no response. A body that
///   fails partway is not retried. A retried write may already have been
///   applied: see [`VersionedS3::put`] and [`VersionedS3::create_multipart`].
/// - Connecting, and each read, may take 30 seconds.
/// - A failed request is [`Error::Status`] with the S3 error code, or
///   [`Error::Transport`]. Arguments and malformed replies are refused
///   with the other variants each method names. Errors never hold a URL,
///   query, header or response body. Versioned requests log nothing.
///
/// Its methods must run inside a Tokio runtime with I/O and time enabled.
/// Clones share credentials and connections.
#[derive(Clone)]
pub struct VersionedS3 {
    client: reqwest::Client,
    endpoint: Url,
    style: Style,
    bucket: String,
    region: String,
    source: Source,
    /// Whether the credential provider belongs to the cache's own runtime,
    /// as one [`VersionedS3::from_aws`] loads does.
    owned: bool,
}

impl fmt::Debug for VersionedS3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VersionedS3")
            .field("endpoint", &self.endpoint.as_str())
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl VersionedS3 {
    /// A client for `bucket`, configured as [`S3Kv::from_aws`](crate::S3Kv::from_aws) is.
    ///
    /// - The endpoint is the first of `AWS_ENDPOINT_URL_S3`,
    ///   `AWS_ENDPOINT_URL`, the profile's `services` S3 `endpoint_url` and
    ///   its `endpoint_url`, else the region's AWS endpoint.
    /// - A configured endpoint must pass the same checks as in
    ///   [`VersionedS3::at`], or the result is [`Error::Origin`].
    /// - Requests are path-style, or virtual-hosted with
    ///   [`AwsOptions::accelerate`] and no configured endpoint.
    ///
    /// This may be called inside an async runtime, though it blocks.
    pub fn from_aws(bucket: &str, options: &AwsOptions) -> Result<Self, Error> {
        let ambient = Ambient::load(options, None)?;
        let (endpoint, style) = match ambient.endpoint {
            Some(endpoint) => (endpoint, Style::Path),
            None => {
                let (endpoint, style) = default_endpoint(&ambient.region, options.accelerate);
                (endpoint, style.into())
            }
        };
        let endpoint = Url::parse(&endpoint).map_err(|_| Error::Origin)?;
        Self::owned(
            bucket,
            &ambient.region,
            &endpoint,
            style,
            ambient.source,
            &TlsConfig::default(),
        )
    }

    /// A client for `bucket` at `endpoint`, signing for `region` as `identity`.
    ///
    /// Requests are path-style: `<endpoint>/<bucket>/<key>`. Sends no
    /// request. Fails with [`Error::Origin`] unless `endpoint` is an origin:
    ///
    /// - `https`, or `http` to `localhost` or a loopback or private IP
    ///   address (`127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`,
    ///   `192.168.0.0/16`, `::1` or `fc00::/7`). Link-local addresses, such
    ///   as instance metadata, are refused.
    /// - No user name, password, path, query or fragment.
    ///
    /// For AWS itself, pass the region's endpoint, such as
    /// `https://s3.us-east-1.amazonaws.com`.
    pub fn at(
        bucket: &str,
        region: &str,
        endpoint: &Url,
        identity: Identity,
    ) -> Result<Self, Error> {
        let source = match identity {
            Identity::Static(credentials) => Source::Static(credentials),
            Identity::Provider(provider) => {
                Source::Provider(Arc::new(Cached::new(Runtime::new()?, provider, None)))
            }
        };
        let tls = TlsConfig::default();
        Self::new(bucket, region, endpoint, Style::Path, source, &tls)
    }

    /// As [`VersionedS3::new`], with a `source` loaded on its own runtime.
    pub(crate) fn owned(
        bucket: &str,
        region: &str,
        endpoint: &Url,
        style: Style,
        source: Source,
        tls: &TlsConfig,
    ) -> Result<Self, Error> {
        let mut s3 = Self::new(bucket, region, endpoint, style, source, tls)?;
        s3.owned = true;
        Ok(s3)
    }

    fn new(
        bucket: &str,
        region: &str,
        endpoint: &Url,
        style: Style,
        source: Source,
        tls: &TlsConfig,
    ) -> Result<Self, Error> {
        S3Location::new(bucket, "")?;
        if region.is_empty() {
            return Err(Error::Region);
        }
        let mut endpoint = origin(endpoint)?;
        if let Style::VirtualHost = style {
            let host = format!("{bucket}.{}", endpoint.host_str().unwrap_or_default());
            endpoint.set_host(Some(&host)).map_err(|_| Error::Origin)?;
        }
        Ok(Self {
            // The AWS SDK this replaces ignores proxy variables, and a proxy
            // would see local traffic: connect directly.
            client: crate::async_http::builder(tls)?
                .no_proxy()
                .build()
                .map_err(|error| Error::Runtime {
                    message: error.to_string(),
                })?,
            endpoint,
            style,
            bucket: bucket.to_owned(),
            region: region.to_owned(),
            source,
            owned: false,
        })
    }

    /// Credentials from a provider that stay usable for `validity`, fetched
    /// on the runtime the provider belongs to.
    ///
    /// A provider [`VersionedS3::from_aws`] loads may hold connections tied
    /// to the runtime that loaded it, so new credentials are fetched there.
    /// A caller's provider is asked on the caller's runtime.
    async fn provided(
        &self,
        cached: &Arc<Cached>,
        validity: Duration,
    ) -> Result<(Credentials, Option<SystemTime>), Error> {
        if !self.owned {
            return cached.lease_async(validity).await;
        }
        if let Some(lease) = cached.fresh(validity) {
            return Ok(lease);
        }
        let cached = cached.clone();
        tokio::task::spawn_blocking(move || cached.lease(validity))
            .await
            .map_err(|error| Error::Runtime {
                message: error.to_string(),
            })?
    }

    /// The credentials requests are signed with now, and their expiry.
    ///
    /// Provider credentials are fetched again within 5 minutes of expiry.
    /// To presign URLs that must outlive that margin, use
    /// [`VersionedS3::lease_valid_for`].
    pub async fn lease(&self) -> Result<Lease, Error> {
        self.lease_valid_for(Duration::ZERO).await
    }

    /// Credentials that stay valid for at least `validity`, if the provider
    /// has them.
    ///
    /// - Cached credentials that expire sooner than `validity` (or within 5
    ///   minutes) are fetched again; later requests then sign with the new
    ///   ones.
    /// - The provider may still answer with credentials that expire sooner,
    ///   such as one-hour credentials asked to cover more than an hour. They
    ///   are returned: compare [`Lease::expiry`] before signing for a longer
    ///   lifetime.
    /// - Callers that need new credentials at once share one fetch, and
    ///   requests whose cached credentials still suffice do not wait for it.
    /// - Static credentials never expire, so they always qualify.
    ///
    /// ```
    /// use covalence_kv_s3::{Credentials, versioned::{Identity, VersionedS3}};
    /// use std::time::Duration;
    ///
    /// let endpoint = "http://127.0.0.1:9000".parse()?;
    /// let identity = Identity::Static(Credentials::new("key", "secret"));
    /// let s3 = VersionedS3::at("bucket", "us-east-1", &endpoint, identity)?;
    /// # let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    /// // Enough for a one-hour URL and a one-minute safety margin.
    /// let lease = runtime.block_on(s3.lease_valid_for(Duration::from_secs(3660)))?;
    /// assert_eq!(lease.expiry(), None);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub async fn lease_valid_for(&self, validity: Duration) -> Result<Lease, Error> {
        let (credentials, expiry) = match &self.source {
            Source::Static(credentials) => (credentials.clone(), None),
            Source::Provider(cached) => self.provided(cached, validity).await?,
        };
        Ok(Lease {
            credentials,
            expiry,
        })
    }

    /// Store `body` under `key` with one PUT.
    ///
    /// - With [`PutOptions::if_none_match`], a 412 reply is
    ///   [`PutOutcome::Exists`]; S3 decides atomically. A 409 reply (a
    ///   concurrent conditional write) is an error.
    /// - A wrong [`PutOptions::content_md5`] fails with status 400
    ///   (`BadDigest`) and stores nothing.
    /// - A conditional PUT retried after a 5xx or a lost response can find
    ///   the body an earlier attempt stored, and report `Exists`.
    /// - An unconditional PUT retried the same way can store the body twice:
    ///   in a versioned bucket that leaves an extra version, and the result
    ///   names the last one.
    pub async fn put(
        &self,
        key: &str,
        body: Bytes,
        options: &PutOptions,
    ) -> Result<PutOutcome, Error> {
        const OPERATION: &str = "PutObject";
        check_key(key)?;
        let md5 = options
            .content_md5
            .map(|md5| data_encoding::BASE64.encode(&md5));
        let mut headers = Vec::new();
        if let Some(content_type) = &options.content_type {
            headers.push(("content-type", content_type.as_str()));
        }
        if let Some(md5) = &md5 {
            headers.push(("content-md5", md5.as_str()));
        }
        if options.sse_aes256 {
            headers.push(("x-amz-server-side-encryption", "AES256"));
        }
        if options.if_none_match {
            headers.push(("if-none-match", "*"));
        }
        let call = Call {
            operation: OPERATION,
            method: Method::PUT,
            key: Some(key),
            query: &[],
            headers: &headers,
            body: Some(body),
        };
        let response = self.send(call).await?;
        match response.status().as_u16() {
            200 => Ok(PutOutcome::Stored {
                version: header(response.headers(), "x-amz-version-id"),
                etag: header(response.headers(), "etag"),
            }),
            412 if options.if_none_match => {
                let (status, code) = failure(response).await;
                match code.as_deref() {
                    None | Some("PreconditionFailed") => Ok(PutOutcome::Exists),
                    _ => Err(Error::Status { status, code }),
                }
            }
            _ => Err(status_error(response).await),
        }
    }

    /// The current version's metadata, or `None` if S3 answers 404.
    ///
    /// HEAD replies carry no error body: a 404 without an
    /// `x-amz-error-code` header can also mean the bucket is missing. A 404
    /// with a code other than `NoSuchKey` is an error.
    pub async fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        check_key(key)?;
        let call = Call {
            operation: "HeadObject",
            method: Method::HEAD,
            key: Some(key),
            query: &[],
            headers: &[],
            body: None,
        };
        let response = self.send(call).await?;
        match response.status().as_u16() {
            200 => {
                let length = content_length(response.headers())?;
                Ok(Some(head(response.headers(), length)))
            }
            404 => match header(response.headers(), "x-amz-error-code").as_deref() {
                None | Some("NoSuchKey") => Ok(None),
                Some(code) => Err(Error::Status {
                    status: 404,
                    code: plain_code(code),
                }),
            },
            _ => Err(status_error(response).await),
        }
    }

    /// Read `key`, or the given version of it, whole or in `range`.
    ///
    /// Returns once the headers arrive; the body streams after. Returns
    /// `None` on a 404 identifying `NoSuchKey` or `NoSuchVersion`; other
    /// 404s are errors. The version S3 echoes is in [`Object::head`] for
    /// callers to compare.
    ///
    /// A range must be nonempty and lie within the object. The reply must
    /// match it exactly, or the read fails with [`Error::RangeResponse`]:
    ///
    /// - A range read needs status 206 and `Content-Range:
    ///   bytes <start>-<end - 1>/<size>`; a 200 reply is refused.
    /// - A whole read needs status 200 and no `Content-Range`.
    /// - `Content-Length` must equal the bytes described.
    ///
    /// The body stream fails with [`Error::BodyLength`] if it ends early
    /// or runs long.
    pub async fn get(
        &self,
        key: &str,
        version: Option<&str>,
        range: Option<Range<u64>>,
    ) -> Result<Option<Object>, Error> {
        const OPERATION: &str = "GetObject";
        check_key(key)?;
        if version.is_some_and(str::is_empty) {
            return Err(Error::Argument {
                reason: "empty version ID",
            });
        }
        if range.as_ref().is_some_and(|range| range.start >= range.end) {
            return Err(Error::Argument {
                reason: "empty range",
            });
        }
        let query: Vec<_> = version
            .map(|version| ("versionId", version))
            .into_iter()
            .collect();
        let bytes = range
            .as_ref()
            .map(|range| format!("bytes={}-{}", range.start, range.end - 1));
        let headers: Vec<_> = bytes
            .iter()
            .map(|bytes| ("range", bytes.as_str()))
            .collect();
        let call = Call {
            operation: OPERATION,
            method: Method::GET,
            key: Some(key),
            query: &query,
            headers: &headers,
            body: None,
        };
        let response = self.send(call).await?;
        match (response.status().as_u16(), &range) {
            (200, None) | (206, Some(_)) => {}
            (200 | 206, _) => return Err(Error::RangeResponse),
            (404, _) => {
                let (status, code) = failure(response).await;
                return match code.as_deref() {
                    Some("NoSuchKey" | "NoSuchVersion") => Ok(None),
                    _ => Err(Error::Status { status, code }),
                };
            }
            _ => return Err(status_error(response).await),
        }
        let headers = response.headers();
        let content_length = content_length(headers)?;
        let content_range = match headers.get("content-range") {
            Some(value) => Some(
                value
                    .to_str()
                    .ok()
                    .and_then(parse_content_range)
                    .ok_or(Error::RangeResponse)?,
            ),
            None => None,
        };
        let length = match (&range, content_range) {
            (None, None) => content_length,
            (Some(range), Some((first, last, size)))
                if first == range.start
                    && last.checked_add(1) == Some(range.end)
                    && last < size
                    && content_length == range.end - range.start =>
            {
                size
            }
            _ => return Err(Error::RangeResponse),
        };
        let head = head(headers, length);
        Ok(Some(Object {
            head,
            content_length,
            content_range,
            body: exact(response, content_length, OPERATION),
        }))
    }

    /// List up to `max_keys` versions and delete markers of keys starting
    /// with `prefix`, after `after`.
    ///
    /// `max_keys` must be 1 to 1000. Pass a page's [`VersionPage::next`] as
    /// `after` for the next page. The listing fails with [`Error::Listing`]
    /// instead of returning a page that is malformed: one with more than
    /// `max_keys` entries, an entry outside `prefix`, a different prefix, or
    /// a truncated page without a new marker. An empty next version marker
    /// becomes `None`. Pages are not a snapshot of concurrent writes.
    pub async fn list_versions(
        &self,
        prefix: &str,
        after: Option<&VersionMarker>,
        max_keys: u16,
    ) -> Result<VersionPage, Error> {
        if !(1..=1000).contains(&max_keys) {
            return Err(Error::Argument {
                reason: "max_keys must be 1 to 1000",
            });
        }
        if after.is_some_and(|after| after.key.is_empty() || after.version.as_deref() == Some("")) {
            return Err(Error::Argument {
                reason: "empty version marker",
            });
        }
        let max = max_keys.to_string();
        let mut query = vec![
            ("versions", ""),
            ("encoding-type", "url"),
            ("max-keys", max.as_str()),
            ("prefix", prefix),
        ];
        if let Some(after) = after {
            query.push(("key-marker", &after.key));
            if let Some(version) = &after.version {
                query.push(("version-id-marker", version));
            }
        }
        let call = Call {
            operation: "ListObjectVersions",
            method: Method::GET,
            key: None,
            query: &query,
            headers: &[],
            body: None,
        };
        let response = self.send(call).await?;
        if response.status().as_u16() != 200 {
            return Err(status_error(response).await);
        }
        let body = read(response, MAX_LISTING, "ListObjectVersions").await?;
        parse_versions(&body, prefix, after, max_keys)
    }

    /// Delete one version of `key`, or delete marker, permanently.
    pub async fn delete_version(&self, key: &str, version: &str) -> Result<(), Error> {
        check_key(key)?;
        if version.is_empty() {
            return Err(Error::Argument {
                reason: "empty version ID",
            });
        }
        let call = Call {
            operation: "DeleteObject",
            method: Method::DELETE,
            key: Some(key),
            query: &[("versionId", version)],
            headers: &[],
            body: None,
        };
        let response = self.send(call).await?;
        if !response.status().is_success() {
            return Err(status_error(response).await);
        }
        Ok(())
    }

    /// Delete every version of `key` and every delete marker, permanently.
    ///
    /// - Versions go first, oldest first, so that a call that fails partway
    ///   never makes an older version current. Call again to finish.
    /// - Erasing a key with no versions succeeds. In an unversioned bucket
    ///   this deletes the object.
    /// - Needs permission to list the bucket's versions
    ///   (`s3:ListBucketVersions`) and to delete them
    ///   (`s3:DeleteObjectVersion`), and a server that implements
    ///   `ListObjectVersions`. A version under Object Lock fails.
    /// - Leaves versions written while it runs, and parts of incomplete
    ///   multipart uploads.
    pub async fn erase(&self, key: &str) -> Result<(), Error> {
        check_key(key)?;
        let (mut versions, mut markers) = (Vec::new(), Vec::new());
        let mut after = None;
        // A listing is by prefix, in key order: `key` itself comes first.
        // Finish listing before deleting anything a page marker could name.
        loop {
            let page = self.list_versions(key, after.as_ref(), 1000).await?;
            let own = page.versions.into_iter().filter(|entry| entry.key == key);
            versions.extend(own.map(|entry| entry.version));
            let own = page.delete_markers.into_iter();
            markers.extend(own.filter(|m| m.key == key).map(|m| m.version));
            after = page.next.filter(|next| next.key == key);
            if after.is_none() {
                break;
            }
        }
        // S3 lists the newest first.
        for version in versions.iter().rev().chain(&markers) {
            self.delete_version(key, version).await?;
        }
        Ok(())
    }

    /// The bucket's versioning state.
    pub async fn bucket_versioning(&self) -> Result<Versioning, Error> {
        const OPERATION: &str = "GetBucketVersioning";
        let body = self.bucket_get(OPERATION, "versioning").await?;
        let invalid = |reason| Error::Response {
            operation: OPERATION,
            reason,
        };
        let text = str::from_utf8(&body).map_err(|_| invalid("XML is not UTF-8"))?;
        let doc = Document::parse(text).map_err(|_| invalid("invalid XML"))?;
        let root = doc.root_element();
        if !s3_element(root, "VersioningConfiguration") {
            return Err(invalid("unexpected root element"));
        }
        match child(root, "Status").map_err(invalid)? {
            None => Ok(Versioning::Unversioned),
            Some("Enabled") => Ok(Versioning::Enabled),
            Some("Suspended") => Ok(Versioning::Suspended),
            Some(_) => Err(invalid("unknown versioning status")),
        }
    }

    /// The bucket's default-encryption rules.
    ///
    /// A bucket without them (404 `ServerSideEncryptionConfigurationNotFoundError`)
    /// has none.
    pub async fn bucket_default_encryption(&self) -> Result<Vec<SseRule>, Error> {
        const OPERATION: &str = "GetBucketEncryption";
        let body = match self.bucket_get(OPERATION, "encryption").await {
            Err(Error::Status { status: 404, code })
                if code.as_deref() == Some("ServerSideEncryptionConfigurationNotFoundError") =>
            {
                return Ok(Vec::new());
            }
            body => body?,
        };
        let invalid = |reason| Error::Response {
            operation: OPERATION,
            reason,
        };
        let text = str::from_utf8(&body).map_err(|_| invalid("XML is not UTF-8"))?;
        let doc = Document::parse(text).map_err(|_| invalid("invalid XML"))?;
        let root = doc.root_element();
        if !s3_element(root, "ServerSideEncryptionConfiguration") {
            return Err(invalid("unexpected root element"));
        }
        elements(root, "Rule")
            .map(|rule| {
                let default = single(rule, "ApplyServerSideEncryptionByDefault")
                    .map_err(invalid)?
                    .ok_or(invalid("rule without a default"))?;
                let algorithm = child(default, "SSEAlgorithm")
                    .map_err(invalid)?
                    .ok_or(invalid("rule without an algorithm"))?;
                let kms_key_id = child(default, "KMSMasterKeyID").map_err(invalid)?;
                let bucket_key_enabled = match child(rule, "BucketKeyEnabled").map_err(invalid)? {
                    None | Some("false") => false,
                    Some("true") => true,
                    Some(_) => return Err(invalid("invalid BucketKeyEnabled")),
                };
                Ok(SseRule {
                    algorithm: algorithm.to_owned(),
                    kms_key_id: kms_key_id.map(str::to_owned),
                    bucket_key_enabled,
                })
            })
            .collect()
    }

    /// Start a multipart upload to `key`, returning its upload ID.
    ///
    /// With `sse_aes256`, S3 encrypts the object with S3-managed keys.
    /// A retry after a 5xx or a lost response can leave an upload that no
    /// caller knows; configure lifecycle cleanup for incomplete uploads.
    pub async fn create_multipart(
        &self,
        key: &str,
        content_type: &str,
        sse_aes256: bool,
    ) -> Result<String, Error> {
        const OPERATION: &str = "CreateMultipartUpload";
        check_key(key)?;
        let mut headers = vec![("content-type", content_type)];
        if sse_aes256 {
            headers.push(("x-amz-server-side-encryption", "AES256"));
        }
        let call = Call {
            operation: OPERATION,
            method: Method::POST,
            key: Some(key),
            query: &[("uploads", "")],
            headers: &headers,
            body: Some(Bytes::new()),
        };
        let response = self.send(call).await?;
        if response.status().as_u16() != 200 {
            return Err(status_error(response).await);
        }
        let body = read(response, MAX_ERROR, OPERATION).await?;
        let invalid = |reason| Error::Response {
            operation: OPERATION,
            reason,
        };
        let text = str::from_utf8(&body).map_err(|_| invalid("XML is not UTF-8"))?;
        let doc = Document::parse(text).map_err(|_| invalid("invalid XML"))?;
        let root = doc.root_element();
        if !s3_element(root, "InitiateMultipartUploadResult") {
            return Err(invalid("unexpected root element"));
        }
        if child(root, "Key")
            .map_err(invalid)?
            .is_some_and(|echoed| echoed != key)
        {
            return Err(invalid("upload for another key"));
        }
        match child(root, "UploadId").map_err(invalid)? {
            Some(id) if !id.is_empty() => Ok(id.to_owned()),
            _ => Err(invalid("no upload ID")),
        }
    }

    /// Abort a multipart upload. An upload S3 does not know
    /// (404 `NoSuchUpload`) counts as aborted.
    pub async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), Error> {
        check_key(key)?;
        if upload_id.is_empty() {
            return Err(Error::Argument {
                reason: "empty upload ID",
            });
        }
        let call = Call {
            operation: "AbortMultipartUpload",
            method: Method::DELETE,
            key: Some(key),
            query: &[("uploadId", upload_id)],
            headers: &[],
            body: None,
        };
        let response = self.send(call).await?;
        if response.status().is_success() {
            return Ok(());
        }
        match failure(response).await {
            (404, Some(code)) if code == "NoSuchUpload" => Ok(()),
            (status, code) => Err(Error::Status { status, code }),
        }
    }

    /// A URL that performs `request` without credentials, signed with
    /// `lease` at `signed_at` and valid for `expires`.
    ///
    /// - Every URL signed with one lease and `signed_at` carries the same
    ///   `X-Amz-Date`, `X-Amz-Credential` and `X-Amz-Security-Token`.
    /// - The payload is `UNSIGNED-PAYLOAD`. Only `host` and
    ///   [`Presign::signed_headers`] are signed; no checksum is added.
    /// - `expires` must be whole seconds, from 1 second to 7 days.
    /// - Fails with [`Error::Argument`] for another method, a query name
    ///   starting `X-Amz-`, or a signed header that the signature or a
    ///   checksum sets (`host`, `authorization`, `x-amz-date`,
    ///   `x-amz-security-token`, `x-amz-content-sha256`, `x-amz-checksum-*`,
    ///   `x-amz-sdk-checksum-algorithm`).
    ///
    /// This sends no request and does not check the lease's expiry.
    pub fn presign(
        &self,
        lease: &Lease,
        request: &Presign<'_>,
        signed_at: SystemTime,
        expires: Duration,
    ) -> Result<Url, Error> {
        let argument = |reason| Err(Error::Argument { reason });
        if expires.subsec_nanos() != 0 || !(1..=MAX_PRESIGN).contains(&expires.as_secs()) {
            return argument("presigned URLs last whole seconds, from 1 second to 7 days");
        }
        if !matches!(request.method, "GET" | "HEAD" | "PUT" | "POST" | "DELETE") {
            return argument("unsupported presigned method");
        }
        if !request.key.is_empty() {
            check_key(request.key)?;
        }
        if request
            .query
            .iter()
            .any(|(name, _)| name.is_empty() || prefixed(name, "x-amz-"))
        {
            return argument("empty or reserved presigned query name");
        }
        if request.signed_headers.iter().any(|(name, _)| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "host"
                    | "authorization"
                    | "x-amz-date"
                    | "x-amz-security-token"
                    | "x-amz-content-sha256"
                    | "x-amz-sdk-checksum-algorithm"
            ) || prefixed(name, "x-amz-checksum")
        }) {
            return argument("reserved presigned header");
        }
        let key = (!request.key.is_empty()).then_some(request.key);
        let mut url = self.url(key, request.query);
        let instructions = sign::sign(
            &lease.credentials,
            &self.region,
            request.method,
            url.as_str(),
            request.signed_headers,
            SignableBody::UnsignedPayload,
            signed_at,
            Location::Query(expires),
        )?;
        let mut query = url.query().unwrap_or_default().to_owned();
        for (name, value) in instructions.params() {
            if !query.is_empty() {
                query.push('&');
            }
            query.extend(utf8_percent_encode(name, QUERY));
            query.push('=');
            query.extend(utf8_percent_encode(value, QUERY));
        }
        url.set_query(Some(&query));
        Ok(url)
    }

    /// GET a bucket subresource such as `?versioning`, returning the body.
    async fn bucket_get(&self, operation: &'static str, resource: &str) -> Result<Vec<u8>, Error> {
        let call = Call {
            operation,
            method: Method::GET,
            key: None,
            query: &[(resource, "")],
            headers: &[],
            body: None,
        };
        let response = self.send(call).await?;
        if response.status().as_u16() != 200 {
            return Err(status_error(response).await);
        }
        read(response, MAX_ERROR, operation).await
    }

    /// The escaped URL of `key`, or of the bucket, with `query`.
    fn url(&self, key: Option<&str>, query: &[(&str, &str)]) -> Url {
        let mut path = String::from("/");
        if let Style::Path = self.style {
            path.extend(utf8_percent_encode(&self.bucket, QUERY));
            if key.is_some() {
                path.push('/');
            }
        }
        if let Some(key) = key {
            path.extend(utf8_percent_encode(key, PATH));
        }
        let mut url = self.endpoint.clone();
        url.set_path(&path);
        let query = query
            .iter()
            .map(|(name, value)| {
                let mut pair = utf8_percent_encode(name, QUERY).to_string();
                if !value.is_empty() {
                    pair.push('=');
                    pair.extend(utf8_percent_encode(value, QUERY));
                }
                pair
            })
            .collect::<Vec<_>>()
            .join("&");
        url.set_query((!query.is_empty()).then_some(&query));
        url
    }

    /// Sign and send `call`, retrying 429, 5xx and transport failures.
    ///
    /// Returns the last response, whatever its status.
    async fn send(&self, call: Call<'_>) -> Result<Response, Error> {
        let url = self.url(call.key, call.query);
        let hash =
            data_encoding::HEXLOWER.encode(&Sha256::digest(call.body.as_deref().unwrap_or(&[])));
        let mut attempt = 0;
        loop {
            let credentials = match &self.source {
                Source::Static(credentials) => credentials.clone(),
                Source::Provider(cached) => self.provided(cached, Duration::ZERO).await?.0,
            };
            let instructions = sign::sign(
                &credentials,
                &self.region,
                call.method.as_str(),
                url.as_str(),
                call.headers,
                SignableBody::Precomputed(hash.clone()),
                SystemTime::now(),
                Location::Headers,
            )?;
            let mut request = self.client.request(call.method.clone(), url.clone());
            for (name, value) in call.headers.iter().copied().chain(instructions.headers()) {
                request = request.header(name, value);
            }
            if let Some(body) = &call.body {
                // hyper omits a zero length, which S3 requires on PUT and POST.
                request = request
                    .header(reqwest::header::CONTENT_LENGTH, body.len())
                    .body(body.clone());
            }
            let result = request.send().await;
            let retry = match &result {
                Ok(response) => {
                    response.status().as_u16() == 429 || response.status().is_server_error()
                }
                Err(error) => !error.is_builder() && !error.is_redirect(),
            };
            if !retry || attempt == RETRIES {
                return result.map_err(|error| transport(call.operation, &error));
            }
            drop(result);
            tokio::time::sleep(crate::backoff(attempt)).await;
            attempt += 1;
        }
    }
}

/// One request: the operation names it in errors.
struct Call<'a> {
    operation: &'static str,
    method: Method,
    key: Option<&'a str>,
    query: &'a [(&'a str, &'a str)],
    headers: &'a [(&'a str, &'a str)],
    body: Option<Bytes>,
}

/// Whether `name` starts with the ASCII `prefix`, ignoring case.
fn prefixed(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn check_key(key: &str) -> Result<(), Error> {
    if key.is_empty() || key.split('/').any(|segment| matches!(segment, "." | "..")) {
        return Err(Error::Key {
            key: key.as_bytes().to_vec(),
        });
    }
    Ok(())
}

/// `endpoint` as an origin, if it is one that may be used; see
/// [`VersionedS3::at`].
fn origin(endpoint: &Url) -> Result<Url, Error> {
    let permitted = match (endpoint.scheme(), endpoint.host()) {
        ("https", Some(_)) => true,
        ("http", Some(Host::Domain(domain))) => domain.eq_ignore_ascii_case("localhost"),
        ("http", Some(Host::Ipv4(ip))) => local_v4(ip),
        ("http", Some(Host::Ipv6(ip))) => local_v6(ip),
        _ => false,
    };
    if !permitted
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || !matches!(endpoint.path(), "" | "/")
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(Error::Origin);
    }
    Ok(endpoint.clone())
}

fn local_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private()
}

fn local_v6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.segments()[0] & 0xfe00 == 0xfc00
        || ip.to_ipv4_mapped().is_some_and(local_v4)
}

/// A header's value, if it is present once and is visible ASCII.
fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok().map(str::to_owned)
}

fn content_length(headers: &HeaderMap) -> Result<u64, Error> {
    header(headers, "content-length")
        .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse().ok())
        .ok_or(Error::MissingLength)
}

fn head(headers: &HeaderMap, length: u64) -> Head {
    Head {
        version: header(headers, "x-amz-version-id"),
        etag: header(headers, "etag"),
        length,
        sse: header(headers, "x-amz-server-side-encryption"),
    }
}

/// Parse `bytes <first>-<last>/<size>`, with decimal digits only.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let number = |digits: &str| {
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    };
    let (range, size) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let (first, last, size) = (number(first)?, number(last)?, number(size)?);
    (first <= last).then_some((first, last, size))
}

/// An S3 error code if it looks like one: up to 64 letters, digits, `.`,
/// `-` or `_`. Anything else may be arbitrary text and is dropped.
fn plain_code(code: &str) -> Option<String> {
    (!code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
    .then(|| code.to_owned())
}

/// The status and the S3 error code of a failed response, reading at most
/// [`MAX_ERROR`] bytes of its body and keeping none of it.
async fn failure(response: Response) -> (u16, Option<String>) {
    let status = response.status().as_u16();
    let header = header(response.headers(), "x-amz-error-code");
    let body = read(response, MAX_ERROR, "error").await.unwrap_or_default();
    let code = crate::error::xml(body.trim_ascii_start())
        .and_then(|doc| error_code(doc.root_element()))
        .or(header);
    (status, code.as_deref().and_then(plain_code))
}

pub(crate) async fn status_error(response: Response) -> Error {
    let (status, code) = failure(response).await;
    Error::Status { status, code }
}

/// Read a whole body of at most `limit` bytes.
pub(crate) async fn read(
    mut response: Response,
    limit: u64,
    operation: &'static str,
) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport(operation, &error))?
    {
        if (body.len() + chunk.len()) as u64 > limit {
            return Err(Error::Response {
                operation,
                reason: "response body too large",
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The body of `response`, failing unless it has exactly `length` bytes.
fn exact(
    response: Response,
    length: u64,
    operation: &'static str,
) -> BoxStream<'static, Result<Bytes, Error>> {
    let stream = response.bytes_stream();
    futures_util::stream::unfold(Some((stream, length)), move |state| async move {
        let (mut stream, remaining) = state?;
        let short = Error::BodyLength { expected: length };
        match stream.next().await {
            Some(Ok(chunk)) if chunk.len() as u64 <= remaining => {
                let remaining = remaining - chunk.len() as u64;
                Some((Ok(chunk), Some((stream, remaining))))
            }
            Some(Ok(_)) => Some((Err(short), None)),
            Some(Err(error)) => Some((Err(transport(operation, &error)), None)),
            None if remaining != 0 => Some((Err(short), None)),
            None => None,
        }
    })
    .boxed()
}

/// A transport failure, without its URL or message text.
pub(crate) fn transport(operation: &'static str, error: &reqwest::Error) -> Error {
    use std::error::Error as _;
    let kind = if error.is_timeout() {
        TransportKind::Timeout
    } else if error.is_connect() {
        TransportKind::Connect
    } else if error.is_body() || error.is_decode() {
        TransportKind::Body
    } else {
        TransportKind::Other
    };
    let io = std::iter::successors(error.source(), |&source| source.source())
        .find_map(|source| source.downcast_ref::<std::io::Error>())
        .map(std::io::Error::kind);
    Error::Transport {
        operation,
        kind,
        io,
    }
}

/// The child elements of `node` named `name`, in its namespace.
fn elements<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    let namespace = node.tag_name().namespace();
    node.children()
        .filter(move |child| child.has_tag_name(name) && child.tag_name().namespace() == namespace)
}

/// The only child element named `name`, if any.
fn single<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> Result<Option<Node<'a, 'input>>, &'static str> {
    let mut found = elements(node, name);
    let first = found.next();
    if found.next().is_some() {
        return Err("repeated element");
    }
    Ok(first)
}

/// The text of the only child element named `name`, if any.
fn child<'a>(node: Node<'a, '_>, name: &'static str) -> Result<Option<&'a str>, &'static str> {
    let Some(element) = single(node, name)? else {
        return Ok(None);
    };
    if element.children().any(|child| child.is_element()) {
        return Err("unexpected nested element");
    }
    Ok(Some(element.text().unwrap_or_default()))
}

/// Undo S3's `encoding-type=url`, which writes a space as `+`.
fn decode(value: &str, encoded: bool) -> Result<String, Error> {
    if !encoded {
        return Ok(value.to_owned());
    }
    percent_encoding::percent_decode_str(&value.replace('+', " "))
        .decode_utf8()
        .map(|value| value.into_owned())
        .map_err(|_| Error::Listing {
            reason: "a percent-encoded key is not UTF-8",
        })
}

fn parse_versions(
    body: &[u8],
    prefix: &str,
    after: Option<&VersionMarker>,
    max_keys: u16,
) -> Result<VersionPage, Error> {
    let invalid = |reason| Error::Listing { reason };
    let text = str::from_utf8(body).map_err(|_| invalid("XML is not UTF-8"))?;
    let doc = Document::parse(text).map_err(|_| invalid("invalid XML"))?;
    let root = doc.root_element();
    if !s3_element(root, "ListVersionsResult") {
        return Err(invalid("unexpected root element"));
    }
    let encoded = match child(root, "EncodingType").map_err(invalid)? {
        Some("url") => true,
        None => false,
        Some(_) => return Err(invalid("unsupported key encoding")),
    };
    let text = |node, name| child(node, name).map_err(invalid);
    let required = |node, name| text(node, name)?.ok_or(invalid("missing element"));
    let boolean = |node, name| match required(node, name)? {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(invalid("invalid boolean")),
    };
    let key = |node| {
        let key = decode(required(node, "Key")?, encoded)?;
        if !key.starts_with(prefix) {
            return Err(invalid("entry outside the requested prefix"));
        }
        Ok(key)
    };
    if decode(text(root, "Prefix")?.unwrap_or_default(), encoded)? != prefix {
        return Err(invalid("wrong prefix"));
    }
    let mut versions = Vec::new();
    let mut delete_markers = Vec::new();
    for node in root.children().filter(Node::is_element) {
        if node.tag_name().namespace() != root.tag_name().namespace() {
            continue;
        }
        match node.tag_name().name() {
            "Version" => versions.push(ObjectVersion {
                key: key(node)?,
                version: required(node, "VersionId")?.to_owned(),
                size: required(node, "Size")?
                    .parse()
                    .map_err(|_| invalid("invalid size"))?,
                etag: text(node, "ETag")?.map(str::to_owned),
                is_latest: boolean(node, "IsLatest")?,
            }),
            "DeleteMarker" => delete_markers.push(DeleteMarker {
                key: key(node)?,
                version: required(node, "VersionId")?.to_owned(),
                is_latest: boolean(node, "IsLatest")?,
            }),
            _ => {}
        }
    }
    if versions.len() + delete_markers.len() > usize::from(max_keys) {
        return Err(invalid("more entries than requested"));
    }
    let next = if boolean(root, "IsTruncated")? {
        let key = decode(required(root, "NextKeyMarker")?, encoded)?;
        let version = text(root, "NextVersionIdMarker")?
            .filter(|version| !version.is_empty())
            .map(str::to_owned);
        let next = VersionMarker { key, version };
        if next.key.is_empty() || after == Some(&next) {
            return Err(invalid("truncated listing without a new marker"));
        }
        Some(next)
    } else {
        None
    };
    Ok(VersionPage {
        versions,
        delete_markers,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        for allowed in [
            "https://s3.us-east-1.amazonaws.com",
            "https://minio.example:9443/",
            "http://localhost:9000",
            "http://127.0.0.1:9000",
            "http://10.1.2.3",
            "http://172.16.0.1",
            "http://192.168.1.1",
            "http://[::1]:9000",
            "http://[fd00::1]",
            "http://[::ffff:127.0.0.1]",
            "http://[::ffff:10.0.0.1]",
        ] {
            assert!(origin(&allowed.parse().unwrap()).is_ok(), "{allowed}");
        }
        for (index, refused) in [
            "http://s3.example.com",
            "http://169.254.169.254",
            "http://[fe80::1]",
            "http://[::ffff:169.254.169.254]",
            "http://[::ffff:8.8.8.8]",
            "http://0.0.0.0",
            "http://8.8.8.8",
            "http://172.32.0.1",
            "https://user:pass@s3.example.com",
            "https://user@s3.example.com",
            "https://s3.example.com/path",
            "https://s3.example.com/?query",
            "https://s3.example.com/#fragment",
            "ftp://s3.example.com",
        ]
        .iter()
        .enumerate()
        {
            // The index, not the URL: some hold a synthetic password.
            assert!(
                matches!(origin(&refused.parse().unwrap()), Err(Error::Origin)),
                "refused origin {index}"
            );
        }
    }

    #[test]
    fn content_ranges() {
        assert_eq!(parse_content_range("bytes 0-0/1"), Some((0, 0, 1)));
        assert_eq!(parse_content_range("bytes 5-9/20"), Some((5, 9, 20)));
        for invalid in [
            "bytes 5-4/20",
            "bytes 0-1/*",
            "bytes */20",
            "bytes +1-2/3",
            "bytes 1-2/3 ",
            "items 1-2/3",
            "bytes 1-2",
        ] {
            assert_eq!(parse_content_range(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn error_codes_are_plain() {
        assert_eq!(plain_code("NoSuchKey").as_deref(), Some("NoSuchKey"));
        assert_eq!(
            plain_code("XMinioInvalid.Object-Name_1"),
            Some("XMinioInvalid.Object-Name_1".into())
        );
        for bad in ["", "a b", "https://x?X-Amz-Signature=1", &"a".repeat(65)] {
            assert_eq!(plain_code(bad), None, "{bad}");
        }
    }

    #[test]
    fn keys() {
        for key in ["a", "a/b", "a//b", "/a", "a/", ".a", "a b%+", "%2e"] {
            check_key(key).unwrap();
        }
        for key in ["", ".", "..", "a/./b", "a/..", "./a"] {
            assert!(matches!(check_key(key), Err(Error::Key { .. })), "{key}");
        }
    }
}
