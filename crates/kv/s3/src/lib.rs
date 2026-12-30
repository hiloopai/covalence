#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod async_http;
mod error;
mod list;
mod read;
mod resolve;
mod sign;
pub mod versioned;
mod write;

pub use error::FailureKind;
use error::status_error;
pub use list::{ListOptions, ListPage, ObjectInfo};
pub use versioned::VersionedS3;
pub use write::UploadPlan;
use write::Write;

use std::{
    collections::{BTreeMap, TryReserveError},
    fmt,
    io::{self, Read},
    panic::{self, AssertUnwindSafe},
    path::Path,
    str::FromStr,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime},
};

use aws_config::{
    BehaviorVersion, profile::ProfileFileCredentialsProvider, provider_config::ProviderConfig,
};
use aws_credential_types::provider::{
    ProvideCredentials, SharedCredentialsProvider, error::CredentialsError,
};
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use aws_types::service_config::ServiceConfigKey;
use covalence_kv_trait::{Kv, KvFuture, Op};
use covalence_lib_data::{ByteStream, Bytes};
use covalence_lib_error::snafu::{OptionExt, ResultExt, Snafu};
pub use rusty_s3::Credentials;
use rusty_s3::{Bucket, BucketError, UrlStyle};
use ureq::tls::{Certificate, RootCerts, TlsConfig};
use ureq::unversioned::{resolver::DefaultResolver, transport::DefaultConnector};

/// Errors from configuring and using an S3 store.
///
/// [`Kv`] methods return [`Error::Io`] as [`covalence_kv_trait::Error::Io`],
/// and the rest as [`covalence_kv_trait::Error::Backend`].
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The SDK could not construct parameters for a payload signature.
    #[snafu(display("invalid S3 payload signing parameters: {source}"))]
    SigningParameters {
        /// The SDK parameter error.
        source: aws_sigv4::sign::v4::signing_params::BuildError,
    },
    /// The SDK could not sign the request's payload hash.
    #[snafu(display("could not sign S3 payload: {source}"))]
    Signing {
        /// The SDK signing error.
        source: aws_sigv4::http_request::SigningError,
    },
    /// An object listing is not valid XML in the S3 listing schema.
    #[snafu(display("invalid S3 object listing: {source}"))]
    ListingXml {
        /// The XML decoder's error.
        source: instant_xml::Error,
    },
    /// An object listing violates its namespace, encoding or pagination contract.
    #[snafu(display("invalid S3 object listing: {reason}"))]
    Listing {
        /// The violated contract.
        reason: &'static str,
    },
    /// An upload exceeds an S3 limit or the platform's allocation limit.
    #[snafu(display("invalid upload {field} {value}: expected {minimum}..={maximum}"))]
    UploadLimit {
        /// The quantity checked.
        field: &'static str,
        /// The requested quantity.
        value: u64,
        /// Its smallest supported value.
        minimum: u64,
        /// Its largest supported value.
        maximum: u64,
    },
    /// The store's upload payload budget cannot admit another upload.
    #[snafu(display("upload needs {required} buffer bytes; {available} available"))]
    UploadBuffer {
        /// The payload reservation required for this upload.
        required: u64,
        /// The unreserved bytes when admission failed.
        available: u64,
    },
    /// Allocating an upload part failed after admission.
    #[snafu(display("could not allocate {bytes} upload bytes: {source}"))]
    UploadAllocation {
        /// The part's size in bytes.
        bytes: u64,
        /// Why the allocator refused it.
        source: TryReserveError,
    },
    /// The endpoint is not a URL.
    #[snafu(display("invalid endpoint {endpoint}: {source}"))]
    Endpoint {
        /// The endpoint given.
        endpoint: String,
        /// Why it is not a URL.
        source: url::ParseError,
    },
    /// rusty-s3 rejected the bucket.
    #[snafu(display("invalid bucket: {source}"))]
    Bucket {
        /// Why.
        source: BucketError,
    },
    /// A request failed to complete, after any retries.
    #[snafu(display("S3 request failed: {source}"))]
    Http {
        /// The last attempt's error. Match [`ureq::Error::Io`] to inspect the
        /// underlying I/O error. The source chain ends at the ureq error.
        source: ureq::Error,
    },
    /// A request completed with an unexpected status, after any retries.
    #[snafu(display(
        "S3 request failed with status {status}{}",
        code.as_deref().map(|code| format!(" ({code})")).unwrap_or_default()
    ))]
    Status {
        /// The HTTP status.
        status: u16,
        /// The S3 error code, when supplied unambiguously.
        code: Option<String>,
    },
    /// The store cannot hold `key`; see [`S3Kv`].
    #[snafu(display(
        "invalid key \"{}\": expected UTF-8 with non-empty '/'-separated segments other than '.' and '..'",
        key.escape_ascii()
    ))]
    Key {
        /// The key.
        key: Vec<u8>,
    },
    /// The location is not `s3://bucket[/prefix/]`; see [`S3Location::new`].
    #[snafu(display("invalid S3 location {location:?}: expected s3://bucket[/prefix/]"))]
    Location {
        /// The location given.
        location: String,
    },
    /// A successful HEAD response lacks a valid length.
    #[snafu(display("S3 response has no valid Content-Length"))]
    MissingLength,
    /// A partial response does not describe the requested bytes.
    #[snafu(display("S3 response does not match the requested range"))]
    RangeResponse,
    /// A successful response lacks a field it needs, such as an ETag.
    #[snafu(display("S3 response has no valid {field}"))]
    MissingField {
        /// The field.
        field: &'static str,
    },
    /// The provided identifier is not a single strong S3 ETag.
    #[snafu(display("expected a single strong S3 ETag"))]
    InvalidETag,
    /// A bounded read exceeded the caller's limit.
    #[snafu(display("S3 value exceeds the {limit}-byte read limit"))]
    ReadLimit {
        /// Maximum accepted length in bytes.
        limit: u64,
    },
    /// The value changed between the ranged GETs reading it.
    #[snafu(display("the S3 value changed while it was read"))]
    Changed,
    /// A multipart upload failed with `cause`, and so did aborting it.
    #[snafu(display("{cause}; aborting multipart upload {upload_id} also failed: {source}"))]
    Abort {
        /// The upload's ID.
        upload_id: String,
        /// Why the upload failed.
        cause: Box<Error>,
        /// Why aborting it failed.
        source: Box<Error>,
    },
    /// The reader of a value written, or the writer of a value read, failed.
    #[snafu(display("{source}"))]
    Io {
        /// The I/O error.
        source: io::Error,
    },
    /// The AWS configuration names no region.
    #[snafu(display("no AWS region: pass one, or set AWS_REGION or a profile's region"))]
    Region,
    /// An enrolled endpoint must be an HTTPS origin.
    #[snafu(display(
        "expected an HTTPS S3 authority without a path, credentials, query or fragment"
    ))]
    AuthorityEndpoint,
    /// The enrolled TLS root could not be parsed.
    #[snafu(display("invalid S3 authority CA certificate: {source}"))]
    AuthorityCertificate {
        /// The certificate parser's error.
        source: ureq::Error,
    },
    /// The AWS credential chain found no credentials, or failed to fetch them.
    #[snafu(display("could not load AWS credentials: {source}"))]
    Credentials {
        /// The AWS SDK's error.
        source: CredentialsError,
    },
    /// An async request failed before a complete response arrived, after
    /// any retries.
    ///
    /// It holds no URL or message text, so it cannot reveal a signed query.
    #[snafu(display(
        "S3 {operation} request failed: {kind}{}",
        io.map(|io| format!(" ({io})")).unwrap_or_default()
    ))]
    Transport {
        /// The S3 operation, such as `GetObject`.
        operation: &'static str,
        /// What failed.
        kind: TransportKind,
        /// The underlying I/O error's kind, if there is one.
        io: Option<io::ErrorKind>,
    },
    /// A response body ended before, or ran past, its `Content-Length`.
    #[snafu(display("S3 response body does not have its {expected}-byte Content-Length"))]
    BodyLength {
        /// The announced length.
        expected: u64,
    },
    /// A successful response is malformed.
    #[snafu(display("invalid S3 {operation} response: {reason}"))]
    Response {
        /// The S3 operation, such as `GetBucketVersioning`.
        operation: &'static str,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A request was refused before it was sent.
    #[snafu(display("invalid S3 request: {reason}"))]
    Argument {
        /// Why.
        reason: &'static str,
    },
    /// An endpoint is not an origin [`VersionedS3`] may use.
    #[snafu(display(
        "invalid S3 endpoint: expected an HTTPS origin, or HTTP to localhost or a loopback or \
         private address, without credentials, path, query or fragment"
    ))]
    Origin,
    /// The Tokio runtime for AWS configuration could not start, or a thread
    /// for AWS configuration and credentials or for moving parts could not
    /// start or ended early.
    #[snafu(display("could not run a thread: {message}"))]
    Runtime {
        /// What failed.
        message: String,
    },
}

