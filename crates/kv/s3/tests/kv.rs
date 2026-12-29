use std::{
    fs,
    io::{self, Read, Write},
    net::TcpListener,
    path::Path,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use covalence_kv_s3::{Credentials, Error, FailureKind, ListOptions, ListPage, S3Kv, S3Location};
use covalence_kv_trait::Kv;
use covalence_lib_data::Bytes;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use pollster::block_on;
use s3s::{auth::SimpleAuth, service::S3ServiceBuilder};
use s3s_fs::FileSystem;
use tokio::sync::oneshot;

#[path = "support/child.rs"]
mod child;

const KEY: &str = "test-key";
const SECRET: &str = "test-secret";

fn check(kv: &S3Kv) {
    assert_eq!(kv.get(b"a/b").unwrap(), None);
    assert!(!kv.exists(b"a/b").unwrap());
    kv.put(b"a/b", Bytes::from_static(b"one")).unwrap();
    assert!(kv.exists(b"a/b").unwrap());
    assert!(block_on(kv.aexists(b"a/b")).unwrap());
    assert!(!kv.exists(b"a/c").unwrap());
    assert_eq!(block_on(kv.aget(b"a/b")).unwrap().unwrap(), "one");
    block_on(kv.aput(b"a/b", Bytes::from_static(b"two"))).unwrap();
    assert_eq!(kv.get(b"a/b").unwrap().unwrap(), "two");
}

/// The S3 error behind a store error.
fn s3_error(error: covalence_kv_trait::Error) -> Error {
    match error {
        covalence_kv_trait::Error::Backend { source } => *source.downcast().unwrap(),
        error => panic!("{error}"),
    }
}

/// Keys that S3 cannot hold as given.
const S3_INVALID: [&[u8]; 9] = [
    b"", b"/a", b"a/", b"a//b", b".", b"a/./b", b"..", b"a/..", b"a\xff",
];

fn location(s: &str) -> S3Location {
    s.parse().unwrap()
}

/// A store for `location` on the server at `endpoint`.
fn kv(endpoint: &str, location: &str, secret: &str) -> S3Kv {
    let credentials = Credentials::new(KEY, secret);
    S3Kv::new(endpoint, "us-east-1", self::location(location), credentials).unwrap()
}

/// An S3 server on its own thread, stopped and joined when dropped.
struct Server {
    endpoint: String,
    /// TCP connections accepted (reused requests do not increase this).
    accepted: Arc<AtomicUsize>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    /// Each request as `METHOD URI RANGE`, in the order they were answered.
    answered: Arc<Mutex<Vec<String>>>,
    /// The most requests served at once.
    peak: Arc<AtomicUsize>,
}

/// What a server does with a request besides serving it.
#[derive(Clone, Copy)]
enum Act {
    Serve,
    /// Serve it once a request containing this has been answered, or after
    /// ten seconds.
    After(&'static str),
    /// Serve it, then answer 403 instead.
    Deny,
    /// Replace the body after signing, preserving its length.
    Corrupt,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.thread.take().unwrap().join().unwrap();
    }
}

/// Serve an S3 bucket named `test` from `root`.
fn serve(root: &Path) -> Server {
    serve_with(root, |_| Act::Serve)
}

/// Serve an S3 bucket named `test` from `root`, acting on each request as
/// `hook` says given its `METHOD URI RANGE`.
fn serve_with(root: &Path, hook: impl Fn(&str) -> Act + Send + Sync + 'static) -> Server {
    std::fs::create_dir(root.join("test")).unwrap();
    let mut builder = S3ServiceBuilder::new(FileSystem::new(root).unwrap());
    builder.set_auth(SimpleAuth::from_single(KEY, SECRET));
    let service = builder.build();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let (stop, stopped) = oneshot::channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    let answered = Arc::new(Mutex::new(Vec::<String>::new()));
    let peak = Arc::new(AtomicUsize::new(0));
    let live = Arc::new(AtomicUsize::new(0));
    let hook = Arc::new(hook);
    let (log, top) = (answered.clone(), peak.clone());
    let handle = move |request: hyper::Request<hyper::body::Incoming>| {
        let (service, hook, log, live, top) = (
            service.clone(),
            hook.clone(),
            log.clone(),
            live.clone(),
            top.clone(),
        );
        async move {
            let range = request
                .headers()
                .get("range")
                .map(|range| range.to_str().unwrap());
            let line = format!(
                "{} {} {}",
                request.method(),
                request.uri(),
                range.unwrap_or("")
            );
            let act = hook(&line);
            top.fetch_max(live.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            if let Act::After(other) = act {
                let deadline = Instant::now() + Duration::from_secs(10);
                let answered = || log.lock().unwrap().iter().any(|line| line.contains(other));
                while !answered() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            let mut request = request.map(s3s::Body::from);
            if let Act::Corrupt = act {
                let len = request.headers()["content-length"]
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                // Drain the socket before replacing the body so the client receives
                // the checksum error, not a race with a closed upload connection.
                let mut bytes = request
                    .body_mut()
                    .store_all_limited(len)
                    .await
                    .unwrap()
                    .to_vec();
                bytes[0] ^= 1;
                *request.body_mut() = bytes.into();
            }
            let mut response = service.call(request).await;
            live.fetch_sub(1, Ordering::SeqCst);
            if let (Act::Deny, Ok(response)) = (act, &mut response) {
                let denied = "<Error><Code>AccessDenied</Code></Error>".to_owned();
                *response = hyper::Response::builder()
                    .status(403)
                    .body(denied.into())
                    .unwrap();
            }
            log.lock().unwrap().push(line);
            response
        }
    };
    let thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Dropping the runtime when `stopped` resolves cancels these tasks.
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::Relaxed);
                let service = hyper::service::service_fn(handle.clone());
                tokio::spawn(async move {
                    let _ = Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        });
        let _ = runtime.block_on(stopped);
    });
    Server {
        endpoint,
        accepted,
        stop: Some(stop),
        thread: Some(thread),
        answered,
        peak,
    }
}

/// A fake server that answers one connection with each of `responses` in
/// turn, or gives up after ten seconds. Joining it gives each request.
fn fake(responses: Vec<String>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut heads = Vec::new();
        for response in responses {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                    Err(_) => return heads,
                }
            };
            stream.set_nonblocking(false).unwrap();
            heads.push(read_request(&mut stream));
            stream.write_all(response.as_bytes()).unwrap();
        }
        heads
    });
    (endpoint, thread)
}

/// Read a request with a `Content-Length` body, returning it as text.
fn read_request(stream: &mut impl Read) -> String {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    let mut expected = None;
    loop {
        let read = stream.read(&mut buffer).unwrap();
        assert_ne!(read, 0, "the request ended early");
        request.extend_from_slice(&buffer[..read]);
        if expected.is_none()
            && let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
        {
            let head = str::from_utf8(&request[..end]).unwrap();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(": "))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
            expected = Some(end + 4 + length);
        }
        if expected.is_some_and(|length| request.len() >= length) {
            return String::from_utf8_lossy(&request).into_owned();
        }
    }
}

/// A response with `status`, closing the connection, and `body`.
fn response(status: &str, body: &str) -> String {
    let length = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
}

#[test]
fn async_spans_separate_uploads_connections_and_retries_without_request_data() {
    use tracing_subscriber::{filter::filter_fn, fmt::format::FmtSpan, layer::SubscriberExt};

    // Tracing callsite registration is shared with all other threads in the process.
    if std::env::var_os(child::CHILD).is_none() {
        return child::in_child(
            "async_spans_separate_uploads_connections_and_retries_without_request_data",
        );
    }
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = kv(&server.endpoint, "s3://test", SECRET);
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_span_events(FmtSpan::CLOSE)
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish()
        // The test server logs the requests it receives.
        .with(filter_fn(|metadata| !metadata.target().starts_with("s3s")));
    // For every thread: a span that closes where there is no subscriber never
    // lets its parent close, and connections can finish on a runtime thread.
    tracing::subscriber::set_global_default(subscriber).unwrap();
    // A connection that a request started but did not need finishes on its own,
    // and keeps the request's span open until then.
    let wait_for = |what: &str, found: &dyn Fn(&str) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let spans = fs::read_to_string(log.path()).unwrap();
            if found(&spans) {
                return spans;
            }
            assert!(Instant::now() < deadline, "no {what}:\n{spans}");
            thread::sleep(Duration::from_millis(5));
        }
    };
    let object = b"private-object";
    let value = "private-value";
    assert!(block_on(store.aput_new(object, value.into())).unwrap());
    let (_, stream) = block_on(store.aget_stream(object)).unwrap().unwrap();
    // GET stops at headers, even with the body still live.
    wait_for("closed GET span", &|spans| {
        spans.lines().any(|line| {
            line.contains("http.request.method=\"GET\"")
                && line.contains("http.response.status_code=200")
                && !line.contains("s3.connect")
        })
    });
    drop(stream);
    for _ in 0..5 {
        assert_eq!(block_on(store.aget(object)).unwrap().unwrap(), value);
    }
    let connects = |spans: &str| -> Vec<String> {
        let lines = spans.lines().filter(|line| line.contains("s3.connect"));
        lines.map(str::to_owned).collect()
    };
    let connects = connects(&wait_for("span for each connection", &|spans| {
        connects(spans).len() == server.accepted.load(Ordering::Relaxed)
    }));
    assert!(connects.len() < server.answered.lock().unwrap().len());
    assert!(connects[0].contains("s3.put_object"));
    assert!(connects.iter().all(|line| line.contains("s3.http.request")));

    let (endpoint, replies) = fake(vec![
        response("412 Precondition Failed", ""),
        response("503 Service Unavailable", ""),
        response("403 Forbidden", "<Error><Code>PrivateCode</Code></Error>"),
    ]);
    let store = kv(&endpoint, "s3://test", SECRET);
    assert!(!block_on(store.aput_new(object, value.into())).unwrap());
    let result = block_on(store.aput_new(object, value.into()));
    assert_eq!(
        FailureKind::of(&result.unwrap_err()),
        Some(FailureKind::Denied)
    );
    assert_eq!(replies.join().unwrap().len(), 3);
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(
        output
            .lines()
            .any(|line| line.contains("http.response.status_code=412")
                && !line.contains("otel.status_code=\"ERROR\""))
    );
    for (attempt, status) in [(0, 503), (1, 403)] {
        assert!(output.lines().any(|line| line.contains("s3.http.request")
            && line.contains(&format!("http.request.resend_count={attempt}"))
            && line.contains(&format!("http.response.status_code={status}"))
            && line.contains(&format!("error.type=\"{status}\""))
            && line.contains("otel.status_code=\"ERROR\"")));
    }
    for private in [
        "private-object",
        value,
        KEY,
        SECRET,
        "127.0.0.1",
        "PrivateCode",
        "Authorization",
    ] {
        assert!(!output.contains(private));
    }
}

