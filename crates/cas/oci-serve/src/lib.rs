#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod auth;
mod catalog;
mod ranges;
mod refs;
mod routes;

use std::{
    convert::Infallible,
    fs::File,
    io,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::ImageError;
use covalence_cas_sqlite::{Sha256Policy, SqliteCas};
use covalence_cas_trait::Cas;
use covalence_lib_error::snafu::Snafu;
use covalence_lib_sqlite::Connection;
use http_body_util::BodyExt;
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, WWW_AUTHENTICATE},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
};

use auth::Decision;
pub use auth::{Auth, Basic, TokenIssuer};
use refs::Refs;
use routes::{Query, Route};

const MAX_BLOB: u64 = 512 << 20;
const MAX_MANIFEST: u64 = 4 << 20;
const MAX_CONNECTIONS: usize = 64;
const MAX_BODIES: usize = 8;
type Reply = Response<ResponseBody>;

#[derive(Default)]
struct ResponseBody {
    bytes: Bytes,
    permit: Option<OwnedSemaphorePermit>,
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.bytes.is_empty() {
            return Poll::Ready(None);
        }
        let size = self.bytes.len().min(64 * 1024);
        Poll::Ready(Some(Ok(Frame::data(self.bytes.split_to(size)))))
    }

    fn is_end_stream(&self) -> bool {
        self.bytes.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.bytes.len() as u64)
    }
}

/// A failure to configure or run the registry.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The listener or token configuration is invalid.
    #[snafu(display("invalid registry configuration"))]
    Configuration,
    /// Persistent registry metadata is invalid or unavailable.
    #[snafu(display("invalid registry state"))]
    State,
    /// An operating system operation failed.
    #[snafu(context(false), display("registry I/O: {source}"))]
    Io {
        /// The operating system error.
        source: io::Error,
    },
    /// A CAS operation failed.
    #[snafu(context(false), display("registry CAS: {source}"))]
    Store {
        /// The CAS error.
        source: covalence_cas_trait::Error,
    },
    /// A digest mapping could not be checked or saved.
    #[snafu(context(false), display("registry digest mapping: {source}"))]
    Image {
        /// The OCI storage error.
        source: ImageError,
    },
    /// A local imported closure is missing metadata or disagrees with its catalog.
    #[snafu(display("cannot admit imported closure: {reason}"))]
    Catalog {
        /// The catalog check that failed.
        reason: &'static str,
    },
    /// A database operation failed.
    #[snafu(context(false), display("registry refs: {source}"))]
    Database {
        /// The SQLite error.
        source: covalence_lib_sqlite::Error,
    },
}

enum Failure {
    Client(StatusCode, &'static str),
    Internal(Error),
}

impl Failure {
    fn upload_unknown() -> Self {
        Self::Client(StatusCode::NOT_FOUND, "BLOB_UPLOAD_UNKNOWN")
    }

    fn reply(self) -> Reply {
        match self {
            Self::Client(status, code) => error(status, code),
            Self::Internal(source) => {
                eprintln!("{source}");
                error(StatusCode::INTERNAL_SERVER_ERROR, "UNKNOWN")
            }
        }
    }
}

impl<T: Into<Error>> From<T> for Failure {
    fn from(source: T) -> Self {
        Self::Internal(source.into())
    }
}

/// An OCI Distribution v1.1 server for a private fixture.
pub struct RegistryServer {
    refs: Refs,
    auth: Auth,
    bodies: Arc<Semaphore>,
    ranges: ranges::RangeCache,
}

impl RegistryServer {
    /// Keep registry content and refs in memory for the life of the server.
    pub fn memory(auth: Auth) -> Result<Self, Error> {
        Self::with_store(Arc::new(MemoryCas::default()), auth)
    }

    /// Keep refs in memory and use the supplied store for verified content.
    ///
    /// The registry may retain verified blob bytes for subsequent range
    /// requests. Use registry authorization and membership to control access.
    pub fn with_store(cas: Arc<dyn Cas>, auth: Auth) -> Result<Self, Error> {
        Self::new(Connection::open_in_memory()?, cas, auth)
    }