/// The stage at which an async request failed; see [`Error::Transport`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TransportKind {
    /// Connecting to the endpoint failed.
    Connect,
    /// The connection or a read timed out.
    Timeout,
    /// Reading the response body failed.
    Body,
    /// Sending the request or reading the response head failed.
    Other,
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connect => "could not connect",
            Self::Timeout => "timed out",
            Self::Body => "response body failed",
            Self::Other => "request failed",
        })
    }
}

impl From<Error> for covalence_kv_trait::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::Io { source } => Self::Io { source },
            error => Self::Backend {
                source: Box::new(error),
            },
        }
    }
}

/// Whether request URLs keep `key` as is: no empty, `.` or `..` segments.
fn valid_key(key: &str) -> bool {
    !key.split('/').any(|s| matches!(s, "" | "." | ".."))
}

/// A bucket and a key prefix within it, written `s3://bucket/prefix/`.
///
/// It parses from `s3://bucket`, `s3://bucket/` or `s3://bucket/prefix`, with
/// or without a final `/`, and displays with one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Location {
    bucket: String,
    prefix: String,
}

impl S3Location {
    /// The location of `prefix` in `bucket`, or [`Error::Location`]:
    ///
    /// - `bucket` must be non-empty, without `/`, and not `.` or `..`.
    /// - `prefix` must be empty, or a valid key (see [`S3Kv`]) optionally
    ///   ending in `/`.
    pub fn new(bucket: &str, prefix: &str) -> Result<Self, Error> {
        let location = || LocationSnafu {
            location: format!("s3://{bucket}/{prefix}"),
        };
        if bucket.contains('/') || !valid_key(bucket) {
            return location().fail();
        }
        let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
        let prefix = match prefix {
            "" => String::new(),
            _ if valid_key(trimmed) => format!("{trimmed}/"),
            _ => return location().fail(),
        };
        Ok(Self {
            bucket: bucket.into(),
            prefix,
        })
    }

    /// The bucket name.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The key prefix: empty or ending in `/`.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

impl FromStr for S3Location {
    type Err = Error;

    /// Parse `s3://bucket` or `s3://bucket/some/prefix/`.
    fn from_str(s: &str) -> Result<Self, Error> {
        let rest = s
            .strip_prefix("s3://")
            .context(LocationSnafu { location: s })?;
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        Self::new(bucket, prefix)
    }
}

impl fmt::Display for S3Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s3://{}/{}", self.bucket, self.prefix)
    }
}

/// Retries after the first attempt for 5xx, 429 and transport failures.
const RETRIES: u32 = 3;
/// Lifetime of each signed request URL.
const EXPIRY: Duration = Duration::from_secs(60);
/// Limit on each request attempt, including reading the response body, on
/// top of [`MIN_RATE`] for its body.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The slowest transfer, in bytes per second, a request attempt waits for.
const MIN_RATE: u64 = 1 << 20;
/// The body size above which request timeouts stop increasing.
const MAX_TIMEOUT_BYTES: u64 = 5 << 40;
/// The most parts a multipart upload may have.
const MAX_PARTS: u64 = 10_000;
/// S3's largest multipart part, in bytes.
const MAX_PART: u64 = 5 << 30;
/// S3's smallest non-final multipart part, in bytes.
const MIN_PART: u64 = 5 << 20;
/// S3's largest object: 10,000 parts of 5 GiB.
const MAX_OBJECT: u64 = MAX_PARTS * MAX_PART;
/// The largest body sent with one PUT, in bytes (5 GB).
const MAX_SINGLE_PUT: u64 = 5_000_000_000;
/// The default part size, 8 MiB: values larger are uploaded in parts of at
/// least this size, and values are read in ranges of it.
pub const PART: u64 = 8 << 20;
/// The default number of parts or ranges moving at once, 16.
pub const CONCURRENCY: usize = 16;
/// The default number of idle connections kept for reuse, 16.
pub const IDLE_CONNECTIONS: usize = 16;
/// The default time the endpoint's looked-up addresses are reused, 5 seconds:
/// the lifetime S3 gives its DNS records.
pub const ADDRESS_REUSE: Duration = Duration::from_secs(5);
/// Limit on the size of an error response body, in bytes.
const MAX_ERROR: u64 = 64 << 10;
/// Credentials closer than this to expiring are fetched again, leaving room
/// for a signed URL's [`EXPIRY`] and its retries.
const REFRESH: Duration = Duration::from_secs(300);

/// Where [`S3Kv::from_aws`] looks beyond the AWS SDK's defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AwsOptions {
    /// The AWS profile to read the region, the endpoint and credentials from,
    /// instead of `AWS_PROFILE` or `default`. Credentials then come only from
    /// this profile's settings (which may name another profile or a
    /// `credential_source`), not from the default chain.
    pub profile: Option<String>,
    /// The region, instead of the configured one.
    pub region: Option<String>,
    /// Send requests to the bucket's
    /// [Transfer Acceleration](https://docs.aws.amazon.com/AmazonS3/latest/userguide/transfer-acceleration.html)
    /// endpoint, `<bucket>.s3-accelerate.amazonaws.com`, instead of the
    /// regional one. The bucket must have acceleration enabled; an endpoint
    /// set in the configuration still takes precedence.
    pub accelerate: bool,
}