#[test]
fn versioned_replacement_classifies_conditional_responses() {
    let (endpoint, server) = fake(vec![
        response("404 Not Found", "<Error><Code>NoSuchKey</Code></Error>"),
        response("404 Not Found", "<Error><Code>NoSuchBucket</Code></Error>"),
        response("404 Not Found", "<Error><Code>AccessDenied</Code></Error>"),
        response("404 Not Found", "not found"),
        response("409 Conflict", ""),
        response("412 Precondition Failed", ""),
        response("200 OK", ""),
    ]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    let replace = || kv.replace_versioned(b"root", Bytes::from_static(b"new"), "\"old\"");

    assert!(!replace().unwrap());
    for expected in [Some("NoSuchBucket"), Some("AccessDenied"), None] {
        let error = replace().unwrap_err();
        assert!(
            matches!(
                &error,
                Error::Status { status: 404, code } if code.as_deref() == expected
            ),
            "{error:?}"
        );
    }
    assert!(!replace().unwrap());
    assert!(!replace().unwrap());
    assert!(replace().unwrap());

    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 7);
    for request in requests {
        assert!(request.starts_with("PUT /test/root?"), "{request}");
        assert!(
            request
                .to_ascii_lowercase()
                .contains("\r\nif-match: \"old\"\r\n"),
            "{request}"
        );
    }
}

#[test]
fn versioned_reads_obey_the_byte_limit() {
    const ETAG: &str = "\"current\"";
    let cases = [
        (2, "ab"),
        (2, "abc"),
        (2, "abcd"),
        (0, ""),
        (0, "a"),
        (u64::MAX, "ab"),
    ];
    let (endpoint, server) = fake(
        cases
            .iter()
            .map(|&(_, body)| {
                response("200 OK", body).replace(
                    "Connection: close",
                    &format!("ETag: {ETAG}\r\nConnection: close"),
                )
            })
            .collect(),
    );
    let kv = kv(&endpoint, "s3://test", SECRET);
    for (limit, body) in cases {
        let result = kv.read_versioned(b"root", limit);
        if body.len() as u64 <= limit {
            let (bytes, etag) = result.unwrap().unwrap();
            assert_eq!(bytes.as_ref(), body.as_bytes());
            assert_eq!(etag, ETAG);
        } else {
            assert!(
                matches!(result, Err(Error::ReadLimit { limit: actual }) if actual == limit),
                "{result:?}"
            );
        }
    }
    assert_eq!(server.join().unwrap().len(), cases.len());
}

#[test]
fn versioned_reads_classify_errors_at_small_limits() {
    let missing = "<Error><Code>NoSuchKey</Code></Error>";
    // A valid-looking prefix cannot prove absence when the error body is capped.
    let cap = 64 << 10;
    let mut oversized = missing.to_owned();
    oversized.extend(std::iter::repeat_n(' ', cap - missing.len()));
    oversized.push_str("trailing garbage");
    let mut responses = vec![
        response("404 Not Found", missing),
        response("404 Not Found", &oversized),
        response("206 Partial Content", &oversized),
    ];
    // The store retries a 500 before returning its status.
    responses.extend(std::iter::repeat_n(
        response(
            "500 Internal Server Error",
            "<Error><Code>InternalError</Code></Error>",
        ),
        4,
    ));
    let (endpoint, server) = fake(responses);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(kv.read_versioned(b"root", 2).unwrap(), None);
    assert!(matches!(
        kv.read_versioned(b"root", u64::MAX),
        Err(Error::Status {
            status: 404,
            code: None
        })
    ));
    assert!(matches!(
        kv.read_versioned(b"root", u64::MAX),
        Err(Error::Status {
            status: 206,
            code: None
        })
    ));
    let error = kv.read_versioned(b"root", 2).unwrap_err();
    assert!(
        matches!(
            &error,
            Error::Status { status: 500, code } if code.as_deref() == Some("InternalError")
        ),
        "{error:?}"
    );
    assert_eq!(FailureKind::of(&error), Some(FailureKind::Unavailable));
    assert_eq!(server.join().unwrap().len(), 7);
}

#[test]
fn locations() {
    for (s, bucket, prefix) in [
        ("s3://b", "b", ""),
        ("s3://b/", "b", ""),
        ("s3://b/p", "b", "p/"),
        ("s3://b/p/q/", "b", "p/q/"),
    ] {
        let location = location(s);
        assert_eq!((location.bucket(), location.prefix()), (bucket, prefix));
    }
    assert_eq!(location("s3://b/p").to_string(), "s3://b/p/");
    for s in [
        "b",
        "s3://",
        "s3:///p",
        "s3://b//",
        "s3://b//p",
        "s3://b/./p",
        "s3://../p",
    ] {
        let error = s.parse::<S3Location>().unwrap_err();
        assert!(matches!(error, Error::Location { .. }), "{s}: {error}");
    }
}

#[test]
fn listing_is_paginated_signed_and_relative() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = kv(&server.endpoint, "s3://test/p", SECRET);
    // Populate files directly so the test measures listing, not 1,001 PUTs.
    fs::create_dir_all(root.path().join("test/p/a")).unwrap();
    for i in 0..1001 {
        fs::write(root.path().join(format!("test/p/a/{i:04}")), b"data").unwrap();
    }
    store
        .put("a/snow ☃%+".as_bytes(), Bytes::from_static(b"unicode"))
        .unwrap();
    store
        .put(b"other", Bytes::from_static(b"outside prefix"))
        .unwrap();
    let first = store.list("a/", None).unwrap();
    assert_eq!(first.objects.len(), 1000);
    let second = store.list("a/", first.next.as_deref()).unwrap();
    assert!(second.next.is_none());
    assert_eq!(second.objects.len(), 2);
    let all = first
        .objects
        .into_iter()
        .chain(second.objects)
        .collect::<Vec<_>>();
    assert!(all.iter().all(|o| o.key.starts_with("a/")));
    assert!(all.iter().any(|o| o.key == "a/snow ☃%+" && o.size == 7));
    assert!(
        kv(&server.endpoint, "s3://test/p", "wrong")
            .list("a/", None)
            .is_err()
    );
    assert!(
        server
            .answered
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("continuation-token"))
    );
}

