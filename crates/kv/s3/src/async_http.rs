//! Preserve S3 response semantics before object_store maps status codes.

use async_trait::async_trait;
use covalence_kv_object_store::object_store::{
    self,
    client::{
        ClientOptions, HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest,
        HttpResponse, HttpService,
    },
};
use futures_util::StreamExt;
use tracing::{Instrument, Span, field::Empty};

use crate::{Error, MAX_ERROR, error::object_failure};

#[derive(Debug)]
pub(crate) struct CheckedConnector(pub(crate) HttpClient);

impl HttpConnector for CheckedConnector {
    fn connect(&self, _: &ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(CheckedService(self.0.clone())))
    }
}

#[derive(Debug)]
struct CheckedService(HttpClient);

fn failure(status: u16, code: Option<String>) -> HttpError {
    HttpError::new(HttpErrorKind::Decode, Error::Status { status, code })
}

fn failed(span: &Span, cause: impl tracing::Value) {
    span.record("otel.status_code", "ERROR");
    span.record("error.type", cause);
}

tokio::task_local! {
    pub(crate) static CREATE_MULTIPART: ();
}

#[async_trait]
impl HttpService for CheckedService {
    async fn call(&self, mut request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let method = request.method().clone();
        let upload = request
            .uri()
            .query()
            .is_some_and(|query| query.split('&').any(|pair| pair.starts_with("uploadId=")));
        let complete = upload && method == "POST";
        let abort = upload && method == "DELETE";
        if complete && CREATE_MULTIPART.try_with(|()| ()).is_ok() {
            // S3 accepts this header without including it in the signature,
            // as used by object_store's conditional multipart copy.
            request
                .headers_mut()
                .insert("if-none-match", "*".parse().unwrap());
        }
        let conditional = request
            .headers()
            .get("if-none-match")
            .is_some_and(|value| value == "*");
        let mut attempt = 0;
        loop {
            let span = tracing::info_span!(
                "s3.http.request",
                otel.kind = "client",
                http.request.method = method.as_str(),
                http.request.resend_count = attempt,
                http.response.status_code = Empty,
                otel.status_code = Empty,
                error.type = Empty,
            );
            let response = self
                .0
                .execute(request.clone())
                .instrument(span.clone())
                .await
                .inspect_err(|error| failed(&span, tracing::field::debug(error.kind())))?;
            let status = response.status();
            span.record("http.response.status_code", status.as_u16());
            let retry = status.as_u16() == 429 || status.is_server_error();
            if !retry || attempt == crate::RETRIES {
                return Self::checked(response, method.as_str(), complete, abort, conditional)
                    .await
                    .inspect_err(|error| {
                        if status.is_success() {
                            failed(&span, tracing::field::debug(error.kind()));
                        } else {
                            failed(&span, status.as_str());
                        }
                    });
            }
            failed(&span, status.as_str());
            drop(span);
            tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
            attempt += 1;
        }
    }
}

impl CheckedService {
    async fn checked(
        response: HttpResponse,
        method: &str,
        complete: bool,
        abort: bool,
        conditional: bool,
    ) -> Result<HttpResponse, HttpError> {
        let status = response.status().as_u16();
        if response.status().is_success() && !(complete || abort) {
            return Ok(response);
        }
        let (mut parts, body) = response.into_parts();
        let mut chunks = body.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            if chunk.len() as u64 >= MAX_ERROR - bytes.len() as u64 {
                return Err(failure(status, None));
            }
            bytes.extend_from_slice(&chunk);
        }

        if status == 404 && (method == "GET" || method == "HEAD") {
            let result = object_failure(status, &parts.headers, &bytes);
            let bare_head = method == "HEAD"
                && bytes.is_empty()
                && !parts.headers.contains_key("x-amz-error-code");
            let confirmed = result.is_ok() && (method == "HEAD" || !bytes.is_empty());
            if !(bare_head || confirmed) {
                return Err(HttpError::new(
                    HttpErrorKind::Decode,
                    result.err().unwrap_or(Error::Status { status, code: None }),
                ));
            }
        }