/// How long to wait after failed `attempt`, counted from zero.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(500 << attempt).mul_f64(covalence_lib_rand::random_range(0.5..1.0))
}

/// The limit on a request attempt moving `bytes` of body.
fn timeout(bytes: u64) -> Duration {
    TIMEOUT + Duration::from_secs(bytes.min(MAX_TIMEOUT_BYTES) / MIN_RATE)
}

/// Run `future` to completion on `runtime`, on a thread of its own so that
/// callers may already be inside an async runtime.
fn block_on<F: Future<Output: Send> + Send>(
    runtime: &tokio::runtime::Runtime,
    future: F,
) -> Result<F::Output, Error> {
    thread::scope(|scope| {
        thread::Builder::new()
            .name("covalence-kv-s3-aws".into())
            .spawn_scoped(scope, || runtime.block_on(future))
            .map_err(|error| Error::Runtime {
                message: error.to_string(),
            })?
            .join()
            .map_err(|_| Error::Runtime {
                message: "the thread panicked".into(),
            })
    })
}

/// A Tokio runtime that shuts down without blocking, so that a store may be
/// dropped inside an async runtime, where dropping a runtime panics.
struct Runtime(Option<tokio::runtime::Runtime>);

impl Runtime {
    fn new() -> Result<Self, Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Error::Runtime {
                message: error.to_string(),
            })?;
        Ok(Self(Some(runtime)))
    }

    fn get(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().expect("taken only when dropped")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// Where requests get their credentials.
#[derive(Clone)]
enum Source {
    /// The same credentials for every request.
    Static(Credentials),
    /// An AWS credential provider, asked again as its credentials near expiry.
    Provider(Arc<Cached>),
}

/// Whether credentials expiring at `expiry` stay usable for `validity`, and
/// at least [`REFRESH`], from now.
fn fresh(expiry: &Option<SystemTime>, validity: Duration) -> bool {
    expiry.is_none_or(|expiry| SystemTime::now() + validity.max(REFRESH) < expiry)
}

/// An AWS credential provider and its last answer.
///
/// Callers whose cached credentials suffice never wait on a fetch, and
/// callers that need new credentials at once share one fetch.
struct Cached {
    runtime: Runtime,
    provider: SharedCredentialsProvider,
    /// The last answer. Locked only to read or replace it, never during a
    /// fetch.
    last: Mutex<Answer>,
    /// Held while the provider is asked.
    fetching: tokio::sync::Mutex<()>,
}

/// A provider's last credentials and their expiry, and how many fetches have
/// replaced them.
struct Answer {
    lease: Option<(Credentials, Option<SystemTime>)>,
    fetches: u64,
}

impl Cached {
    fn new(
        runtime: Runtime,
        provider: SharedCredentialsProvider,
        seed: Option<(Credentials, Option<SystemTime>)>,
    ) -> Self {
        Self {
            runtime,
            provider,
            last: Mutex::new(Answer {
                lease: seed,
                fetches: 0,
            }),
            fetching: tokio::sync::Mutex::new(()),
        }
    }

    /// The last credentials, or new ones if there are none or they expire
    /// within [`REFRESH`].
    fn get(&self) -> Result<Credentials, Error> {
        Ok(self.lease(Duration::ZERO)?.0)
    }

    /// As [`Cached::lease_async`], blocking on the cache's own runtime.
    fn lease(&self, validity: Duration) -> Result<(Credentials, Option<SystemTime>), Error> {
        // Only a provider fetch needs the runtime. Starting a thread for
        // every signed range is expensive even when the provider never runs.
        if let Some(lease) = self.fresh(validity) {
            return Ok(lease);
        }
        // Recheck there: a concurrent caller may have refreshed the lease.
        block_on(self.runtime.get(), self.lease_async(validity))?
    }

    fn last(&self) -> std::sync::MutexGuard<'_, Answer> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last credentials, if they stay usable for `validity` (and at
    /// least [`REFRESH`]). Never waits for a fetch.
    fn fresh(&self, validity: Duration) -> Option<(Credentials, Option<SystemTime>)> {
        let last = self.last();
        let (credentials, expiry) = last.lease.as_ref()?;
        fresh(expiry, validity).then(|| (credentials.clone(), *expiry))
    }

    /// The last credentials, or the provider's next answer if there are none
    /// or they expire within `validity` or [`REFRESH`], whichever is longer.
    ///
    /// - The provider's answer is kept and returned even if it expires
    ///   sooner.
    /// - One fetch runs at a time. An answer that arrives while a caller
    ///   waits for its turn is that caller's answer too, so callers that
    ///   arrive together share one fetch whatever `validity` each asked for.
    /// - A failed fetch replaces nothing: the next waiting caller asks again.
    async fn lease_async(
        &self,
        validity: Duration,
    ) -> Result<(Credentials, Option<SystemTime>), Error> {
        let seen = {
            let last = self.last();
            if let Some((credentials, expiry)) = &last.lease
                && fresh(expiry, validity)
            {
                return Ok((credentials.clone(), *expiry));
            }
            last.fetches
        };
        let _fetching = self.fetching.lock().await;
        {
            let last = self.last();
            if last.fetches != seen
                && let Some(lease) = &last.lease
            {
                return Ok(lease.clone());
            }
        }
        let aws = self
            .provider
            .provide_credentials()
            .await
            .context(CredentialsSnafu)?;
        let credentials = match aws.session_token() {
            Some(token) => {
                Credentials::new_with_token(aws.access_key_id(), aws.secret_access_key(), token)
            }
            None => Credentials::new(aws.access_key_id(), aws.secret_access_key()),
        };
        let mut last = self.last();
        last.lease = Some((credentials.clone(), aws.expiry()));
        last.fetches += 1;
        Ok((credentials, aws.expiry()))
    }
}

/// What the AWS configuration gives a store: the region, any configured
/// endpoint, and refreshable credentials.
struct Ambient {
    region: String,
    endpoint: Option<String>,
    source: Source,
}

impl Ambient {
    /// Load the configuration as described on [`S3Kv::from_aws`], blocking.
    fn load(
        options: &AwsOptions,
        seed: Option<(Credentials, Option<SystemTime>)>,
    ) -> Result<Self, Error> {
        let runtime = Runtime::new()?;
        let http = aws_smithy_http_client::Builder::new()
            .tls_provider(Provider::Rustls(CryptoMode::Ring))
            .build_https();
        let mut loader = aws_config::defaults(BehaviorVersion::latest()).http_client(http.clone());
        if let Some(region) = &options.region {
            loader = loader.region(aws_config::Region::new(region.clone()));
        }
        if let Some(profile) = &options.profile {
            let config = ProviderConfig::without_region().with_http_client(http);
            let credentials = ProfileFileCredentialsProvider::builder()
                .configure(&config)
                .profile_name(profile)
                .build();
            loader = loader
                .profile_name(profile)
                .credentials_provider(credentials);
        }
        let config = block_on(runtime.get(), loader.load())?;
        let region = config.region().context(RegionSnafu)?.to_string();
        let endpoint = configured_endpoint(&config);
        let provider = config
            .credentials_provider()
            .ok_or_else(|| Error::Credentials {
                source: CredentialsError::not_loaded("no credential provider configured"),
            })?;
        let source = Source::Provider(Arc::new(Cached::new(runtime, provider, seed)));
        Ok(Self {
            region,
            endpoint,
            source,
        })
    }
}

/// The S3 endpoint set in the AWS configuration, resolved as the AWS SDK for
/// S3 does: `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`, then the profile's
/// `services` section for S3, then the profile's `endpoint_url`. None of them
/// count when `AWS_IGNORE_CONFIGURED_ENDPOINT_URLS` or the profile's
/// `ignore_configured_endpoint_urls` is set.
fn configured_endpoint(config: &aws_types::SdkConfig) -> Option<String> {
    let key = ServiceConfigKey::builder()
        .service_id("S3")
        .env("AWS_ENDPOINT_URL")
        .profile("endpoint_url")
        .build()
        .expect("every field is set");
    config
        .service_config()
        .and_then(|service| service.load_config(key))
        .or_else(|| config.endpoint_url().map(str::to_owned))
}

/// The AWS endpoint for `region` when none is configured, and its URL style.
fn default_endpoint(region: &str, accelerate: bool) -> (String, UrlStyle) {
    if accelerate {
        // Acceleration answers only on the bucket's own host name.
        (
            "https://s3-accelerate.amazonaws.com".to_owned(),
            UrlStyle::VirtualHost,
        )
    } else if region.starts_with("cn-") {
        // Other partitions, such as the ISO regions, need AWS_ENDPOINT_URL.
        (
            format!("https://s3.{region}.amazonaws.com.cn"),
            UrlStyle::Path,
        )
    } else {
        (format!("https://s3.{region}.amazonaws.com"), UrlStyle::Path)
    }
}

/// A store under an S3 location, using path-style requests
/// (`<endpoint>/<bucket>/<key>`), or virtual-hosted ones
/// (`<bucket>.<endpoint>/<key>`) for [`AwsOptions::accelerate`].
///
/// # Keys
///
/// A key is stored as the object `<prefix><key>`. Keys must be non-empty
/// UTF-8 whose `/`-separated segments are non-empty and not `.` or `..`,
/// since request URLs would rewrite them: `a/b` is a key, but `a//b`, `/a`,
/// `a/` and `a/../b` are not. Other keys fail with [`Error::Key`], though
/// other stores such as `MemoryKv` accept them.
///
/// # Writes
///
/// - A value of up to the part size ([`PART`] unless set with
///   [`S3Kv::part_size`]) and 5 GB is written with one PUT.
/// - A larger value is written with a multipart upload, in parts of the part
///   size, or larger parts if needed to keep to S3's limit of 10,000 parts.
/// - [`S3Kv::upload_plan`] checks S3 and allocation limits before any
///   upload request or source read. [`S3Kv::upload_buffer_bytes`] can bound
///   the aggregate upload payload held by calls sharing this store.
/// - Single PUTs send a signed `x-amz-checksum-sha256` header. Multipart
///   parts bind their SHA-256 body hash into the request signature with
///   `x-amz-content-sha256`. Both detect payload corruption on AWS S3 and R2.
/// - A failed multipart upload is aborted once its parts in flight finish.
///   If aborting fails too, the error is [`Error::Abort`].
/// - [`Kv::put_new`] and [`Kv::put_new_from`] send `If-None-Match: *` with
///   the PUT, or with the request completing a multipart upload, so S3 stores
///   the value only if the key holds none (status 412 otherwise), atomically.
///   A multipart upload that finds the key taken is aborted.
///
/// # Reads
///
/// - Values are read with ranged GETs of the part size. The first gives the
///   value's size and ETag; a value larger than one part must have an ETag.
/// - Blocking [`Kv::get_to`] calls can reuse up to 2 MiB of idle response
///   buffers per store across single-range reads.
/// - Every later range must report the same size and ETag, or the read fails
///   with [`Error::Changed`], so the bytes all come from one value.
/// - A server may ignore `Range` and send the whole value. That works for a
///   value of up to the part size; for a larger one the read fails.
/// - [`Kv::size`] and [`Kv::exists`] use HEAD. A 404 without a provider
///   code is a legacy absence hint. It cannot distinguish a missing key from a
///   missing bucket. An explicit code must identify `NoSuchKey` to report a miss.
/// - GET reports absence only for a 404 identifying `NoSuchKey`.
///   [`Kv::get_range`] uses GET except for empty ranges and starts above
///   `i64::MAX`, which use the same HEAD hint as [`Kv::size`].
/// - [`FailureKind::of`] classifies refusals and outages from the error.
///
/// # Requests
///
/// - Up to [`CONCURRENCY`] parts or ranges (unless set with
///   [`S3Kv::concurrency`]) move at once, each on its own thread, while the
///   reader or writer sees the bytes in order.
/// - The endpoint is looked up at most once per [`ADDRESS_REUSE`] (unless set
///   with [`S3Kv::address_reuse`]). Requests that need it while a lookup is in
///   flight wait for that lookup's answer, within their own timeout.
/// - A request is tried up to 4 times when it gets status 429 or 5xx, or fails
///   to complete for a reason other than a bad URL or an oversized response
///   body. The waits between attempts are at most 0.5, 1 and 2 seconds, and at
///   least half of that. They are random, so that clients that S3 slows down
///   together do not return together.
/// - Each attempt may take 30 seconds, plus a second per MiB of the body it
///   sends or may receive (per part, when completing a multipart upload).
/// - Redirects are not followed: the request fails with [`Error::Status`].
///
/// Async methods yield while waiting for S3. Synchronous methods block
/// while requests are in progress.
///
/// ```no_run
/// use covalence_kv_s3::{AwsOptions, S3Kv};
/// use covalence_kv_trait::Kv;
/// let store = S3Kv::from_aws("s3://example/packs/".parse()?, &AwsOptions::default())?;
/// if let Some(size) = store.size(b"pack")? {
///     let prefix = store.get_range(b"pack", 0, size.min(1024))?;
///     // A missing key is None; an empty or exhausted range is empty bytes.
///     if let Some(prefix) = prefix {
///         assert!(prefix.len() <= 1024);
///     }
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct S3Kv {
    bucket: Bucket,
    async_store: async_http::Store,
    /// The client for async listings, built on first use. It is apart from
    /// `async_store`, whose connections live on another runtime.
    list_http: OnceLock<reqwest::Client>,
    /// The client for [`Kv::erase`] and the runtime its connections live on,
    /// built on first use.
    versioned: OnceLock<(Runtime, VersionedS3)>,
    endpoint: url::Url,
    style: UrlStyle,
    prefix: String,
    credentials: Source,
    agent: ureq::Agent,
    idle_connections: usize,
    address_reuse: Duration,
    part: u64,
    concurrency: usize,
    upload_budget: Option<UploadBudget>,
    read_buffers: read::Buffers,
}

/// Aggregate payload reservations for calls sharing one store.
struct UploadBudget {
    limit: u64,
    used: AtomicU64,
}

impl UploadBudget {
    fn reserve(&self, required: u64) -> Result<UploadReservation<'_>, Error> {
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(required)
                    .filter(|next| *next <= self.limit)
            })
            .map_err(|used| Error::UploadBuffer {
                required,
                available: self.limit - used,
            })?;
        Ok(UploadReservation {
            budget: self,
            bytes: required,
        })
    }
}