#[test]
fn incomplete_or_wrong_namespace_listings_fail() {
    for body in [
        "<Prefix>p/a/</Prefix>",
        "<Prefix>p/a/</Prefix><IsTruncated>true</IsTruncated>",
        "<Prefix>p/a/</Prefix><IsTruncated>false</IsTruncated><NextContinuationToken>x</NextContinuationToken>",
        "<Prefix>elsewhere</Prefix><IsTruncated>false</IsTruncated>",
        "<Prefix>p/a/</Prefix><IsTruncated>false</IsTruncated><Contents><Key>p/b/escape</Key><Size>1</Size></Contents>",
        "<Prefix>p/a/</Prefix><IsTruncated>false</IsTruncated><Contents><Key>p/a/key</Key><Size>-1</Size></Contents>",
        "<Prefix>p/a/</Prefix><IsTruncated>true</IsTruncated><NextContinuationToken>old</NextContinuationToken>",
    ] {
        let xml = format!(
            "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{body}</ListBucketResult>"
        );
        let (endpoint, server) = fake(vec![response("200 OK", &xml)]);
        assert!(
            kv(&endpoint, "s3://test/p", SECRET)
                .list("a/", Some("old"))
                .is_err(),
            "accepted {body}"
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }
}

/// Run `future` on a Tokio runtime, as async listings need.
fn tokio_block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// Pages that resume after a key and hold at most `max_keys`, sync and async.
#[test]
fn listing_resumes_after_a_key_in_bounded_pages() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = kv(&server.endpoint, "s3://test/p", SECRET);
    let started = SystemTime::now() - Duration::from_secs(60);
    for i in 0..8 {
        store
            .put(format!("a/{i}").as_bytes(), Bytes::from(vec![0; i]))
            .unwrap();
    }
    store
        .put("a/snow ☃%+".as_bytes(), Bytes::from_static(b"unicode"))
        .unwrap();
    store.put(b"b/0", Bytes::from_static(b"outside")).unwrap();

    // Each page sends the same options with the previous page's token.
    fn options(continuation: Option<&str>) -> ListOptions<'_> {
        ListOptions {
            continuation,
            start_after: Some("a/2"),
            max_keys: Some(2),
        }
    }
    let mut sync = Vec::<ListPage>::new();
    loop {
        let token = sync.last().and_then(|page| page.next.as_deref());
        let page = store.list_with("a/", &options(token)).unwrap();
        assert!(page.objects.len() <= 2);
        let end = page.next.is_none();
        sync.push(page);
        if end {
            break;
        }
    }
    let keys = sync
        .iter()
        .flat_map(|page| &page.objects)
        .map(|object| object.key.as_str())
        .collect::<Vec<_>>();
    assert_eq!(keys, ["a/3", "a/4", "a/5", "a/6", "a/7", "a/snow ☃%+"]);
    for object in sync.iter().flat_map(|page| &page.objects) {
        let expected = object.key.strip_prefix("a/").unwrap().parse().unwrap_or(7);
        assert_eq!(object.size, expected);
        let modified = object.last_modified.unwrap();
        assert!(modified > started && modified < SystemTime::now() + Duration::from_secs(60));
    }

    // The async listing sees the same pages.
    let asynchronous = tokio_block_on(async {
        let mut pages = Vec::<ListPage>::new();
        loop {
            let token = pages.last().and_then(|page| page.next.as_deref());
            let page = store.alist_with("a/", &options(token)).await.unwrap();
            let end = page.next.is_none();
            pages.push(page);
            if end {
                break pages;
            }
        }
    });
    let objects = |pages: &[ListPage]| {
        pages
            .iter()
            .flat_map(|page| page.objects.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(objects(&asynchronous), objects(&sync));

    // `list` still lists the whole prefix in one page, with times.
    let all = store.list("a/", None).unwrap();
    assert_eq!(all.objects.len(), 9);
    assert!(all.next.is_none());
    assert!(all.objects.iter().all(|o| o.last_modified.is_some()));
    assert_eq!(
        tokio_block_on(store.alist_with("a/", &ListOptions::default())).unwrap(),
        all
    );
}

/// Async listings send the options, retry 5xx and keep S3 error codes.
#[test]
fn async_listing_retries_and_classifies_failures() {
    let page = r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Prefix>p%2Fa%2F</Prefix><EncodingType>url</EncodingType><IsTruncated>false</IsTruncated><Contents><Key>p%2Fa%2Fx%20y</Key><LastModified>2026-12-01T12:34:56.000Z</LastModified><Size>3</Size></Contents></ListBucketResult>"#;
    let (endpoint, server) = fake(vec![
        response("503 Service Unavailable", ""),
        response("200 OK", page),
    ]);
    let options = ListOptions {
        start_after: Some("a/w"),
        max_keys: Some(10),
        ..ListOptions::default()
    };
    let store = kv(&endpoint, "s3://test/p", SECRET);
    let listed = tokio_block_on(store.alist_with("a/", &options)).unwrap();
    assert_eq!(listed.objects.len(), 1);
    assert_eq!(listed.objects[0].key, "a/x y");
    assert_eq!(listed.objects[0].size, 3);
    assert_eq!(
        listed.objects[0].last_modified,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_128_496))
    );
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 2);
    for head in heads {
        let line = head.lines().next().unwrap();
        assert!(line.starts_with("GET /test/?"), "{line}");
        for parameter in [
            "list-type=2",
            "encoding-type=url",
            "prefix=p%2Fa%2F",
            "start-after=p%2Fa%2Fw",
            "max-keys=10",
        ] {
            assert!(line.contains(parameter), "{line}");
        }
    }

    let denied = response("403 Forbidden", "<Error><Code>AccessDenied</Code></Error>");
    let (endpoint, server) = fake(vec![denied]);
    let store = kv(&endpoint, "s3://test/p", SECRET);
    let error = tokio_block_on(store.alist_with("a/", &ListOptions::default())).unwrap_err();
    assert!(
        matches!(&error, Error::Status { status: 403, code: Some(code) } if code == "AccessDenied"),
        "{error}"
    );
    assert_eq!(server.join().unwrap().len(), 1);

    let (endpoint, server) = fake(vec![String::new(); 4]);
    let store = kv(&endpoint, "s3://test/p", SECRET);
    let error = tokio_block_on(store.alist_with("a/", &ListOptions::default())).unwrap_err();
    assert!(
        matches!(
            &error,
            Error::Transport {
                operation: "ListObjectsV2",
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(server.join().unwrap().len(), 4);
}

#[test]
fn s3() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let kv = kv(&server.endpoint, "s3://test", SECRET);
    check(&kv);
    for key in S3_INVALID {
        let invalid = |error| matches!(s3_error(error), Error::Key { .. });
        assert!(invalid(kv.get(key).unwrap_err()), "{key:?}");
        assert!(invalid(kv.size(key).unwrap_err()), "{key:?}");
        for len in [0, 1] {
            assert!(invalid(kv.get_range(key, 0, len).unwrap_err()), "{key:?}");
        }
        let error = kv.put(key, Bytes::from_static(b"x")).unwrap_err();
        assert!(invalid(error), "{key:?}");
        assert!(invalid(kv.exists(key).unwrap_err()), "{key:?}");
    }
    assert!(!format!("{kv:?}").contains(SECRET));
}

#[test]
fn s3_prefix() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    check(&kv(&server.endpoint, "s3://test/p/q", SECRET));
    let file = std::fs::read(root.path().join("test/p/q/a/b")).unwrap();
    assert_eq!(file, b"two");
    let bare = kv(&server.endpoint, "s3://test", SECRET);
    assert_eq!(bare.get(b"p/q/a/b").unwrap().unwrap(), "two");
    assert_eq!(bare.get(b"a/b").unwrap(), None);
}

#[test]
fn s3_wrong_credentials() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let kv = self::kv(&server.endpoint, "s3://test", "wrong");
    let denied = |error| {
        assert_eq!(FailureKind::of(&error), Some(FailureKind::Denied));
        match s3_error(error) {
            Error::Status { status, code } => (status, code),
            error => panic!("{error}"),
        }
    };
    let expected = (403, Some("SignatureDoesNotMatch".to_owned()));
    assert_eq!(
        denied(kv.put(b"a", Bytes::from_static(b"x")).unwrap_err()),
        expected
    );
    assert_eq!(denied(kv.get(b"a").unwrap_err()), expected);
    // HEAD does not carry an S3 error body.
    assert_eq!(denied(kv.size(b"a").unwrap_err()), (403, None));
    assert_eq!(denied(kv.get_range(b"a", 0, 1).unwrap_err()), expected);
    assert_eq!(denied(kv.exists(b"a").unwrap_err()), (403, None));
    let kv = self::kv(&server.endpoint, "s3://test", SECRET);
    assert_eq!(kv.get(b"a").unwrap(), None);
}

/// A GET or conditional replacement needs one unambiguous code naming the key.
#[test]
fn object_absence_requires_no_such_key() {
    let missing = "<Error><Code>NoSuchKey</Code></Error>";
    let status = "404 Not Found";
    let cases = [
        (response(status, missing), true, Some("NoSuchKey")),
        (
            with_header(status, "x-amz-error-code: NoSuchKey", ""),
            true,
            Some("NoSuchKey"),
        ),
        (
            with_header(status, "x-amz-error-code: NoSuchKey", missing),
            true,
            Some("NoSuchKey"),
        ),
        (
            response(status, "<Error><Code>NoSuchBucket</Code></Error>"),
            false,
            Some("NoSuchBucket"),
        ),
        (
            response(status, "<Error><Code>AccessDenied</Code></Error>"),
            false,
            Some("AccessDenied"),
        ),
        (response(status, ""), false, None),
        (
            response(status, "<html><Code>NoSuchKey</Code></html>"),
            false,
            None,
        ),
        (response(status, &format!("{missing}garbage")), false, None),
        (
            response(status, &format!(" \n<?xml version=\"1.0\"?>{missing}")),
            false,
            None,
        ),
        (
            response(status, "<Error><Code>NoSuchKey</Code>"),
            false,
            None,
        ),
        (
            response(
                status,
                "<Error><Code>NoSuchKey</Code><Code>AccessDenied</Code></Error>",
            ),
            false,
            None,
        ),
        (
            response(
                status,
                "<Error><Message><Code>NoSuchKey</Code></Message></Error>",
            ),
            false,
            None,
        ),
        (
            response(
                status,
                r#"<Error xmlns="urn:unrelated"><Code>NoSuchKey</Code></Error>"#,
            ),
            false,
            None,
        ),
        (
            with_header(status, "x-amz-error-code: NoSuchBucket", missing),
            false,
            None,
        ),
        (
            with_header(status, "x-amz-error-code: NoSuchKey", "broken"),
            false,
            None,
        ),
        (
            with_header(
                status,
                "x-amz-error-code: NoSuchKey\r\nx-amz-error-code: AccessDenied",
                "",
            ),
            false,
            None,
        ),
    ];
    for (reply, absent, code) in cases {
        let (endpoint, server) = fake(vec![reply; 5]);
        let store = kv(&endpoint, "s3://test", SECRET);
        let mut out = Vec::new();
        for result in [
            store.get(b"key").map(|v| v.is_none()).map_err(s3_error),
            store
                .get_to(b"key", &mut out)
                .map(|v| v.is_none())
                .map_err(s3_error),
            store
                .get_range(b"key", 0, 1)
                .map(|v| v.is_none())
                .map_err(s3_error),
            store.read_versioned(b"key", 1).map(|v| v.is_none()),
            store
                .replace_versioned(b"key", "new".into(), "\"old\"")
                .map(|stored| !stored),
        ] {
            if absent {
                assert!(result.unwrap());
            } else {
                assert!(
                    matches!(result.unwrap_err(), Error::Status { status: 404, code: actual } if actual.as_deref() == code)
                );
            }
        }
        assert!(out.is_empty());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(
            requests[..4]
                .iter()
                .all(|request| request.starts_with("GET /test/key?"))
        );
        assert!(requests[4].starts_with("PUT /test/key?"));
    }
}

/// HEAD accepts a bare 404 as a hint, but a present code must identify the key.
#[test]
fn head_absence_hint() {
    let status = "404 Not Found";
    for (reply, expected) in [
        (response(status, ""), Ok(None)),
        (
            with_header(status, "x-amz-error-code: NoSuchKey", ""),
            Ok(None),
        ),
        (
            with_header(status, "x-amz-error-code: NoSuchBucket", ""),
            Err(Some("NoSuchBucket")),
        ),
        (with_header(status, "x-amz-error-code:", ""), Err(Some(""))),
        (with_header(status, "x-amz-error-code: é", ""), Err(None)),
        (
            with_header(
                status,
                "x-amz-error-code: NoSuchKey\r\nx-amz-error-code: AccessDenied",
                "",
            ),
            Err(None),
        ),
    ] {
        let (endpoint, server) = fake(vec![reply]);
        let result = kv(&endpoint, "s3://test", SECRET).size(b"key");
        match expected {
            Ok(size) => assert_eq!(result.unwrap(), size),
            Err(code) => assert!(
                matches!(s3_error(result.unwrap_err()), Error::Status { status: 404, code: actual } if actual.as_deref() == code)
            ),
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("HEAD /test/key?"));
    }
}

/// Refusal on a later range is an error even after part of the value was written.
#[test]
fn ranged_read_propagates_denial_after_output() {
    let first = with_header(
        "206 Partial Content",
        "Content-Range: bytes 0-1/4\r\nETag: v1",
        "ab",
    );
    let (endpoint, server) = fake(vec![first, response("403 Forbidden", "")]);
    let store = kv(&endpoint, "s3://test", SECRET).part_size(2);
    let mut out = Vec::new();
    let error = store.get_to(b"key", &mut out).unwrap_err();
    assert_eq!(FailureKind::of(&error), Some(FailureKind::Denied));
    assert_eq!(out, b"ab");
    assert_eq!(server.join().unwrap().len(), 2);
}