        let provider_error = |bytes: &[u8]| {
            let Error::Status { code, .. } = crate::error::status_error(status, bytes) else {
                unreachable!()
            };
            code
        };
        if conditional
            && matches!(status, 304 | 412)
            && (status != 412
                || (!bytes.is_empty()
                    && provider_error(&bytes).as_deref() != Some("PreconditionFailed")))
        {
            return Err(failure(status, provider_error(&bytes)));
        }
        if complete && status == 200 {
            let doc = crate::error::xml(bytes.trim_ascii_start());
            let root = doc.as_ref().map(roxmltree::Document::root_element);
            if !root
                .is_some_and(|root| crate::error::s3_element(root, "CompleteMultipartUploadResult"))
            {
                let code = root.and_then(crate::error::error_code);
                if conditional && code.as_deref() == Some("PreconditionFailed") {
                    parts.status = 412.try_into().expect("valid HTTP status");
                } else {
                    return Err(failure(status, code));
                }
            }
        }
        if abort {
            let code = provider_error(&bytes);
            if status == 404 && code.as_deref() == Some("NoSuchUpload") {
                parts.status = 204.try_into().expect("valid HTTP status");
                bytes.clear();
            } else if (status == 404) || (parts.status.is_success() && !bytes.is_empty()) {
                return Err(failure(status, code));
            }
        }
        if parts.status.is_client_error() || parts.status.is_server_error() {
            let absent = status == 404 && (method == "GET" || method == "HEAD");
            let occupied = conditional && parts.status.as_u16() == 412;
            if !(absent || occupied) {
                return Err(failure(status, provider_error(&bytes)));
            }
        }
        Ok(HttpResponse::from_parts(parts, bytes.into()))
    }
}

pub(crate) type Store = covalence_kv_object_store::ObjectStoreKv<
    object_store::prefix::PrefixStore<object_store::aws::AmazonS3>,
>;

struct Credentials(crate::Source);

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

#[async_trait]
impl object_store::CredentialProvider for Credentials {
    type Credential = object_store::aws::AwsCredential;

    async fn get_credential(&self) -> object_store::Result<std::sync::Arc<Self::Credential>> {
        let credentials = match &self.0 {
            crate::Source::Static(credentials) => credentials.clone(),
            crate::Source::Provider(provider) => {
                provider
                    .lease_async(std::time::Duration::ZERO)
                    .await
                    .map_err(|source| object_store::Error::Generic {
                        store: "S3 credentials",
                        source: Box::new(source),
                    })?
                    .0
            }
        };
        Ok(std::sync::Arc::new(Self::Credential {
            key_id: credentials.key().into(),
            secret_key: credentials.secret().into(),
            token: credentials.token().map(str::to_owned),
        }))
    }
}

pub(crate) fn store(
    endpoint: &url::Url,
    style: &rusty_s3::UrlStyle,
    region: &str,
    location: &crate::S3Location,
    credentials: crate::Source,
    tls: &ureq::tls::TlsConfig,
) -> Result<Store, Error> {
    use covalence_kv_object_store::ObjectStoreKv;
    use object_store::{aws, path::Path, prefix::PrefixStore};

    let config_error = |source: &dyn std::error::Error| Error::Runtime {
        message: source.to_string(),
    };
    let client = builder(tls)?
        .connector_layer(tower::util::MapFutureLayer::new(connect))
        .build()
        .map_err(|error| config_error(&error))?;
    let store = aws::AmazonS3Builder::new()
        .with_region(region)
        .with_bucket_name(location.bucket())
        .with_endpoint(endpoint.as_str())
        .with_virtual_hosted_style_request(matches!(style, rusty_s3::UrlStyle::VirtualHost))
        .with_allow_http(endpoint.scheme() == "http")
        .with_credentials(std::sync::Arc::new(Credentials(credentials)))
        .with_checksum_algorithm(aws::Checksum::SHA256)
        .with_retry(object_store::RetryConfig {
            max_retries: crate::RETRIES as usize,
            backoff: object_store::BackoffConfig {
                init_backoff: std::time::Duration::from_millis(500),
                max_backoff: std::time::Duration::from_secs(2),
                base: 2.0,
            },
            ..Default::default()
        })
        .with_http_connector(CheckedConnector(HttpClient::new(client)))
        .build()
        .map_err(|error| config_error(&error))?;
    let prefix = Path::parse(location.prefix().trim_end_matches('/'))
        .map_err(|error| config_error(&error))?;
    Ok(ObjectStoreKv::new(PrefixStore::new(store, prefix)))
}