/// Held until all upload requests, including cleanup, have finished.
struct UploadReservation<'a> {
    budget: &'a UploadBudget,
    bytes: u64,
}

impl Drop for UploadReservation<'_> {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl fmt::Debug for S3Kv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Kv")
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl S3Kv {
    /// A store for `location` at `endpoint`, such as
    /// `https://s3.us-east-1.amazonaws.com`, signing requests for `region`
    /// with `credentials`. Sends no request.
    pub fn new(
        endpoint: &str,
        region: &str,
        location: S3Location,
        credentials: Credentials,
    ) -> Result<Self, Error> {
        Self::with_source(
            endpoint,
            UrlStyle::Path,
            region,
            location,
            Source::Static(credentials),
            TlsConfig::default(),
        )
    }

    fn with_source(
        endpoint: &str,
        style: UrlStyle,
        region: &str,
        location: S3Location,
        credentials: Source,
        tls: TlsConfig,
    ) -> Result<Self, Error> {
        let url = url::Url::parse(endpoint).context(EndpointSnafu { endpoint })?;
        let async_store =
            async_http::store(&url, &style, region, &location, credentials.clone(), &tls)?;
        let bucket = Bucket::new(url.clone(), style, location.bucket, region.to_owned())
            .context(BucketSnafu)?;
        Ok(Self {
            bucket,
            async_store,
            list_http: OnceLock::new(),
            versioned: OnceLock::new(),
            endpoint: url,
            style,
            prefix: location.prefix,
            credentials,
            agent: agent(IDLE_CONNECTIONS, ADDRESS_REUSE, tls),
            idle_connections: IDLE_CONNECTIONS,
            address_reuse: ADDRESS_REUSE,
            part: PART,
            concurrency: CONCURRENCY,
            upload_budget: None,
            read_buffers: read::Buffers::default(),
        })
    }

    /// Write values over `bytes` in parts of at least `bytes`, and read
    /// values in ranges of `bytes`; 0 counts as 1. S3 needs parts of at least
    /// 5 MiB, except the last.
    pub fn part_size(mut self, bytes: u64) -> Self {
        self.part = bytes.max(1);
        self.read_buffers = read::Buffers::default();
        self
    }

    /// Move up to `parts` parts or ranges of a value at once, holding about
    /// that many parts in memory. 1 moves them one at a time, in order.
    /// [`Kv::parallelism`] returns the same number for reads.
    ///
    /// This does not change the shared connection pool. Configure that with
    /// [`Self::max_idle_connections`] when many values use this store at once.
    pub fn concurrency(mut self, parts: usize) -> Self {
        self.concurrency = parts.max(1);
        self
    }

    /// Retain up to `connections` idle HTTP connections to the endpoint.
    ///
    /// The default is [`IDLE_CONNECTIONS`], independently of per-value part
    /// concurrency. Zero disables idle reuse. This does not limit active
    /// requests or reserve upload buffers. Calling it replaces any existing
    /// pool and reused addresses.
    pub fn max_idle_connections(mut self, connections: usize) -> Self {
        self.idle_connections = connections;
        self.agent = agent(
            self.idle_connections,
            self.address_reuse,
            self.agent.config().tls_config().clone(),
        );
        self
    }

    /// Reuse the endpoint's looked-up addresses for `period`.
    ///
    /// The default is [`ADDRESS_REUSE`]. Zero looks the endpoint up for every
    /// request, though requests that need it while a lookup is in flight still
    /// share that lookup. A failed lookup is never reused. Calling it replaces
    /// any existing pool and reused addresses.
    pub fn address_reuse(mut self, period: Duration) -> Self {
        self.address_reuse = period;
        self.agent = agent(
            self.idle_connections,
            self.address_reuse,
            self.agent.config().tls_config().clone(),
        );
        self
    }

    /// Limit the aggregate upload payload reservation to `bytes`.
    ///
    /// Calls sharing this store (including through `Arc`) share the budget.
    /// An upload reserves [`UploadPlan::buffer_bytes`] before reading its
    /// source, allocating parts or sending requests, and keeps the reservation
    /// until all its requests and cleanup finish. Insufficient capacity fails
    /// immediately with [`Error::UploadBuffer`]; it does not wait. Zero admits
    /// only empty uploads. No budget is set by default.
    ///
    /// This bounds upload part payloads, including parts held for retries.
    /// Caller-owned sources, read buffers, allocator overhead, HTTP/TLS buffers
    /// and request metadata are additional memory; this is not an RSS limit.
    /// Already owned values still reserve their planned upload payload, even
    /// though their parts share the caller's allocation.
    pub fn upload_buffer_bytes(mut self, bytes: u64) -> Self {
        self.upload_budget = Some(UploadBudget {
            limit: bytes,
            used: AtomicU64::new(0),
        });
        self
    }

    /// A store for `location`, configured as the AWS SDKs are.
    ///
    /// - Profile: `options.profile`, else `AWS_PROFILE`, else `default`.
    /// - Region: `options.region`, else `AWS_REGION`, `AWS_DEFAULT_REGION`,
    ///   the profile, or EC2 instance metadata, in that order; else
    ///   [`Error::Region`].
    /// - Endpoint: `AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL`, the profile's
    ///   `services` S3 `endpoint_url` or its `endpoint_url`, in that order, else
    ///   with `options.accelerate` `https://<bucket>.s3-accelerate.amazonaws.com`,
    ///   else `https://s3.<region>.amazonaws.com`, or `.amazonaws.com.cn` for a
    ///   region starting `cn-`. Other partitions need `AWS_ENDPOINT_URL`.
    /// - Credentials: the SDKs' default chain (environment variables, profile
    ///   files including SSO and `credential_process`, web identity, ECS and
    ///   EKS Pod Identity, EC2 instance roles), or with `options.profile` only
    ///   that profile's settings (which may name another profile or a
    ///   `credential_source`).
    ///
    /// Credentials are fetched at the first request, and again when they are
    /// within 5 minutes of expiring. Finding the region may query instance
    /// metadata, which takes a moment off EC2 unless a region is set. This
    /// may be called inside an async runtime, though it blocks.
    pub fn from_aws(location: S3Location, options: &AwsOptions) -> Result<Self, Error> {
        Self::from_aws_at(location, options, None, None, TlsConfig::default())
    }

    /// As [`S3Kv::from_aws`], but sign with `credentials`, which another
    /// store resolved, until shortly before `expiry`; then ask the AWS
    /// credential chain as `from_aws` does.
    ///
    /// A process that starts many short-lived readers can resolve credentials
    /// once, with [`S3Kv::credential_lease`], and hand them to each reader.
    pub fn from_aws_with(
        location: S3Location,
        options: &AwsOptions,
        credentials: Credentials,
        expiry: SystemTime,
    ) -> Result<Self, Error> {
        Self::from_aws_at(
            location,
            options,
            Some((credentials, Some(expiry))),
            None,
            TlsConfig::default(),
        )
    }

    /// The credentials the next request signs with, and when they expire:
    /// `None` for credentials that do not.
    pub fn credential_lease(&self) -> Result<(Credentials, Option<SystemTime>), Error> {
        match &self.credentials {
            Source::Static(credentials) => Ok((credentials.clone(), None)),
            Source::Provider(cached) => cached.lease(Duration::ZERO),
        }
    }

    /// A store at an explicitly enrolled HTTPS origin.
    ///
    /// Verifies the server's hostname and TLS certificate for all requests.
    /// With a PEM CA certificate file, trusts only that CA for the store.
    /// AWS configuration supplies the region and credentials, while the
    /// provided origin determines the endpoint. Redirects are disabled.
    pub fn from_aws_https(
        location: S3Location,
        options: &AwsOptions,
        endpoint: &str,
        ca_certificate: Option<&Path>,
    ) -> Result<Self, Error> {
        let endpoint = authority_origin(endpoint)?;
        let tls = if let Some(path) = ca_certificate {
            let pem = std::fs::read(path).context(IoSnafu)?;
            let cert = Certificate::from_pem(&pem).context(AuthorityCertificateSnafu)?;
            TlsConfig::builder()
                .root_certs(RootCerts::from([cert]))
                .build()
        } else {
            TlsConfig::default()
        };
        Self::from_aws_at(location, options, None, Some(endpoint.as_str()), tls)
    }

    fn from_aws_at(
        location: S3Location,
        options: &AwsOptions,
        seed: Option<(Credentials, Option<SystemTime>)>,
        endpoint: Option<&str>,
        tls: TlsConfig,
    ) -> Result<Self, Error> {
        let ambient = Ambient::load(options, seed)?;
        let (endpoint, style) = match endpoint.map(str::to_owned).or(ambient.endpoint) {
            Some(endpoint) => (endpoint, UrlStyle::Path),
            None => default_endpoint(&ambient.region, options.accelerate),
        };
        Self::with_source(
            &endpoint,
            style,
            &ambient.region,
            location,
            ambient.source,
            tls,
        )
    }

    /// The credentials to sign the next request with.
    fn credentials(&self) -> Result<Credentials, Error> {
        match &self.credentials {
            Source::Static(credentials) => Ok(credentials.clone()),
            Source::Provider(cached) => cached.get(),
        }
    }

    /// As [`S3Kv::credentials`], without blocking the thread.
    async fn credentials_async(&self) -> Result<Credentials, Error> {
        match &self.credentials {
            Source::Static(credentials) => Ok(credentials.clone()),
            Source::Provider(cached) => Ok(cached.lease_async(Duration::ZERO).await?.0),
        }
    }

    /// The client for whole keys and exact versions, and its runtime.
    fn versioned(&self) -> Result<&(Runtime, VersionedS3), Error> {
        if let Some(versioned) = self.versioned.get() {
            return Ok(versioned);
        }
        let s3 = VersionedS3::owned(
            self.bucket.name(),
            self.bucket.region(),
            &self.endpoint,
            self.style.into(),
            self.credentials.clone(),
            self.agent.config().tls_config(),
        )?;
        let runtime = Runtime::new()?;
        Ok(self.versioned.get_or_init(|| (runtime, s3)))
    }

    /// The object name for `key`, which must be UTF-8 and a valid key.
    fn object(&self, key: &[u8]) -> Result<String, Error> {
        match str::from_utf8(key) {
            Ok(key) if valid_key(key) => Ok(format!("{}{key}", self.prefix)),
            _ => KeySnafu { key }.fail(),
        }
    }

    /// Take `count` jobs from `jobs` in order, run `work` on each on up to
    /// [`S3Kv::concurrency`] threads, and pass the results to `done` in job
    /// order. A job is taken only while fewer than that many are running and
    /// fewer than `ahead` are taken but not done, so at most that many jobs
    /// and `ahead` results are held at once. Stops at the first failure of
    /// `jobs`, `work` or `done`, once the work started has finished.
    fn in_order<J: Send, R: Send>(
        &self,
        count: usize,
        ahead: usize,
        jobs: impl Iterator<Item = Result<J, Error>>,
        work: impl Fn(J) -> Result<R, Error> + Sync,
        mut done: impl FnMut(R) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let window = self.concurrency;
        let stop = AtomicBool::new(false);
        let (job_tx, job_rx) = mpsc::channel::<(usize, J)>();
        let job_rx = Mutex::new(job_rx);
        thread::scope(|scope| {
            // Dropped on the way out, even by a panic, so idle workers stop.
            let job_tx = job_tx;
            let (result_tx, result_rx) = mpsc::channel();
            for _ in 0..window.min(count) {
                let (result_tx, job_rx, work, stop) = (result_tx.clone(), &job_rx, &work, &stop);
                let worker = move || {
                    loop {
                        let job = job_rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
                        let Ok((index, job)) = job else { break };
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let result = panic::catch_unwind(AssertUnwindSafe(|| work(job)));
                        if result_tx.send((index, result)).is_err() {
                            break;
                        }
                    }
                };
                let spawned = thread::Builder::new()
                    .name("covalence-kv-s3-part".into())
                    .spawn_scoped(scope, worker);
                if let Err(error) = spawned {
                    stop.store(true, Ordering::Relaxed);
                    return Err(Error::Runtime {
                        message: error.to_string(),
                    });
                }
            }
            // Only workers hold senders now, so `recv` fails if all are gone.
            drop(result_tx);
            let mut jobs = jobs.fuse();
            let mut pending = BTreeMap::new();
            let (mut taken, mut returned, mut finished) = (0, 0, 0);
            let result = (|| {
                loop {
                    while taken - returned < window
                        && taken - finished < ahead
                        && let Some(job) = jobs.next()
                    {
                        // The receiver lives as long as this scope.
                        let _ = job_tx.send((taken, job?));
                        taken += 1;
                    }
                    if finished == taken {
                        return Ok(());
                    }
                    if let Some(result) = pending.remove(&finished) {
                        done(result)?;
                        finished += 1;
                        continue;
                    }
                    let (index, result) = result_rx.recv().map_err(|_| Error::Runtime {
                        message: "every part thread stopped".into(),
                    })?;
                    returned += 1;
                    match result {
                        Ok(result) => pending.insert(index, result?),
                        Err(payload) => panic::resume_unwind(payload),
                    };
                }
            })();
            stop.store(true, Ordering::Relaxed);
            drop(job_tx);
            result
        })
    }

    /// Run a request, retrying transient failures with backoff. `request`
    /// returns the status and whatever it read from the response, so a body
    /// that fails partway through is retried too.
    fn send<T>(
        &self,
        request: impl Fn() -> Result<(u16, T), ureq::Error>,
    ) -> Result<(u16, T), Error> {
        let mut attempt = 0;
        loop {
            let result = request();
            let transient = match &result {
                Ok((status, _)) => *status == 429 || (500..600).contains(status),
                Err(error) => !matches!(
                    error,
                    ureq::Error::BadUri(_)
                        | ureq::Error::BodyExceedsLimit(_)
                        | ureq::Error::InvalidProxyUrl
                ),
            };
            if !transient || attempt == RETRIES {
                return result.context(HttpSnafu);
            }
            thread::sleep(backoff(attempt));
            attempt += 1;
        }
    }
}

