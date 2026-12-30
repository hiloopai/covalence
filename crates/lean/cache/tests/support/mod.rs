use std::{
    fs,
    net::TcpListener,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use s3s::{auth::SimpleAuth, service::S3ServiceBuilder};
use s3s_fs::FileSystem;
use tokio::sync::oneshot;

/// Object traffic, excluding HTTP headers and error documents.
#[derive(Default)]
pub struct Traffic {
    pub gets: u64,
    pub heads: u64,
    pub puts: u64,
    pub downloaded: u64,
    pub uploaded: u64,
}

#[derive(Default)]
pub struct Meter {
    pub traffic: Traffic,
    pub delay: Duration,
}

fn object_bytes(headers: &hyper::HeaderMap) -> u64 {
    headers["content-length"].to_str().unwrap().parse().unwrap()
}

impl Meter {
    fn request(&mut self, request: &hyper::Request<hyper::body::Incoming>) -> Duration {
        match request.method().as_str() {
            "GET" => self.traffic.gets += 1,
            "HEAD" => self.traffic.heads += 1,
            "PUT" => {
                self.traffic.puts += 1;
                self.traffic.uploaded += object_bytes(request.headers());
            }
            _ => (),
        }
        self.delay
    }
}

pub struct Server {
    pub meter: Arc<Mutex<Meter>>,
    pub endpoint: String,
    pub writes: Arc<Mutex<Vec<String>>>,
    pub conditional_writes: Arc<Mutex<Vec<(String, u16)>>>,
    pub reads: Arc<Mutex<Vec<String>>>,
    pub deny: Arc<AtomicBool>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn new(root: &Path) -> Self {
        fs::create_dir_all(root.join("bucket")).unwrap();
        let mut builder = S3ServiceBuilder::new(FileSystem::new(root).unwrap());
        builder.set_auth(SimpleAuth::from_single("test-key", "test-secret"));
        let service = builder.build();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = oneshot::channel();
        let mut server = Self {
            endpoint,
            meter: Arc::default(),
            writes: Arc::default(),
            reads: Arc::default(),
            conditional_writes: Arc::default(),
            deny: Arc::default(),
            stop: Some(stop),
            thread: None,
        };
        let log = server.writes.clone();
        let read_log = server.reads.clone();
        let conditional_log = server.conditional_writes.clone();
        let fail = server.deny.clone();
        let metrics = server.meter.clone();
        let handle = move |request: hyper::Request<hyper::body::Incoming>| {
            let (service, log, read_log, fail, conditional_log) = (
                service.clone(),
                log.clone(),
                read_log.clone(),
                fail.clone(),
                conditional_log.clone(),
            );
            let metrics = metrics.clone();
            async move {
                let delay = metrics.lock().unwrap().request(&request);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let method = request.method().clone();
                let write = method == "PUT";
                let conditional = write
                    && request
                        .headers()
                        .get("if-none-match")
                        .is_some_and(|value| value == "*");
                let path = request.uri().path().to_owned();
                if write {
                    log.lock().unwrap().push(path.clone());
                } else if method == "GET" {
                    read_log.lock().unwrap().push(path.clone());
                }
                if write && fail.load(Ordering::SeqCst) {
                    return Ok(hyper::Response::builder()
                        .status(403)
                        .body("<Error><Code>AccessDenied</Code></Error>".to_owned().into())
                        .unwrap());
                }
                let response = service.call(request.map(s3s::Body::from)).await;
                if method == "GET"
                    && let Ok(reply) = &response
                    && reply.status().is_success()
                {
                    metrics.lock().unwrap().traffic.downloaded += object_bytes(reply.headers());
                }
                if conditional && let Ok(response) = &response {
                    conditional_log
                        .lock()
                        .unwrap()
                        .push((path, response.status().as_u16()));
                }
                response
            }
        };
        server.thread = Some(thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.spawn(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    let service = hyper::service::service_fn(handle.clone());
                    tokio::spawn(async move {
                        let _ = Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(socket), service)
                            .await;
                    });
                }
            });
            let _ = runtime.block_on(stopped);
        }));
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.thread.take().unwrap().join().unwrap();
    }
}