// Only a new connection enters this future. Its time includes name resolution and TLS.
#[tracing::instrument(name = "s3.connect", skip_all, fields(otel.status_code, error.type))]
async fn connect<T, E>(future: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    future
        .await
        .inspect_err(|_| failed(&Span::current(), "connect"))
}

/// The HTTP client for S3 requests: no redirects, no response decompression,
/// and [`crate::TIMEOUT`] to connect and for each read.
pub(crate) fn client(tls: &ureq::tls::TlsConfig) -> Result<reqwest::Client, Error> {
    builder(tls)?.build().map_err(|error| Error::Runtime {
        message: error.to_string(),
    })
}

/// A builder for [`client`], for callers that change more settings.
pub(crate) fn builder(tls: &ureq::tls::TlsConfig) -> Result<reqwest::ClientBuilder, Error> {
    let config_error = |source: &dyn std::error::Error| Error::Runtime {
        message: source.to_string(),
    };
    let mut client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(crate::TIMEOUT)
        .read_timeout(crate::TIMEOUT)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate();
    if let ureq::tls::RootCerts::Specific(certs) = tls.root_certs() {
        let certs = certs
            .iter()
            .map(|cert| reqwest::Certificate::from_der(cert.der()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| config_error(&error))?;
        client = client.tls_certs_only(certs);
    }
    Ok(client)
}

pub(crate) fn storage_error(error: covalence_kv_trait::Error) -> covalence_kv_trait::Error {
    use std::error::Error as _;
    let mut source = error.source();
    while let Some(current) = source {
        if current.is::<covalence_kv_object_store::Error>() {
            return error;
        }
        if let Some(Error::Status { status, code }) = current.downcast_ref::<Error>() {
            return Error::Status {
                status: *status,
                code: code.clone(),
            }
            .into();
        }
        source = current.source();
    }
    error
}

fn backend(source: object_store::Error) -> covalence_kv_trait::Error {
    covalence_kv_trait::Error::Backend {
        source: Box::new(source),
    }
}

async fn take_part(
    stream: &mut covalence_lib_data::ByteStream<'static>,
    carry: &mut covalence_lib_data::Bytes,
    mut remaining: u64,
) -> Result<object_store::PutPayload, covalence_kv_trait::Error> {
    use covalence_kv_trait::Error::Io;
    use std::io::ErrorKind;

    let mut chunks = Vec::new();
    while remaining != 0 {
        if carry.is_empty() {
            *carry = stream
                .next()
                .await
                .ok_or_else(|| Io {
                    source: ErrorKind::UnexpectedEof.into(),
                })?
                .map_err(|source| Io { source })?;
        }
        let take = remaining.min(carry.len() as u64) as usize;
        if take != 0 {
            chunks.push(carry.split_to(take));
            remaining -= take as u64;
        }
    }
    Ok(chunks.into_iter().collect())
}

async fn end_of_stream(
    stream: &mut covalence_lib_data::ByteStream<'static>,
    carry: &covalence_lib_data::Bytes,
) -> Result<(), covalence_kv_trait::Error> {
    use covalence_kv_trait::Error::Io;
    use std::io::ErrorKind;

    if carry.is_empty() {
        while let Some(chunk) = stream.next().await {
            if !chunk.map_err(|source| Io { source })?.is_empty() {
                return Err(Io {
                    source: ErrorKind::InvalidData.into(),
                });
            }
        }
        return Ok(());
    }
    Err(Io {
        source: ErrorKind::InvalidData.into(),
    })
}

static WRITE_RUNTIME: std::sync::LazyLock<Result<tokio::runtime::Runtime, std::io::Error>> =
    std::sync::LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("covalence-s3-uploads")
            .enable_all()
            .build()
    });