/// A create-only write can lose its precondition, but a contrary provider
/// error or a malformed body does not establish that a value already exists.
#[test]
fn conditional_write_checks_the_returned_code() {
    let replies = [
        "",
        "<Error><Code>PreconditionFailed</Code></Error>",
        "<Error><Code>AccessDenied</Code></Error>",
        "<Code>PreconditionFailed</Code>",
    ];
    let (endpoint, server) = fake(
        replies
            .map(|body| response("412 Precondition Failed", body))
            .into(),
    );
    let kv = kv(&endpoint, "s3://test", SECRET);
    let put = || kv.put_new(b"key", "value".into());
    assert!(!put().unwrap());
    assert!(!put().unwrap());
    assert_eq!(
        FailureKind::of(&put().unwrap_err()),
        Some(FailureKind::Denied)
    );
    assert!(matches!(
        s3_error(put().unwrap_err()),
        Error::Status {
            status: 412,
            code: None
        }
    ));
    assert_eq!(server.join().unwrap().len(), 4);
}

/// A GET whose body is cut off is retried.
#[test]
fn s3_retries_cut_off_body() {
    let cut_off = response("200 OK", "partial").replace("partial", "par");
    let (endpoint, server) = fake(vec![cut_off, response("200 OK", "partial")]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(kv.get(b"a").unwrap().unwrap(), "partial");
    assert_eq!(server.join().unwrap().len(), 2);
}

/// Exhaust retries on actual wire failures and inspect the preserved ureq error.
#[test]
fn transport_failures_through_get() {
    let cut_off = response("200 OK", "partial")
        .strip_suffix("tial")
        .unwrap()
        .to_owned();
    for (reply, kind) in [
        (String::new(), Some(FailureKind::Unavailable)),
        (cut_off, Some(FailureKind::Unavailable)),
        ("not HTTP\r\n\r\n".to_owned(), None),
    ] {
        let (endpoint, server) = fake(vec![reply; 4]);
        let error = kv(&endpoint, "s3://test", SECRET).get(b"a").unwrap_err();
        assert_eq!(FailureKind::of(&error), kind);
        match s3_error(error) {
            Error::Http {
                source: ureq::Error::Io(io),
            } if kind.is_some() => {
                assert_eq!(io.kind(), io::ErrorKind::UnexpectedEof);
            }
            Error::Http {
                source: ureq::Error::Protocol(_),
            } if kind.is_none() => {}
            error => panic!("{error:?}"),
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(
            requests
                .iter()
                .all(|request| request.starts_with("GET /test/a?"))
        );
    }
}

#[test]
fn refused_connection_is_unavailable() {
    // Keep the ephemeral port bound but never listen, including across retries.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let error = kv(&endpoint, "s3://test", SECRET).get(b"a").unwrap_err();
    assert_eq!(FailureKind::of(&error), Some(FailureKind::Unavailable));
    assert!(
        matches!(s3_error(error), Error::Http { source: ureq::Error::Io(io) }
        if io.kind() == io::ErrorKind::ConnectionRefused)
    );
}

/// A PUT is retried after 429 and 5xx, and sends its SHA-256 every time.
#[test]
fn s3_retries_put() {
    let (endpoint, server) = fake(vec![
        response("429 Too Many Requests", ""),
        response("500 Internal Server Error", ""),
        response("200 OK", ""),
    ]);
    let kv = kv(&endpoint, "s3://test", SECRET).upload_buffer_bytes(1);
    kv.put(b"a", Bytes::from_static(b"x")).unwrap();
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 3);
    // The base64 SHA-256 of `x`.
    let checksum = "x-amz-checksum-sha256: LXEWQrcmsEQBYnyp+6wy9chTD7GQPMTbAiWHF5IaSIE=";
    for head in heads {
        assert!(head.starts_with("PUT /test/a?"), "{head}");
        assert!(head.contains(checksum), "{head}");
    }
}

/// A GET gives up after four attempts, keeping the last status and S3 code.
#[test]
fn s3_stops_after_four_attempts() {
    let slow = response(
        "503 Service Unavailable",
        "<Error><Code>SlowDown</Code></Error>",
    );
    let (endpoint, server) = fake(vec![slow; 4]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    let error = kv.get(b"a").unwrap_err();
    assert_eq!(FailureKind::of(&error), Some(FailureKind::Unavailable));
    let error = s3_error(error);
    assert!(
        matches!(&error, Error::Status { status: 503, code: Some(code) } if code == "SlowDown"),
        "{error}"
    );
    assert_eq!(server.join().unwrap().len(), 4);
}

/// Both direct and shared stores expose native reads, including EOF and misses.
#[test]
fn sizes_and_ranges() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = kv(&server.endpoint, "s3://test/p/q", SECRET).into_dyn();
    assert_eq!(store.size(b"v").unwrap(), None);
    assert_eq!(block_on(store.asize(b"v")).unwrap(), None);
    assert_eq!(store.get_range(b"v", 0, 4).unwrap(), None);
    assert_eq!(block_on(store.aget_range(b"v", 0, 4)).unwrap(), None);
    assert_eq!(store.get_range(b"v", 0, 0).unwrap(), None);
    store.put(b"v", "hello world".into()).unwrap();
    assert_eq!(store.size(b"v").unwrap(), Some(11));
    assert_eq!(block_on(store.asize(b"v")).unwrap(), Some(11));
    for (start, len, expected) in [
        (0, 5, "hello"),
        (6, 5, "world"),
        (9, 10, "ld"),
        (11, 1, ""),
        (12, 1, ""),
        (0, 0, ""),
        (6, u64::MAX, "world"),
        (u64::MAX, 1, ""),
    ] {
        assert_eq!(
            store
                .get_range(b"v", start, len)
                .unwrap_or_else(|error| panic!("{start}+{len}: {error}"))
                .unwrap(),
            expected
        );
        assert_eq!(
            block_on(store.aget_range(b"v", start, len))
                .unwrap()
                .unwrap(),
            expected
        );
    }
    store.put(b"empty", Bytes::new()).unwrap();
    assert_eq!(store.get(b"empty").unwrap().unwrap(), "");
    assert_eq!(store.size(b"empty").unwrap(), Some(0));
    assert!(store.get_range(b"empty", 0, 1).unwrap().unwrap().is_empty());
}

/// HEAD reads no value body, accepts u64 sizes and retries transient failures.
#[test]
fn size_uses_head_and_checks_length() {
    let head = |headers: &str| format!("HTTP/1.1 200 OK\r\n{headers}Connection: close\r\n\r\n");
    let (endpoint, server) = fake(vec![
        response("503 Service Unavailable", ""),
        head("Content-Length: 18446744073709551615\r\n"),
        head("Content-Length: 0\r\n"),
        head(""),
    ]);
    let kv = kv(&endpoint, "s3://test/p/q", SECRET);
    assert_eq!(kv.size(b"v").unwrap(), Some(u64::MAX));
    assert_eq!(kv.size(b"v").unwrap(), Some(0));
    assert!(matches!(
        s3_error(kv.size(b"v").unwrap_err()),
        Error::MissingLength
    ));
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 4);
    assert!(
        heads
            .iter()
            .all(|head| head.starts_with("HEAD /test/p/q/v?"))
    );
}

fn partial(range: &str, body: &str) -> String {
    response("206 Partial Content", body).replace(
        "Connection: close",
        &format!("Content-Range: {range}\r\nConnection: close"),
    )
}

/// A cut-off partial body is retried with the same signed range.
#[test]
fn ranges_retry_and_sign_the_range() {
    let full = partial("bytes 2-4/7", "rti");
    let cut_off = full.strip_suffix('i').unwrap().to_owned();
    let (endpoint, server) = fake(vec![cut_off, full]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(kv.get_range(b"a", 2, 3).unwrap().unwrap(), "rti");
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 2);
    for head in heads {
        assert!(head.starts_with("GET /test/a?"), "{head}");
        assert!(head.contains("X-Amz-SignedHeaders=host%3Brange"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("range: bytes=2-4"),
            "{head}"
        );
    }
}

/// Partial responses use the requested limit, including above MAX_ERROR.
#[test]
fn ranges_obey_read_limits() {
    let large = "x".repeat(72 << 10);
    let (endpoint, server) = fake(vec![
        partial("bytes 0-73727/73728", &large),
        partial("bytes 0-3/4", "four"),
    ]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(
        kv.get_range(b"a", 0, large.len() as u64).unwrap().unwrap(),
        large
    );
    assert!(matches!(
        s3_error(kv.get_range(b"a", 0, 3).unwrap_err()),
        Error::Http { .. }
    ));
    assert_eq!(server.join().unwrap().len(), 2);
}

/// Invalid offsets, lengths and metadata must not be returned as useful data.
#[test]
fn ranges_reject_mismatched_replies() {
    let replies = vec![
        response("206 Partial Content", "ab"),
        partial("nonsense", "ab"),
        partial("bytes 0-1/10", "ab"),
        partial("bytes 2-3/3", "ab"),
        partial("bytes 2-4/10", "ab"),
        partial("bytes 2-2/10", "a"),
        partial("bytes 3-2/10", "ab"),
        partial("bytes 2-3/*", "ab"),
    ];
    let count = replies.len();
    let (endpoint, server) = fake(replies);
    let kv = kv(&endpoint, "s3://test", SECRET);
    for _ in 0..count {
        assert!(matches!(
            s3_error(kv.get_range(b"a", 2, 2).unwrap_err()),
            Error::RangeResponse
        ));
    }
    assert_eq!(server.join().unwrap().len(), count);
}

/// A whole-value response is sliced, if it fits the requested length.
#[test]
fn ranges_handle_ignored_range_headers() {
    let (endpoint, server) = fake(vec![response("200 OK", "four"); 4]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(kv.get_range(b"a", 0, 10).unwrap().unwrap(), "four");
    assert_eq!(kv.get_range(b"a", 1, 10).unwrap().unwrap(), "our");
    assert!(kv.get_range(b"a", 9, 10).unwrap().unwrap().is_empty());
    assert!(matches!(
        s3_error(kv.get_range(b"a", 0, 3).unwrap_err()),
        Error::Http { .. }
    ));
    assert_eq!(server.join().unwrap().len(), 4);
}

/// Empty ranges ask HEAD whether the key exists, after validating it.
#[test]
fn empty_ranges_use_head() {
    let (endpoint, server) = fake(vec![
        response("404 Not Found", ""),
        "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n".into(),
    ]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(kv.get_range(b"a", 0, 0).unwrap(), None);
    assert!(
        block_on(kv.aget_range(b"a", u64::MAX, 0))
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        s3_error(kv.get_range(b"../escape", 0, 0).unwrap_err()),
        Error::Key { .. }
    ));
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 2);
    assert!(heads[0].starts_with("HEAD /test/a?"));
    assert!(heads[1].starts_with("HEAD /test/a HTTP/"));
}

/// Offsets past `i64::MAX`, the largest S3 size, are clamped or asked by
/// HEAD, since servers reject them.
#[test]
fn ranges_clamp_offsets() {
    let (endpoint, server) = fake(vec![
        response("404 Not Found", ""),
        "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n".into(),
        partial("bytes 6-10/11", "world"),
    ]);
    let kv = kv(&endpoint, "s3://test", SECRET);
    assert_eq!(kv.get_range(b"a", u64::MAX, 2).unwrap(), None);
    assert!(kv.get_range(b"a", u64::MAX, 2).unwrap().unwrap().is_empty());
    assert_eq!(kv.get_range(b"a", 6, u64::MAX).unwrap().unwrap(), "world");
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 3);
    assert!(heads[0].starts_with("HEAD /test/a?"), "{}", heads[0]);
    assert!(heads[1].starts_with("HEAD /test/a?"), "{}", heads[1]);
    let range = format!("range: bytes=6-{}", i64::MAX);
    assert!(
        heads[2]
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&range)),
        "{}",
        heads[2]
    );
}