/// An agent keeping up to `connections` idle connections across shared calls,
/// which reuses the endpoint's addresses for `address_reuse`.
fn agent(connections: usize, address_reuse: Duration, tls: TlsConfig) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(TIMEOUT))
        .max_idle_connections(connections)
        .max_idle_connections_per_host(connections)
        .build();
    ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        resolve::Reusing::new(DefaultResolver::default(), address_reuse),
    )
}

fn authority_origin(endpoint: &str) -> Result<url::Url, Error> {
    let url = url::Url::parse(endpoint).map_err(|_| Error::AuthorityEndpoint)?;
    if url.scheme() != "https"
        || url.host().is_none()
        || url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::AuthorityEndpoint);
    }
    Ok(url)
}

fn exact_etag(value: &str) -> bool {
    value
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .is_some_and(|inner| {
            !inner.is_empty()
                && inner
                    .bytes()
                    .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
        })
}

/// The status and body of a response, read into `buffer`, reading at most
/// `limit` bytes of a 200 or 206 body and [`MAX_ERROR`] bytes of any other.
fn body(
    response: &mut ureq::http::Response<ureq::Body>,
    limit: u64,
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), ureq::Error> {
    body_with(response, limit, |_| body)
}

fn body_with(
    response: &mut ureq::http::Response<ureq::Body>,
    limit: u64,
    buffer: impl FnOnce(usize) -> Vec<u8>,
) -> Result<(u16, Vec<u8>), ureq::Error> {
    let status = response.status().as_u16();
    let limit = if matches!(status, 200 | 206) {
        limit
    } else {
        MAX_ERROR
    };
    // Reading into a buffer of the announced size, up to `limit`, keeps a
    // part from taking up to twice its size as the buffer grows.
    let announced = response
        .headers()
        .get("content-length")
        .and_then(|len| len.to_str().ok()?.parse::<u64>().ok())
        .unwrap_or(0)
        .min(limit);
    let announced = usize::try_from(announced).unwrap_or(0);
    let mut body = buffer(announced);
    body.clear();
    body.reserve(announced);
    // ureq fails once it has read `limit` bytes, even at the end of the body.
    let config = response.body_mut().with_config();
    let mut reader = config.limit(limit.saturating_add(1)).reader();
    reader.read_to_end(&mut body)?;
    Ok((status, body))
}