    /// Open persistent refs and content databases in the supplied directory.
    ///
    /// The directory is created if necessary. Keep the two database files
    /// together when moving a registry.
    pub fn open(dir: impl AsRef<Path>, auth: Auth) -> Result<Self, Error> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let cas = SqliteCas::open_with(dir.join("cas.db"), Sha256Policy::OnDemand)?;
        let refs = Connection::open(dir.join("refs.db"))?;
        Self::new(refs, Arc::new(cas), auth)
    }

    fn new(db: Connection, cas: Arc<dyn Cas>, auth: Auth) -> Result<Self, Error> {
        Ok(Self {
            refs: Refs::new(db, cas)?,
            auth,
            bodies: Arc::new(Semaphore::new(MAX_BODIES)),
            ranges: ranges::RangeCache::new(MAX_BLOB as usize),
        })
    }

    /// Serve HTTP/1.1 on a bound listener with TCP_NODELAY.
    ///
    /// Anonymous and Basic modes require a loopback listener. Use a private
    /// network or a TLS proxy to protect Bearer tokens in transit.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> Result<(), Error> {
        if !listener.local_addr()?.ip().is_loopback() && !matches!(self.auth, Auth::Bearer(_)) {
            return Err(Error::Configuration);
        }
        let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let permit = connections
                .clone()
                .acquire_owned()
                .await
                .expect("semaphore stays open");
            let (stream, _) = listener.accept().await?;
            if let Err(source) = stream.set_nodelay(true) {
                eprintln!("registry TCP_NODELAY: {source}");
                continue;
            }
            let server = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let service = service_fn(move |request| {
                    let server = server.clone();
                    async move {
                        let head = request.method() == Method::HEAD;
                        let mut reply = server.handle(request).await.unwrap_or_else(Failure::reply);
                        if head {
                            *reply.body_mut() = ResponseBody::default();
                        }
                        Ok::<_, std::convert::Infallible>(reply)
                    }
                });
                let _ = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(15))
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Result<Reply, Failure> {
        let (parts, body) = request.into_parts();
        let path = parts.uri.path();
        if parts.method == Method::GET
            && path == "/token"
            && let Auth::Bearer(issuer) = &self.auth
        {
            let scopes =
                url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
                    .filter_map(|(key, value)| (key == "scope").then(|| value.into_owned()))
                    .collect::<Vec<_>>();
            return Ok(match issuer.exchange(&parts.headers, &scopes) {
                Some(token) => {
                    let mut reply = json(
                        StatusCode::OK,
                        "application/json",
                        serde_json::json!({"token": token, "expires_in": 300}),
                    );
                    reply
                        .headers_mut()
                        .insert("cache-control", HeaderValue::from_static("no-store"));
                    reply
                }
                None => {
                    let mut reply = error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
                    reply.headers_mut().insert(
                        WWW_AUTHENTICATE,
                        HeaderValue::from_static("Basic realm=\"covalence token service\""),
                    );
                    reply
                }
            });
        }
        if matches!(parts.method, Method::GET | Method::HEAD) && path == "/v2/" {
            let mut reply = match self.auth.authorize(&parts.headers, None) {
                Decision::Allow => empty(StatusCode::OK),
                decision => denied(decision),
            };
            reply.headers_mut().insert(
                "docker-distribution-api-version",
                HeaderValue::from_static("registry/2.0"),
            );
            return Ok(reply);
        }
        let route = Route::parse(path, &parts.method)?;
        let (repo, action) = route.required();
        match self.auth.authorize(&parts.headers, Some((repo, action))) {
            Decision::Allow => {}
            decision => return Ok(denied(decision)),
        }
        let (route, tag_version) = if route.tagged_put() {
            let server = self.clone();
            tokio::task::spawn_blocking(move || {
                let tag_version = route.tag_snapshot(&server)?;
                Ok::<_, Failure>((route, tag_version))
            })
            .await
            .map_err(|_| Error::State)??
        } else {
            (route, None)
        };
        let permit = if route.body_limit().is_some() || route.reads_object() {
            Some(
                self.bodies
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("semaphore stays open"),
            )
        } else {
            None
        };
        let payload = if let Some(limit) = route.body_limit() {
            tokio::time::timeout(Duration::from_secs(300), spool(body, &parts.headers, limit))
                .await
                .map_err(|_| Failure::Client(StatusCode::REQUEST_TIMEOUT, "UNKNOWN"))??
        } else {
            Payload {
                file: None,
                size: 0,
            }
        };
        let server = self.clone();
        tokio::task::spawn_blocking(move || {
            let query = Query::new(parts.uri.query());
            let mut reply = route.run(&server, &parts.headers, &query, payload, tag_version)?;
            if route.reads_object() {
                reply.body_mut().permit = permit;
            }
            Ok(reply)
        })
        .await
        .map_err(|_| Error::State)?
    }
}

