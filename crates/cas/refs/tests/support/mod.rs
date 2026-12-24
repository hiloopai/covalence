//! An S3 server in this process, with one bucket.
//!
//! To use another, such as MinIO, set `COVALENCE_TEST_S3_ENDPOINT`,
//! `COVALENCE_TEST_S3_ACCESS_KEY`, `COVALENCE_TEST_S3_SECRET_KEY` and
//! `COVALENCE_TEST_S3_BUCKET`, a bucket that exists. The tests write under new
//! prefixes and leave their objects there.

use std::{
    env,
    net::TcpListener,
    sync::Arc,
    thread::{self, JoinHandle},
};

use covalence_kv_s3::{Credentials, S3Kv, S3Location};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use s3s::{auth::SimpleAuth, service::S3ServiceBuilder};
use s3s_fs::FileSystem;
use tokio::sync::{Mutex, oneshot};

/// What becomes of the reply to a request that was served.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Send,
    /// The client gets a 500 instead, which it retries.
    #[allow(dead_code, reason = "each test file is a crate of its own")]
    Lose,
}

pub struct Server {
    endpoint: String,
    credentials: [String; 2],
    bucket: String,
    prefix: String,
    local: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Server {
    /// Start a server that asks `reply` about each request's method.
    pub fn start(reply: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
        let prefix = format!("refs-{:016x}", covalence_lib_rand::random::<u64>());
        let var = |name| env::var(format!("COVALENCE_TEST_S3_{name}"));
        if let (Ok(endpoint), Ok(bucket), Ok(key), Ok(secret)) = (
            var("ENDPOINT"),
            var("BUCKET"),
            var("ACCESS_KEY"),
            var("SECRET_KEY"),
        ) {
            return Self {
                endpoint,
                credentials: [key, secret],
                bucket,
                prefix,
                local: None,
            };
        }
        let credentials = ["test-key", "test-secret"].map(String::from);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("test")).unwrap();
        let mut builder = S3ServiceBuilder::new(FileSystem::new(dir.path()).unwrap());
        let [key, secret] = &credentials;
        builder.set_auth(SimpleAuth::from_single(key.as_str(), secret.as_str()));
        let service = builder.build();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = oneshot::channel();
        // The server checks a condition and writes in two steps, so requests
        // take turns to make conditional writes atomic, as they are in S3.
        let turn = Arc::new(Mutex::new(()));
        let reply = Arc::new(reply);
        let handle = move |request: hyper::Request<hyper::body::Incoming>| {
            let (service, turn, reply) = (service.clone(), turn.clone(), reply.clone());
            async move {
                let method = request.method().to_string();
                let _turn = turn.lock().await;
                let response = service.call(request.map(s3s::Body::from)).await;
                if reply(&method) == Reply::Lose {
                    let lost = hyper::Response::builder().status(500);
                    return Ok(lost.body(s3s::Body::empty()).unwrap());
                }
                response
            }
        };
        let thread = thread::spawn(move || {
            let _dir = dir;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // Dropping the runtime when `stopped` resolves cancels these tasks.
            runtime.spawn(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    socket.set_nodelay(true).unwrap();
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
        Self {
            endpoint,
            credentials,
            bucket: "test".into(),
            prefix,
            local: Some((stop, thread)),
        }
    }

    /// The objects under this server's prefix.
    pub fn store(&self) -> S3Kv {
        let location = S3Location::new(&self.bucket, &self.prefix).unwrap();
        let [key, secret] = &self.credentials;
        let credentials = Credentials::new(key.as_str(), secret.as_str());
        S3Kv::new(&self.endpoint, "us-east-1", location, credentials).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.local.take() {
            let _ = stop.send(());
            let _ = thread.join();
        }
    }
}