const MIB: usize = 1 << 20;

/// `len` bytes that differ from part to part.
fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Three legal multipart bodies, with a two-byte final part.
fn multipart_ascii() -> String {
    "0".repeat(5 * MIB) + &"1".repeat(5 * MIB) + "23"
}

/// The multipart uploads on the server at `root` that are in progress or
/// left behind.
fn uploads(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".upload"))
        .collect()
}

/// A reader of `ok` bytes that then fails.
struct Failing {
    ok: usize,
}

impl Read for Failing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ok == 0 {
            return Err(io::Error::other("disk"));
        }
        let len = buf.len().min(self.ok);
        buf[..len].fill(1);
        self.ok -= len;
        Ok(len)
    }
}

/// Records an unexpected read without allocating the advertised upload.
#[derive(Default)]
struct Unread {
    reads: usize,
}

impl Read for Unread {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        Err(io::Error::other("the upload must fail before reading"))
    }
}

/// Holds a reservation in a reader until the test permits its upload.
struct HeldReader {
    entered: Option<mpsc::SyncSender<()>>,
    release: mpsc::Receiver<()>,
}

impl Read for HeldReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).unwrap();
            self.release
                .recv_timeout(Duration::from_secs(10))
                .map_err(io::Error::other)?;
        }
        buffer.fill(b'x');
        Ok(buffer.len())
    }
}

/// Preflight rejects impossible requests before reading or creating uploads.
#[test]
fn upload_limits_fail_before_io() {
    const MAX_PART: u64 = 5 << 30;
    const MAX_OBJECT: u64 = MAX_PART * 10_000;
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    for (part, len, field, value, minimum, maximum) in [
        (
            5 << 20,
            MAX_OBJECT + 1,
            "object length",
            MAX_OBJECT + 1,
            0,
            MAX_OBJECT,
        ),
        (5 << 20, u64::MAX, "object length", u64::MAX, 0, MAX_OBJECT),
        (4, 5, "part size", 4, 5 << 20, MAX_PART),
        (
            MAX_PART + 1,
            1,
            "part size",
            MAX_PART + 1,
            5 << 20,
            MAX_PART,
        ),
    ] {
        // Even a regressed length check cannot allocate the huge source:
        // the separately enforced upload budget is only one byte.
        let store = kv(&server.endpoint, "s3://test", SECRET)
            .part_size(part)
            .upload_buffer_bytes(1);
        for new in [false, true] {
            let mut reader = Unread::default();
            let error = if new {
                store.put_new_from(b"v", &mut reader, len).unwrap_err()
            } else {
                store.put_from(b"v", &mut reader, len).unwrap_err()
            };
            let error = s3_error(error);
            assert!(
                matches!(error, Error::UploadLimit {
                    field: actual_field,
                    value: actual_value,
                    minimum: actual_minimum,
                    maximum: actual_maximum,
                } if (actual_field, actual_value, actual_minimum, actual_maximum)
                    == (field, value, minimum, maximum)),
                "part={part}, len={len}, new={new}: {error}"
            );
            assert_eq!(reader.reads, 0);
        }
    }
    assert!(server.answered.lock().unwrap().is_empty());
    assert!(uploads(root.path()).is_empty());
}

/// A provider-legal part must also fit this platform's Vec allocation limit.
#[test]
#[cfg(target_pointer_width = "32")]
fn upload_part_allocation_limit_precedes_io() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let len = isize::MAX as u64 + 1;
    let store = kv(&server.endpoint, "s3://test", SECRET)
        .part_size(len)
        .upload_buffer_bytes(1);
    let mut reader = Unread::default();
    let error = s3_error(store.put_from(b"v", &mut reader, len).unwrap_err());
    assert!(matches!(error, Error::UploadLimit {
        field: "part allocation", value, minimum: 0, maximum,
    } if value == len && maximum == isize::MAX as u64));
    assert_eq!(reader.reads, 0);
    assert!(server.answered.lock().unwrap().is_empty());
}

/// The planner reports native payload memory for actual workers and the tail.
#[test]
fn upload_plan_accounts_for_size_and_concurrency() {
    let store = kv("http://127.0.0.1:1", "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(2);
    for (len, part_bytes, parts, buffer_bytes, multipart) in [
        (0, 0, 1, 0, false),
        (1, 1, 1, 1, false),
        (5 << 20, 5 << 20, 1, 5 << 20, false),
        ((5 << 20) + 1, 5 << 20, 2, (5 << 20) + 1, true),
        ((10 << 20) + 1, 5 << 20, 3, 10 << 20, true),
    ] {
        let plan = store.upload_plan(len).unwrap();
        assert_eq!(plan.part_bytes, part_bytes, "len={len}");
        assert_eq!(plan.parts, parts, "len={len}");
        assert_eq!(plan.buffer_bytes, buffer_bytes, "len={len}");
        assert_eq!(plan.multipart, multipart, "len={len}");
    }
    #[cfg(target_pointer_width = "64")]
    {
        let store = store.part_size(5 << 30).upload_buffer_bytes(u64::MAX);
        assert!(!store.upload_plan(5_000_000_000).unwrap().multipart);
        assert!(store.upload_plan(5_000_000_001).unwrap().multipart);
        let largest = store.upload_plan((5_u64 << 30) * 10_000).unwrap();
        assert_eq!(largest.part_bytes, 5 << 30);
        assert_eq!(largest.parts, 10_000);
        assert_eq!(largest.buffer_bytes, 10 << 30);
        assert!(largest.multipart);
    }
}

/// Budget rejection reads no source and sends neither PUT nor multipart create.
#[test]
fn upload_buffer_rejection_precedes_io() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    for (len, concurrency, required) in [
        (4, 1, 4),
        ((5 << 20) + 1, 1, 5 << 20),
        ((5 << 20) + 1, 2, (5 << 20) + 1),
        ((10 << 20) + 1, 2, 10 << 20),
        ((5_u64 << 30) * 10_000, 1, 5 << 30),
    ] {
        if required > isize::MAX as u64 {
            // The platform allocation limit is checked before this budget.
            continue;
        }
        let available = if required == 5 << 30 { 1 } else { required - 1 };
        let store = kv(&server.endpoint, "s3://test", SECRET)
            .part_size(5 << 20)
            .concurrency(concurrency)
            .upload_buffer_bytes(available);
        for new in [false, true] {
            let mut reader = Unread::default();
            let error = if new {
                store.put_new_from(b"v", &mut reader, len).unwrap_err()
            } else {
                store.put_from(b"v", &mut reader, len).unwrap_err()
            };
            let error = s3_error(error);
            assert!(
                matches!(error, Error::UploadBuffer {
                    required: actual_required, available: actual_available,
                } if (actual_required, actual_available) == (required, available)),
                "len={len}, concurrency={concurrency}, new={new}: {error}"
            );
            assert_eq!(reader.reads, 0);
        }
    }
    // The owned-bytes API uses the same reservation path.
    let store = kv(&server.endpoint, "s3://test", SECRET).upload_buffer_bytes(0);
    for error in [
        store.put(b"v", "x".into()).unwrap_err(),
        store.put_new(b"v", "x".into()).unwrap_err(),
        block_on(store.aput(b"v", "x".into())).unwrap_err(),
        block_on(store.aput_new(b"v", "x".into())).unwrap_err(),
    ] {
        assert!(matches!(
            s3_error(error),
            Error::UploadBuffer {
                required: 1,
                available: 0
            }
        ));
    }
    assert!(server.answered.lock().unwrap().is_empty());
    assert!(uploads(root.path()).is_empty());
    // An empty object needs no payload buffer and is still an actual PUT.
    store.put_from(b"empty", &mut Unread::default(), 0).unwrap();
    assert_eq!(store.get(b"empty").unwrap().unwrap(), Bytes::new());
}

/// A huge declared source starts multipart before reading or allocating it.
/// Small parts and a small budget keep a regression from allocating gigabytes;
/// the planner test separately covers the single-PUT size boundary.
#[test]
fn huge_upload_creates_before_reading_source() {
    let denied = response("403 Forbidden", "<Error><Code>AccessDenied</Code></Error>");
    let (endpoint, server) = fake(vec![denied]);
    let store = kv(&endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(1)
        .upload_buffer_bytes(5 << 20);
    let mut reader = Unread::default();
    let error = s3_error(
        store
            .put_from(b"v", &mut reader, 5_000_000_001)
            .unwrap_err(),
    );
    assert!(
        matches!(error, Error::Status { status: 403, .. }),
        "{error}"
    );
    assert_eq!(reader.reads, 0);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("POST /test/v?"));
    assert!(requests[0].contains("&uploads="));
}