fn value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn response(status: StatusCode, bytes: Bytes) -> Reply {
    Response::builder()
        .status(status)
        .body(ResponseBody {
            bytes,
            permit: None,
        })
        .expect("valid response")
}

fn empty(status: StatusCode) -> Reply {
    response(status, Bytes::new())
}

fn json(status: StatusCode, media: &'static str, data: serde_json::Value) -> Reply {
    let mut reply = response(status, Bytes::from(data.to_string()));
    reply
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(media));
    reply
}

fn error(status: StatusCode, code: &'static str) -> Reply {
    json(
        status,
        "application/json",
        serde_json::json!({"errors":[{"code":code}]}),
    )
}

fn denied(decision: Decision) -> Reply {
    match decision {
        Decision::Challenge(challenge) => {
            let mut reply = error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
            header(&mut reply, WWW_AUTHENTICATE.as_str(), &challenge);
            reply
        }
        Decision::Deny => error(StatusCode::FORBIDDEN, "DENIED"),
        Decision::Allow => unreachable!(),
    }
}

fn header(reply: &mut Reply, name: &'static str, value: &str) {
    reply.headers_mut().insert(
        name,
        HeaderValue::from_str(value).expect("validated header"),
    );
}

struct Payload {
    file: Option<File>,
    size: u64,
}

async fn spool(mut body: Incoming, headers: &HeaderMap, limit: u64) -> Result<Payload, Failure> {
    let length = value(headers, CONTENT_LENGTH.as_str()).and_then(|text| text.parse::<u64>().ok());
    let too_large = Failure::Client(StatusCode::PAYLOAD_TOO_LARGE, "SIZE_INVALID");
    if length.is_some_and(|expected| expected > limit) {
        return Err(too_large);
    }
    let mut file = None;
    let mut size = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| Failure::Client(StatusCode::BAD_REQUEST, "SIZE_INVALID"))?;
        let Ok(bytes) = frame.into_data() else {
            continue;
        };
        size += bytes.len() as u64;
        if size > limit {
            return Err(too_large);
        }
        if file.is_none() {
            let tmp = tokio::task::spawn_blocking(tempfile::tempfile)
                .await
                .map_err(|_| Error::State)??;
            file = Some(tokio::io::BufWriter::new(tokio::fs::File::from_std(tmp)));
        }
        if let Some(file) = file.as_mut() {
            file.write_all(&bytes).await?;
        }
    }
    if length.is_some_and(|expected| expected != size) {
        return Err(Failure::Client(StatusCode::BAD_REQUEST, "SIZE_INVALID"));
    }
    let file = if let Some(mut writer) = file {
        writer.flush().await?;
        let mut file = writer.into_inner();
        file.rewind().await?;
        Some(file.into_std().await)
    } else {
        None
    };
    Ok(Payload { file, size })
}