impl Kv for S3Kv {
    fn get(&self, key: &[u8]) -> Result<Option<Bytes>, covalence_kv_trait::Error> {
        Ok(self.read(key)?)
    }

    /// As [`S3Kv::concurrency`] says, but 1 for writes if there is an upload
    /// budget: a write that does not fit beside others fails.
    fn parallelism(&self, op: Op) -> usize {
        match op {
            Op::Get => self.concurrency,
            _ if self.upload_budget.is_some() => 1,
            _ => self.concurrency,
        }
    }

    /// Query the object size with HEAD.
    ///
    /// - Returns zero for an empty object.
    /// - Returns `None` on a 404 with no provider code or a single
    ///   `x-amz-error-code: NoSuchKey`. A bare 404 can also mean a missing bucket.
    /// - Requires a valid Content-Length on a successful response, else
    ///   [`Error::MissingLength`].
    /// - Does not download the value.
    fn size(&self, key: &[u8]) -> Result<Option<u64>, covalence_kv_trait::Error> {
        Ok(self.read_size(key)?)
    }

    /// Fetch a single range using a signed Range header.
    ///
    /// - Follows [`Kv::get_range`], including its missing/empty/EOF rules.
    /// - A zero-length range asks HEAD, to tell a missing key from an empty range.
    /// - Validates Content-Range and the partial body length.
    /// - Limits the reply to `len`.
    /// - A whole-value 200 reply is sliced, if it is within that limit.
    /// - Servers reject offsets past `i64::MAX`: a start past it asks HEAD, as
    ///   an empty range does, and an end past it is clipped to it.
    /// - Rejects larger or differently positioned replies; no full-fetch fallback.
    fn get_range(
        &self,
        key: &[u8],
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, covalence_kv_trait::Error> {
        Ok(self.read_range(key, start, len)?)
    }

    fn put(&self, key: &[u8], value: Bytes) -> Result<(), covalence_kv_trait::Error> {
        self.write(key, value, Write::Replace)?;
        Ok(())
    }

    /// Stream the value up in parts, reading them in order and holding about
    /// as many parts in memory as move at once.
    fn put_from(
        &self,
        key: &[u8],
        reader: &mut dyn io::Read,
        len: u64,
    ) -> Result<(), covalence_kv_trait::Error> {
        self.write_from(key, reader, len, Write::Replace)?;
        Ok(())
    }

    /// A conditional write: `If-None-Match: *`, atomic in S3. Needs only
    /// `s3:PutObject`.
    fn put_new(&self, key: &[u8], value: Bytes) -> Result<bool, covalence_kv_trait::Error> {
        Ok(self.write(key, value, Write::New)?)
    }

    /// As [`Kv::put_from`], with a conditional write: `If-None-Match: *` on
    /// the PUT or on completing the multipart upload, atomic in S3. A large
    /// value is uploaded in full before S3 decides; when the key is taken,
    /// the upload is aborted (`s3:AbortMultipartUpload`).
    fn put_new_from(
        &self,
        key: &[u8],
        reader: &mut dyn io::Read,
        len: u64,
    ) -> Result<bool, covalence_kv_trait::Error> {
        Ok(self.write_from(key, reader, len, Write::New)?)
    }

    /// Deletes every version of the object, and every delete marker, with
    /// [`VersionedS3::erase`], which says what permissions and server support
    /// that needs. Connects as [`VersionedS3`] does: directly, and over plain
    /// HTTP only to a local or private address, else [`Error::Origin`].
    fn erase(&self, key: &[u8]) -> Result<(), covalence_kv_trait::Error> {
        let object = self.object(key)?;
        let (runtime, s3) = self.versioned()?;
        Ok(block_on(runtime.get(), s3.erase(&object))??)
    }

    /// Stream the value down in ranges, writing them in order and holding
    /// about as many ranges in memory as move at once.
    fn get_to(
        &self,
        key: &[u8],
        writer: &mut dyn io::Write,
    ) -> Result<Option<u64>, covalence_kv_trait::Error> {
        Ok(self.read_to(key, writer)?)
    }

    fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            self.object(key)?;
            self.async_store
                .aget(key)
                .await
                .map_err(async_http::storage_error)
        })
    }

    fn asize<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<u64>> {
        Box::pin(async move {
            self.object(key)?;
            self.async_store
                .asize(key)
                .await
                .map_err(async_http::storage_error)
        })
    }

    fn aget_range<'a>(
        &'a self,
        key: &'a [u8],
        start: u64,
        len: u64,
    ) -> KvFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            self.object(key)?;
            let range = self
                .async_store
                .aget_range(key, start, len)
                .await
                .map_err(async_http::storage_error)?;
            if range.is_some() || len == 0 {
                return Ok(range);
            }
            // HEAD's bare 404 is only a hint. Confirm any possible miss
            // using GET before returning it from a nonempty range read.
            if self
                .async_store
                .aget_stream(key)
                .await
                .map_err(async_http::storage_error)?
                .is_none()
            {
                return Ok(None);
            }
            self.async_store
                .aget_range(key, start, len)
                .await?
                .map(Some)
                .ok_or_else(|| {
                    Error::Status {
                        status: 404,
                        code: None,
                    }
                    .into()
                })
        })
    }

    fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
        Box::pin(async move {
            let len = value.len() as u64;
            let stream = Box::pin(futures_util::stream::once(async { Ok(value) }));
            self.write_stream(key, stream, len, false)
                .await
                .map(|_| ())
                .map_err(async_http::storage_error)
        })
    }

    fn aput_new<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, bool> {
        Box::pin(async move {
            let len = value.len() as u64;
            let stream = Box::pin(futures_util::stream::once(async { Ok(value) }));
            self.write_stream(key, stream, len, true)
                .await
                .map_err(async_http::storage_error)
        })
    }

    fn aput_new_from<'a>(
        &'a self,
        key: &'a [u8],
        stream: ByteStream<'static>,
        len: u64,
    ) -> KvFuture<'a, bool> {
        Box::pin(async move {
            self.write_stream(key, stream, len, true)
                .await
                .map_err(async_http::storage_error)
        })
    }

    fn aget_stream<'a>(
        &'a self,
        key: &'a [u8],
    ) -> KvFuture<'a, Option<(u64, ByteStream<'static>)>> {
        Box::pin(async move {
            self.object(key)?;
            self.async_store
                .aget_stream(key)
                .await
                .map_err(async_http::storage_error)
        })
    }

    /// Ask with HEAD, as [`Kv::size`] does.
    fn exists(&self, key: &[u8]) -> Result<bool, covalence_kv_trait::Error> {
        Ok(self.read_size(key)?.is_some())
    }

    fn aexists<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, bool> {
        Box::pin(async move { Ok(self.asize(key).await?.is_some()) })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, SystemTime},
    };

    use aws_credential_types::provider::{
        ProvideCredentials, SharedCredentialsProvider, future::ProvideCredentials as Future,
    };

    use super::{Cached, Error, REFRESH, Runtime, authority_origin};

    /// A provider counting its calls, whose credentials last `lifetime`.
    #[derive(Debug)]
    struct Counting {
        calls: Arc<AtomicUsize>,
        lifetime: Option<Duration>,
    }

    impl ProvideCredentials for Counting {
        fn provide_credentials<'a>(&'a self) -> Future<'a>
        where
            Self: 'a,
        {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let expiry = self.lifetime.map(|lifetime| SystemTime::now() + lifetime);
            Future::ready(Ok(aws_credential_types::Credentials::new(
                format!("key{call}"),
                "secret",
                Some("token".into()),
                expiry,
                "test",
            )))
        }
    }

    /// Credentials from a [`Counting`] provider, and how often it was asked.
    fn fetch(lifetime: Option<Duration>, times: usize) -> (Vec<String>, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Counting {
            calls: calls.clone(),
            lifetime,
        };
        let cached = Cached::new(
            Runtime::new().unwrap(),
            SharedCredentialsProvider::new(provider),
            None,
        );
        let keys = (0..times)
            .map(|_| {
                let credentials = cached.get().unwrap();
                assert_eq!(credentials.token(), Some("token"));
                credentials.key().to_owned()
            })
            .collect();
        (keys, calls.load(Ordering::SeqCst))
    }

    #[test]
    fn enrolled_authority_requires_an_https_origin() {
        for endpoint in [
            "http://store.example",
            "https://store.example/other",
            "https://store.example/?query",
            "https://store.example/#fragment",
        ] {
            assert!(matches!(
                authority_origin(endpoint),
                Err(Error::AuthorityEndpoint)
            ));
        }
        let mut with_user = url::Url::parse("https://store.example").unwrap();
        with_user.set_username("example").unwrap();
        assert!(matches!(
            authority_origin(with_user.as_str()),
            Err(Error::AuthorityEndpoint)
        ));
        let origin = authority_origin("https://store.example:9443").unwrap();
        assert_eq!(origin.as_str(), "https://store.example:9443/");
    }

    #[test]
    fn credentials_are_kept_until_near_expiry() {
        assert_eq!(fetch(None, 3), (vec!["key0".into(); 3], 1));
        let lasting = Some(REFRESH * 2);
        assert_eq!(fetch(lasting, 3), (vec!["key0".into(); 3], 1));
        let expiring = Some(REFRESH / 2);
        let keys = vec!["key0".into(), "key1".into(), "key2".into()];
        assert_eq!(fetch(expiring, 3), (keys, 3));
    }

    #[test]
    fn seeded_credentials_are_used_until_near_expiry() {
        let seeded = |lifetime: Duration| {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = Counting {
                calls: calls.clone(),
                lifetime: None,
            };
            let seed = super::Credentials::new_with_token("seed", "secret", "token");
            let cached = Cached::new(
                Runtime::new().unwrap(),
                SharedCredentialsProvider::new(provider),
                Some((seed, Some(SystemTime::now() + lifetime))),
            );
            let key = cached.get().unwrap().key().to_owned();
            (key, calls.load(Ordering::SeqCst))
        };
        assert_eq!(seeded(REFRESH * 2), ("seed".into(), 0));
        assert_eq!(seeded(REFRESH / 2), ("key0".into(), 1));
    }

    #[test]
    fn blocking_hits_need_no_runtime_and_respect_the_requested_validity() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Counting {
            calls: calls.clone(),
            lifetime: None,
        };
        let expiry = SystemTime::now() + REFRESH * 2;
        let seed = super::Credentials::new_with_token("seed", "secret", "token");
        let mut cached = Cached::new(
            // Any attempt to start a helper on the hot path would panic.
            Runtime(None),
            SharedCredentialsProvider::new(provider),
            Some((seed, Some(expiry))),
        );
        let (credentials, until) = cached.lease(REFRESH).unwrap();
        assert_eq!(credentials.key(), "seed");
        assert_eq!(until, Some(expiry));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Still fresh for ordinary requests, but not for a longer lease.
        cached.runtime = Runtime::new().unwrap();
        let (credentials, until) = cached.lease(REFRESH * 3).unwrap();
        assert_eq!(credentials.key(), "key0");
        assert_eq!(until, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn credentials_load_inside_an_async_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (keys, calls) = runtime.block_on(async { fetch(None, 1) });
        assert_eq!((keys, calls), (vec!["key0".into()], 1));
    }
}