/// Concurrent calls share a store's budget and release it after completion.
#[test]
fn concurrent_uploads_share_buffer_budget() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = Arc::new(kv(&server.endpoint, "s3://test", SECRET).upload_buffer_bytes(4));
    thread::scope(|scope| {
        let (entered, observed) = mpsc::sync_channel(1);
        let (release, proceed) = mpsc::sync_channel(1);
        let first_store = Arc::clone(&store);
        let first = scope.spawn(move || {
            let mut reader = HeldReader {
                entered: Some(entered),
                release: proceed,
            };
            first_store.put_from(b"first", &mut reader, 4)
        });
        observed.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut reader = Unread::default();
        let error = s3_error(store.put_new_from(b"second", &mut reader, 1).unwrap_err());
        assert!(
            matches!(
                error,
                Error::UploadBuffer {
                    required: 1,
                    available: 0
                }
            ),
            "{error}"
        );
        assert_eq!(reader.reads, 0);
        assert!(server.answered.lock().unwrap().is_empty());
        release.send(()).unwrap();
        first.join().unwrap().unwrap();
    });
    assert!(store.put_new(b"second", "done".into()).unwrap());
    assert_eq!(store.get(b"first").unwrap().unwrap(), "xxxx");
    assert_eq!(store.get(b"second").unwrap().unwrap(), "done");
}

/// An upload retains its payload reservation until abort succeeds or fails.
#[test]
fn upload_budget_covers_abort_and_unwind() {
    for denied in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (entered, observed) = mpsc::sync_channel(1);
        let (release, proceed) = mpsc::sync_channel(1);
        let proceed = Mutex::new(proceed);
        let server = serve_with(root.path(), move |line| {
            if line.starts_with("DELETE") {
                entered.send(()).unwrap();
                proceed
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                if denied {
                    return Act::Deny;
                }
            }
            Act::Serve
        });
        let store = Arc::new(
            kv(&server.endpoint, "s3://test", SECRET)
                .part_size(5 << 20)
                .concurrency(1)
                .upload_buffer_bytes(5 << 20),
        );
        thread::scope(|scope| {
            let first_store = Arc::clone(&store);
            let first = scope.spawn(move || {
                first_store.put_from(b"failed", &mut Failing { ok: 0 }, (5 << 20) + 1)
            });
            observed.recv_timeout(Duration::from_secs(10)).unwrap();
            let error = s3_error(store.put(b"busy", "x".into()).unwrap_err());
            assert!(matches!(
                error,
                Error::UploadBuffer {
                    required: 1,
                    available: 0
                }
            ));
            release.send(()).unwrap();
            let error = first.join().unwrap().unwrap_err();
            if denied {
                assert!(matches!(s3_error(error), Error::Abort { .. }));
            } else {
                assert!(matches!(error, covalence_kv_trait::Error::Io { .. }));
            }
        });
        store.put(b"after-abort", "x".into()).unwrap();

        // Occupy the entire budget so even one leaked byte fails the retry.
        let store = kv(&server.endpoint, "s3://test", SECRET).upload_buffer_bytes(1);
        struct Panics;
        impl Read for Panics {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("source panicked");
            }
        }
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                store.put_from(b"panic", &mut Panics, 1)
            }))
            .is_err()
        );
        store.put(b"after-panic", "x".into()).unwrap();
    }
}

/// A writer that always fails.
struct Full;