impl crate::S3Kv {
    pub(crate) async fn write_stream(
        &self,
        key: &[u8],
        stream: covalence_lib_data::ByteStream<'static>,
        len: u64,
        create: bool,
    ) -> Result<bool, covalence_kv_trait::Error> {
        let runtime = WRITE_RUNTIME.as_ref().map_err(|error| Error::Runtime {
            message: error.to_string(),
        })?;
        tokio_util::context::TokioContext::new(
            self.write_stream_inner(key, stream, len, create),
            runtime.handle().clone(),
        )
        .await
    }

    async fn write_stream_inner(
        &self,
        key: &[u8],
        mut stream: covalence_lib_data::ByteStream<'static>,
        len: u64,
        create: bool,
    ) -> Result<bool, covalence_kv_trait::Error> {
        use covalence_kv_object_store::Error::Abort;
        use futures_util::stream::FuturesUnordered;
        use object_store::{ObjectStore, PutMode, path::Path};

        self.object(key)?;
        let path = Path::parse(str::from_utf8(key).expect("key was validated"))
            .map_err(|source| backend(source.into()))?;
        let plan = self.upload_plan(len)?;
        let _reserved = self
            .upload_budget
            .as_ref()
            .map(|budget| budget.reserve(plan.buffer_bytes))
            .transpose()?;
        let store = self.async_store.object_store();
        let mut carry = covalence_lib_data::Bytes::new();
        if !plan.multipart {
            let payload = take_part(&mut stream, &mut carry, len).await?;
            end_of_stream(&mut stream, &carry).await?;
            let mode = if create {
                PutMode::Create
            } else {
                PutMode::Overwrite
            };
            let span = tracing::info_span!(
                "s3.put_object",
                s3.size = len,
                s3.create = create,
                otel.status_code = Empty,
                error.type = Empty,
            );
            return match store
                .put_opts(&path, payload, mode.into())
                .instrument(span.clone())
                .await
            {
                Ok(_) => Ok(true),
                Err(object_store::Error::AlreadyExists { .. }) if create => Ok(false),
                Err(error) => {
                    failed(
                        &span,
                        match crate::FailureKind::of(&error) {
                            Some(crate::FailureKind::Denied) => "denied",
                            Some(crate::FailureKind::Unavailable) => "unavailable",
                            None => "backend",
                        },
                    );
                    Err(backend(error))
                }
            };
        }

        let mut upload = store
            .put_multipart_opts(&path, Default::default())
            .await
            .map_err(backend)?;
        let mut pending = FuturesUnordered::<object_store::UploadPart>::new();
        let stored = async {
            let mut left = len;
            while left != 0 {
                if pending.len() == self.concurrency {
                    pending
                        .next()
                        .await
                        .expect("nonempty uploads")
                        .map_err(backend)?;
                }
                let count = left.min(plan.part_bytes);
                let payload = take_part(&mut stream, &mut carry, count).await?;
                pending.push(upload.put_part(payload));
                left -= count;
            }
            end_of_stream(&mut stream, &carry).await?;
            while let Some(result) = pending.next().await {
                result.map_err(backend)?;
            }
            let complete = upload.complete();
            let result = if create {
                CREATE_MULTIPART.scope((), complete).await
            } else {
                complete.await
            };
            match result {
                Ok(_) => Ok(true),
                Err(object_store::Error::Precondition { .. }) if create => Ok(false),
                Err(error) => Err(backend(error)),
            }
        }
        .await;

        if matches!(stored, Ok(true)) {
            return stored;
        }
        while pending.next().await.is_some() {}
        if let Err(source) = upload.abort().await {
            return Err(match stored {
                Ok(false) => backend(source),
                Err(cause) => Abort {
                    cause: Box::new(cause),
                    source,
                }
                .into(),
                Ok(true) => unreachable!(),
            });
        }
        stored
    }
}