impl Write for Full {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("full"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Values over the part size go up in parts and come down in ranges, whole
/// or streamed, leaving no upload behind; values up to it go in one PUT.
#[test]
fn multipart() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let kv = kv(&server.endpoint, "s3://test/p", SECRET)
        .part_size(5 << 20)
        .upload_buffer_bytes(15 << 20);
    let value = Bytes::from(data(11 * MIB + 3));
    kv.put(b"v", value.clone()).unwrap();
    assert_eq!(kv.get(b"v").unwrap().unwrap(), value);
    assert_eq!(kv.size(b"v").unwrap(), Some(value.len() as u64));
    let mut other: Vec<u8> = data(10 * MIB + 1);
    other.reverse();
    for (key, len) in [
        (&b"space +%/utf8-\xc3\xa9"[..], other.len()),
        (b"x", 5 * MIB),
        (b"e", 0),
    ] {
        // The reader has more; only `len` bytes are stored.
        kv.put_from(key, &mut &other[..], len as u64).unwrap();
        let mut out = Vec::new();
        assert_eq!(kv.get_to(key, &mut out).unwrap(), Some(len as u64));
        assert_eq!(out, other[..len]);
    }
    let mut out = Vec::new();
    assert_eq!(kv.get_to(b"missing", &mut out).unwrap(), None);
    assert!(out.is_empty());
    let error = kv.get_to(b"v", &mut Full).unwrap_err();
    assert!(
        matches!(error, covalence_kv_trait::Error::Io { .. }),
        "{error}"
    );
    assert_eq!(uploads(root.path()), Vec::<String>::new());
}

/// A changed part body must fail even when its signature and length are intact.
#[test]
fn multipart_rejects_corrupted_payload() {
    let root = tempfile::tempdir().unwrap();
    let server = serve_with(root.path(), |line| {
        if line.contains("partNumber=1&") {
            Act::Corrupt
        } else {
            Act::Serve
        }
    });
    let kv = kv(&server.endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(1);
    let error = s3_error(kv.put(b"damaged", data(5 * MIB + 1).into()).unwrap_err());
    assert!(
        matches!(&error, Error::Status { status: 400, code: Some(code) } if code == "BadDigest"),
        "{error}"
    );
    assert_eq!(kv.get(b"damaged").unwrap(), None);
    assert!(uploads(root.path()).is_empty());
}

/// A multipart upload whose reader fails or ends early is aborted, storing
/// nothing.
#[test]
fn multipart_aborts_on_failure() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let kv = kv(&server.endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .upload_buffer_bytes(15 << 20);
    let len = 11 * MIB as u64;
    let error = kv.put_from(b"v", &mut Failing { ok: 6 * MIB }, len);
    assert!(
        matches!(&error, Err(covalence_kv_trait::Error::Io { source }) if source.to_string() == "disk"),
        "{error:?}"
    );
    let short = data(7 * MIB);
    let error = kv.put_from(b"v", &mut &short[..], len);
    assert!(
        matches!(&error, Err(covalence_kv_trait::Error::Io { source }) if source.kind() == io::ErrorKind::UnexpectedEof),
        "{error:?}"
    );
    assert_eq!(kv.get(b"v").unwrap(), None);
    assert_eq!(uploads(root.path()), Vec::<String>::new());
}

/// A new value goes only under a free key, in one PUT or a multipart upload;
/// an upload that finds the key taken is aborted, leaving the value as it was.
#[test]
fn new_values_never_replace() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let kv = kv(&server.endpoint, "s3://test/p", SECRET)
        .part_size(5 << 20)
        .upload_buffer_bytes(15 << 20);
    assert!(kv.put_new(b"small", "one".into()).unwrap());
    assert!(!kv.put_new(b"small", "two".into()).unwrap());
    assert!(!block_on(kv.aput_new(b"small", "two".into())).unwrap());
    let big = data(11 * MIB);
    let len = big.len() as u64;
    assert!(kv.put_new_from(b"big", &mut &big[..], len).unwrap());
    let mut other = big.clone();
    other.reverse();
    assert!(!kv.put_new_from(b"big", &mut &other[..], len).unwrap());
    assert!(!kv.put_new_from(b"small", &mut &other[..], len).unwrap());
    assert_eq!(kv.get(b"small").unwrap().unwrap(), "one");
    assert_eq!(kv.get(b"big").unwrap().unwrap(), big);
    assert_eq!(uploads(root.path()), Vec::<String>::new());
}

/// A new value signs and sends `If-None-Match: *` with its PUT, or with the
/// request completing its upload; 412 there means the key is taken, and the
/// upload is aborted. Multipart completion may put that error inside a 200.
/// To a plain put, 412 is a failure.
#[test]
fn new_value_requests() {
    for completion_status in ["412 Precondition Failed", "200 OK"] {
        let taken = || {
            response(
                "412 Precondition Failed",
                "<Error><Code>PreconditionFailed</Code></Error>",
            )
        };
        let (endpoint, server) = fake(vec![
            taken(),
            created(),
            with_header("200 OK", "ETag: \"e1\"", ""),
            with_header("200 OK", "ETag: \"e2\"", ""),
            with_header("200 OK", "ETag: \"e3\"", ""),
            response(
                completion_status,
                "<Error><Code>PreconditionFailed</Code></Error>",
            ),
            response("204 No Content", ""),
            taken(),
        ]);
        // The fake server answers requests in turn, so send them one at a time.
        let kv = kv(&endpoint, "s3://test", SECRET)
            .part_size(5 << 20)
            .concurrency(1)
            .upload_buffer_bytes(5 << 20);
        assert!(!kv.put_new(b"a", "01".into()).unwrap());
        assert!(!kv.put_new(b"a", multipart_ascii().into()).unwrap());
        let error = s3_error(kv.put(b"a", "01".into()).unwrap_err());
        assert!(
            matches!(error, Error::Status { status: 412, .. }),
            "{error}"
        );
        let requests = server.join().unwrap();
        let methods: Vec<_> = requests
            .iter()
            .map(|request| request.split_once(' ').unwrap().0)
            .collect();
        let expected = ["PUT", "POST", "PUT", "PUT", "PUT", "POST", "DELETE", "PUT"];
        assert_eq!(methods, expected);
        for (index, request) in requests.iter().enumerate() {
            let conditional = matches!(index, 0 | 5);
            let signed = request
                .split_once(" HTTP/1.1")
                .unwrap()
                .0
                .contains("if-none-match");
            assert_eq!(
                request.contains("\r\nif-none-match: *\r\n"),
                conditional,
                "{request}"
            );
            assert_eq!(signed, conditional, "{request}");
        }
        assert!(requests[5].contains("uploadId=u1"), "{}", requests[5]);
        assert!(requests[6].contains("uploadId=u1"), "{}", requests[6]);
    }
}

/// S3 can send whitespace while completing an upload, before its XML declaration.
#[test]
fn multipart_completion_with_keepalive_whitespace() {
    let (endpoint, server) = fake(vec![
        created(),
        with_header("200 OK", "ETag: \"e1\"", ""),
        with_header("200 OK", "ETag: \"e2\"", ""),
        with_header("200 OK", "ETag: \"e3\"", ""),
        response(
            "200 OK",
            " \t\r\n<?xml version=\"1.0\"?><CompleteMultipartUploadResult/>",
        ),
    ]);
    let kv = kv(&endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(1);
    assert!(kv.put_new(b"a", multipart_ascii().into()).unwrap());
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[4].starts_with("POST /test/a?"));
    assert!(requests[4].contains("uploadId=u1"));
}

/// Embedded completion errors remain failures unless a create-only write
/// specifically lost its precondition. Failed completions still abort.
#[test]
fn multipart_completion_errors_stay_errors() {
    for (create_only, code, kind) in [
        (false, "PreconditionFailed", None),
        (true, "InternalError", Some(FailureKind::Unavailable)),
        (true, "AccessDenied", Some(FailureKind::Denied)),
    ] {
        let (endpoint, server) = fake(vec![
            created(),
            with_header("200 OK", "ETag: \"e1\"", ""),
            with_header("200 OK", "ETag: \"e2\"", ""),
            with_header("200 OK", "ETag: \"e3\"", ""),
            response(
                "200 OK",
                &format!(
                    r#"<Error xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Code>{code}</Code></Error>"#
                ),
            ),
            response("204 No Content", ""),
        ]);
        let kv = kv(&endpoint, "s3://test", SECRET)
            .part_size(5 << 20)
            .concurrency(1)
            .upload_buffer_bytes(5 << 20);
        let value = multipart_ascii();
        let error = if create_only {
            kv.put_new(b"a", value.into()).unwrap_err()
        } else {
            kv.put(b"a", value.into()).unwrap_err()
        };
        assert_eq!(FailureKind::of(&error), kind);
        let error = s3_error(error);
        assert!(
            matches!(&error, Error::Status { status: 200, code: Some(actual) } if actual == code),
            "{error}"
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(requests[5].starts_with("DELETE /test/a?"));
        assert!(requests[5].contains("uploadId=u1"));
    }
}

/// A response with `status`, `header`, closing the connection, and `body`.
fn with_header(status: &str, header: &str, body: &str) -> String {
    response(status, body).replace(
        "Connection: close",
        &format!("{header}\r\nConnection: close"),
    )
}

/// CreateMultipartUpload's reply, for upload `u1`.
fn created() -> String {
    response(
        "200 OK",
        r#"<InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><UploadId>u1</UploadId></InitiateMultipartUploadResult>"#,
    )
}

/// The hexadecimal SHA-256 of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(bytes))
}

/// Multipart parts bind their payload hash into SigV4 without requiring
/// optional composite checksums; S3 failing completion with a 200 aborts it.
#[test]
fn multipart_requests() {
    let failed = response("200 OK", "<Error><Code>InternalError</Code></Error>");
    let (endpoint, server) = fake(vec![
        created(),
        with_header("200 OK", "ETag: \"e1\"", ""),
        with_header("200 OK", "ETag: \"e2\"", ""),
        with_header("200 OK", "ETag: \"e3\"", ""),
        failed,
        response("204 No Content", ""),
    ]);
    // The fake server answers requests in turn, so send them one at a time.
    let kv = S3Kv::new(
        &endpoint,
        "us-east-1",
        location("s3://test"),
        Credentials::new_with_token(KEY, SECRET, "session-token"),
    )
    .unwrap()
    .part_size(5 << 20)
    .concurrency(1)
    .upload_buffer_bytes(5 << 20);
    let error = s3_error(kv.put(b"a", multipart_ascii().into()).unwrap_err());
    assert!(
        matches!(&error, Error::Status { status: 200, code: Some(code) } if code == "InternalError"),
        "{error}"
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(requests[0].starts_with("POST /test/a?"), "{}", requests[0]);
    assert!(requests[0].contains("&uploads="), "{}", requests[0]);
    assert!(!requests[0].contains("x-amz-checksum-algorithm"));
    let mut complete = String::from("<CompleteMultipartUpload>");
    let value = multipart_ascii();
    for (offset, part) in value.as_bytes().chunks(5 * MIB).enumerate() {
        let number = offset + 1;
        let request = &requests[number];
        assert!(request.starts_with("PUT /test/a?"), "{request}");
        assert!(
            request.contains(&format!("partNumber={number}&uploadId=u1")),
            "{request}"
        );
        let checksum = sha256(part);
        assert!(request.contains(&format!("x-amz-content-sha256: {checksum}")));
        assert!(!request.contains("x-amz-checksum-sha256"));
        assert!(request.contains("x-amz-security-token: session-token"));
        assert!(request.contains("authorization: AWS4-HMAC-SHA256"));
        assert!(
            request.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            )
        );
        assert_eq!(request.split_once("\r\n\r\n").unwrap().1.as_bytes(), part);
        complete += &format!(
            "<Part><ETag>&quot;e{number}&quot;</ETag>\
             <PartNumber>{number}</PartNumber></Part>"
        );
    }
    complete += "</CompleteMultipartUpload>";
    assert!(requests[4].starts_with("POST /test/a?"), "{}", requests[4]);
    assert!(requests[4].contains("uploadId=u1"));
    assert!(requests[4].ends_with(&complete), "{}", requests[4]);
    assert!(
        requests[5].starts_with("DELETE /test/a?"),
        "{}",
        requests[5]
    );
    assert!(requests[5].contains("uploadId=u1"));
}

/// A failed part aborts the upload, and a failed abort is reported with
/// the failure that caused it.
#[test]
fn multipart_abort_failures() {
    let denied = || response("403 Forbidden", "<Error><Code>AccessDenied</Code></Error>");
    let (endpoint, server) = fake(vec![
        created(),
        with_header("200 OK", "ETag: \"e1\"", ""),
        denied(),
        response("204 No Content", ""),
        created(),
        denied(),
        denied(),
    ]);
    // The fake server answers requests in turn, so send them one at a time.
    let kv = kv(&endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(1)
        .upload_buffer_bytes(5 << 20);
    let error = s3_error(kv.put(b"a", multipart_ascii().into()).unwrap_err());
    assert!(
        matches!(&error, Error::Status { status: 403, code: Some(code) } if code == "AccessDenied"),
        "{error}"
    );
    let error = s3_error(kv.put(b"a", multipart_ascii().into()).unwrap_err());
    let Error::Abort {
        upload_id,
        cause,
        source,
    } = error
    else {
        panic!("{error}");
    };
    assert_eq!(upload_id, "u1");
    assert!(
        matches!(*cause, Error::Status { status: 403, .. }),
        "{cause}"
    );
    assert!(
        matches!(*source, Error::Status { status: 403, .. }),
        "{source}"
    );
    let requests = server.join().unwrap();
    let methods: Vec<_> = requests
        .iter()
        .map(|request| request.split_once(' ').unwrap().0)
        .collect();
    let expected = ["POST", "PUT", "PUT", "DELETE", "POST", "PUT", "DELETE"];
    assert_eq!(methods, expected);
}

/// An ambiguous completion fails the upload. A missing bucket during abort
/// preserves both errors, whereas NoSuchUpload confirms cleanup.
#[test]
fn malformed_completion_and_missing_bucket_during_cleanup() {
    for code in ["NoSuchUpload", "NoSuchBucket"] {
        let (endpoint, server) = fake(vec![
            created(),
            with_header("200 OK", "ETag: e1", ""),
            with_header("200 OK", "ETag: e2", ""),
            response("200 OK", "<Error><Code>PreconditionFailed</Code>"),
            response(
                "404 Not Found",
                &format!("<Error><Code>{code}</Code></Error>"),
            ),
        ]);
        let store = kv(&endpoint, "s3://test", SECRET)
            .part_size(5 << 20)
            .concurrency(1);
        let error = s3_error(
            store
                .put_new(b"a", Bytes::from(vec![0; (5 << 20) + 1]))
                .unwrap_err(),
        );
        let cause = match error {
            Error::Abort { cause, source, .. } => {
                assert_eq!(code, "NoSuchBucket");
                assert!(
                    matches!(*source, Error::Status { status: 404, code: Some(ref c) } if c == code)
                );
                *cause
            }
            cause => {
                assert_eq!(code, "NoSuchUpload");
                cause
            }
        };
        assert!(matches!(
            cause,
            Error::Status {
                status: 200,
                code: None
            }
        ));
        assert_eq!(server.join().unwrap().len(), 5);
    }
}

/// A partial retry must not leak the failed attempt or a previous part
/// into the output, including across the transition to parallel reads.
#[test]
fn ranged_reads_discard_failed_attempts_and_stop_at_the_short_tail() {
    let part = |range: &str, body: &str| {
        partial(range, body).replace("Connection: close", "ETag: \"a\"\r\nConnection: close")
    };
    let first = part("bytes 0-3/14", "abcd");
    let second = part("bytes 4-7/14", "efgh");
    let third = part("bytes 8-11/14", "ijkl");
    let tail = part("bytes 12-13/14", "mn");
    let cut = part("bytes 4-7/14", "FAIL");
    let (endpoint, server) = fake(vec![
        first.clone(),
        cut.strip_suffix('L').unwrap().to_owned(),
        second.clone(),
        third.clone(),
        tail.clone(),
        first.clone(),
        second.clone(),
        third,
        tail,
        first,
        second,
    ]);
    let store = kv(&endpoint, "s3://test", SECRET)
        .part_size(4)
        .concurrency(1);
    let mut out = Vec::new();
    let serial = std::cell::Cell::new(true);
    assert_eq!(
        store
            .get_to_serial_while(b"k", &mut out, || serial.replace(false))
            .unwrap(),
        Some(14)
    );
    assert_eq!(out, b"abcdefghijklmn");
    assert_eq!(store.get(b"k").unwrap().unwrap(), out);

    // The writer accepts only a prefix of the second range.
    let mut short = [0; 6];
    let error = store.get_to(b"k", &mut &mut short[..]).unwrap_err();
    assert!(matches!(error, covalence_kv_trait::Error::Io { .. }));
    assert_eq!(&short, b"abcdef");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 11);
    for request in &requests[1..3] {
        assert!(request.to_ascii_lowercase().contains("range: bytes=4-7"));
    }
}

/// Values come down in ranges of the part size, all of one value: the same
/// size and ETag, which a value of more than one part must have.
#[test]
fn reads_are_of_one_value() {
    let part = |range: &str, body: &str, etag: &str| {
        partial(range, body).replace(
            "Connection: close",
            &format!("ETag: {etag}\r\nConnection: close"),
        )
    };
    // Return to configured concurrency after an inline range. The next
    // range must still match the ETag observed at the start.
    let (endpoint, server) = fake(vec![
        part("bytes 0-3/10", "0123", "v1"),
        part("bytes 4-7/10", "4567", "v1"),
        part("bytes 8-9/10", "89", "v2"),
    ]);
    let mut prefix = Vec::new();
    let store = kv(&endpoint, "s3://test", SECRET)
        .part_size(4)
        .concurrency(2);
    let paired = std::cell::Cell::new(true);
    assert!(matches!(
        store.get_to_serial_while(b"a", &mut prefix, || paired.replace(false)),
        Err(Error::Changed)
    ));
    assert_eq!(prefix, b"01234567");
    assert_eq!(server.join().unwrap().len(), 3);

    let (endpoint, server) = fake(vec![
        part("bytes 0-3/10", "0123", "\"a\""),
        part("bytes 4-7/10", "4567", "\"a\""),
        part("bytes 8-9/10", "89", "\"a\""),
        part("bytes 0-3/10", "0123", "\"a\""),
        part("bytes 4-7/10", "4567", "\"b\""),
        part("bytes 0-3/10", "0123", "\"a\""),
        part("bytes 4-7/11", "4567", "\"a\""),
        part("bytes 0-3/10", "0123", "\"a\""),
        response("404 Not Found", "<Error><Code>NoSuchKey</Code></Error>"),
        partial("bytes 0-3/10", "0123"),
        partial("bytes 0-3/4", "0123"),
    ]);
    // The fake server answers requests in turn, so send them one at a time.
    let kv = kv(&endpoint, "s3://test", SECRET)
        .part_size(4)
        .concurrency(1);
    assert_eq!(kv.get(b"a").unwrap().unwrap(), "0123456789");
    for _ in 0..3 {
        let mut out = Vec::new();
        let error = s3_error(kv.get_to(b"a", &mut out).unwrap_err());
        assert!(matches!(error, Error::Changed), "{error}");
    }
    // Without an ETag, a value can only be read in one part.
    let error = s3_error(kv.get(b"a").unwrap_err());
    assert!(
        matches!(error, Error::MissingField { field: "ETag" }),
        "{error}"
    );
    assert_eq!(kv.get(b"a").unwrap().unwrap(), "0123");
    let requests = server.join().unwrap();
    let ranges: Vec<_> = requests
        .iter()
        .map(|request| {
            let lower = request.to_ascii_lowercase();
            let range = lower.lines().find(|line| line.starts_with("range: "));
            range.unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        ranges[..3],
        ["range: bytes=0-3", "range: bytes=4-7", "range: bytes=8-11"]
    );
}

/// The position of the first answered request containing all of `parts`.
fn answered(server: &Server, parts: &[&str]) -> usize {
    let answered = server.answered.lock().unwrap();
    answered
        .iter()
        .position(|line| parts.iter().all(|part| line.contains(part)))
        .unwrap_or_else(|| panic!("no request with {parts:?} in {answered:#?}"))
}

/// Parts go up and ranges come down several at a time, never more than the
/// concurrency, and a slow first one still yields the value in order.
#[test]
fn parts_move_concurrently_in_order() {
    let root = tempfile::tempdir().unwrap();
    let server = serve_with(root.path(), |line| {
        if line.contains("partNumber=1&") {
            Act::After("partNumber=2&")
        } else if line.ends_with(" bytes=65536-131071") {
            Act::After("bytes=131072-")
        } else {
            Act::Serve
        }
    });
    let kv = kv(&server.endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(3);
    let value = data(36 * MIB + 7);
    kv.put_from(b"v", &mut &value[..], value.len() as u64)
        .unwrap();
    assert_eq!(uploads(root.path()), Vec::<String>::new());
    let parts = server.peak.swap(0, Ordering::SeqCst);
    assert!((2..=3).contains(&parts), "{parts} parts at once");
    assert!(answered(&server, &["partNumber=2&"]) < answered(&server, &["partNumber=1&"]));

    let kv = kv.part_size(64 << 10).concurrency(8);
    let mut out = Vec::new();
    assert_eq!(kv.get_to(b"v", &mut out).unwrap(), Some(value.len() as u64));
    assert!(out == value, "the value came down out of order");
    assert_eq!(kv.get(b"v").unwrap().unwrap(), value);
    let ranges = server.peak.load(Ordering::SeqCst);
    assert!((2..=8).contains(&ranges), "{ranges} ranges at once");
    assert!(answered(&server, &["bytes=131072-"]) < answered(&server, &["bytes=65536-"]));
}

/// A part failing while others are in flight aborts the upload once they
/// finish, leaving neither the value nor its parts behind.
#[test]
fn failed_part_aborts_after_parts_in_flight() {
    let root = tempfile::tempdir().unwrap();
    let server = serve_with(root.path(), |line| {
        if line.contains("partNumber=3&") {
            Act::Deny
        } else if line.contains("partNumber=") && !line.contains("partNumber=1&") {
            Act::After("partNumber=3&")
        } else {
            Act::Serve
        }
    });
    let kv = kv(&server.endpoint, "s3://test", SECRET)
        .part_size(5 << 20)
        .concurrency(4)
        .upload_buffer_bytes(20 << 20);
    let value = data(36 * MIB);
    let error = s3_error(
        kv.put_from(b"v", &mut &value[..], value.len() as u64)
            .unwrap_err(),
    );
    assert!(
        matches!(&error, Error::Status { status: 403, code: Some(code) } if code == "AccessDenied"),
        "{error}"
    );
    assert_eq!(kv.get(b"v").unwrap(), None);
    assert_eq!(uploads(root.path()), Vec::<String>::new());
    let answered = server.answered.lock().unwrap();
    let last_part = answered
        .iter()
        .rposition(|line| line.contains("partNumber="));
    let abort = answered.iter().position(|line| line.starts_with("DELETE"));
    assert!(abort > last_part, "{answered:#?}");
    drop(answered);
    kv.put(b"after-failure", "x".into()).unwrap();
}

#[test]
fn part_parallelism_does_not_shrink_a_shared_connection_pool() {
    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = kv(&server.endpoint, "s3://test", SECRET).concurrency(2);
    store.put(b"data", Bytes::from_static(b"value")).unwrap();
    let barrier = Barrier::new(8);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..20 {
                    barrier.wait();
                    assert_eq!(store.get(b"data").unwrap().unwrap(), "value");
                    // All responses are consumed before the next wave starts.
                    barrier.wait();
                }
            });
        }
    });
    let accepted = server.accepted.load(Ordering::Relaxed);
    assert!(
        accepted <= 8,
        "opened {accepted} connections for eight shared readers"
    );
}

#[test]
fn async_loopback_streams_and_multipart_make_progress_on_one_worker() {
    use covalence_lib_data::{ByteStream, Bytes};
    use futures_util::{StreamExt, stream};

    let root = tempfile::tempdir().unwrap();
    let server = serve(root.path());
    let store = kv(&server.endpoint, "s3://test/prefix", SECRET)
        .part_size(5 << 20)
        .concurrency(2);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let payload = Bytes::from(vec![42; (5 << 20) + 17]);
        let tasks = (0..32).map(|index| {
            let store = &store;
            let payload = payload.clone();
            async move {
                let key = format!("entry-{index}");
                let stream_key = format!("stream-{index}");
                let key = key.as_bytes();
                let stream_key = stream_key.as_bytes();
                store.aput(key, "abcdef".into()).await.unwrap();
                assert_eq!(store.aget(key).await.unwrap().unwrap(), "abcdef");
                assert_eq!(store.aget_range(key, 2, 2).await.unwrap().unwrap(), "cd");

                let stream: ByteStream<'static> = Box::pin(stream::iter([
                    Ok(payload.slice(..5 << 20)),
                    Ok(payload.slice(5 << 20..)),
                ]));
                assert!(
                    store
                        .aput_new_from(stream_key, stream, payload.len() as u64)
                        .await
                        .unwrap()
                );
                let replacement: ByteStream<'static> =
                    Box::pin(stream::once(async { Ok(Bytes::from_static(b"x")) }));
                assert!(
                    !store
                        .aput_new_from(stream_key, replacement, 1)
                        .await
                        .unwrap()
                );
                let (len, mut stream) = store.aget_stream(stream_key).await.unwrap().unwrap();
                assert_eq!(len, payload.len() as u64);
                let mut read = 0;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.unwrap();
                    assert_eq!(chunk, payload.slice(read..read + chunk.len()));
                    read += chunk.len();
                }
                assert_eq!(read, payload.len());
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(45),
            futures_util::future::join_all(tasks),
        )
        .await
        .expect("32 async S3 flows must finish on one worker");
    });
    assert!(server.peak.load(std::sync::atomic::Ordering::Relaxed) > 1);
    let requests = server.answered.lock().unwrap();
    assert!(
        requests
            .iter()
            .filter(|line| line.starts_with("POST ") && line.contains("uploadId="))
            .count()
            >= 32
    );
}

#[test]
fn async_s3_confirms_absence_before_mapping_get_errors() {
    let missing = "<Error><Code>NoSuchKey</Code></Error>";
    let cases = [
        (missing.to_owned(), true, None),
        (String::new(), false, None),
        (
            "<Error><Code>NoSuchBucket</Code></Error>".to_owned(),
            false,
            None,
        ),
        (
            "<Error><Code>AccessDenied</Code></Error>".to_owned(),
            false,
            Some(FailureKind::Denied),
        ),
        (format!("{missing}{}", " ".repeat(65536)), false, None),
        ("<Error><Code>NoSuchKey</Code>".to_owned(), false, None),
    ];
    for (body, absent, classification) in cases {
        let get = response("404 Not Found", &body);
        let head = response("404 Not Found", "");
        let (endpoint, server) = fake(vec![get.clone(), get.clone(), head, get]);
        let store = kv(&endpoint, "s3://test", SECRET);
        for result in [
            block_on(store.aget(b"k")).map(|found| found.is_none()),
            block_on(store.aget_stream(b"k")).map(|found| found.is_none()),
            block_on(store.aget_range(b"k", 0, 1)).map(|found| found.is_none()),
        ] {
            if absent {
                assert!(result.unwrap());
            } else {
                assert_eq!(FailureKind::of(&result.unwrap_err()), classification);
            }
        }
        assert_eq!(server.join().unwrap().len(), 4);
    }
}
