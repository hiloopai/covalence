use std::{ops::Range, sync::Arc, time::Duration};

use covalence_cas_bench::CountingCas;
use covalence_cas_memory::MemoryCas;
use covalence_cas_oci_serve::{Auth, RegistryServer};
use covalence_cas_trait::Cas;
use covalence_lib_error::BoxError;
use covalence_lib_rand::{Rng, RngCore, SeedableRng, rngs::StdRng};
use covalence_oci_spec::Digest;
use ureq::{
    Agent, Body,
    http::{Request, Response},
};

pub(super) struct Fixture {
    pub(super) origin: String,
    agent: Agent,
    _runtime: tokio::runtime::Runtime,
}

impl Fixture {
    pub(super) fn start(registry: RegistryServer) -> Result<Self, BoxError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let origin = format!("http://{}", listener.local_addr()?);
        runtime.spawn(Arc::new(registry).serve(listener));
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .new_agent();
        Ok(Self {
            origin,
            agent,
            _runtime: runtime,
        })
    }

    pub(super) fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Response<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.origin));
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        self.agent.run(req.body(body).unwrap()).unwrap()
    }

    pub(super) fn upload(&self, repo: &str, bytes: &[u8], auth: &[(&str, &str)]) -> Digest {
        let digest = Digest::sha256(bytes);
        let reply = self.call(
            "POST",
            &format!("/v2/{repo}/blobs/uploads/?digest={digest}"),
            auth,
            bytes,
        );
        assert_eq!(reply.status(), 201);
        assert_eq!(reply.headers()["docker-content-digest"], digest.as_str());
        digest
    }

    pub(super) fn counted() -> Result<(Self, Arc<CountingCas>), BoxError> {
        let store = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
        let registry = RegistryServer::with_store(store.clone(), Auth::Anonymous)?;
        let fixture = Self::start(registry)?;
        store.take();
        Ok((fixture, store))
    }

    pub(super) fn check_range(&self, path: &str, bytes: &[u8], range: Range<usize>) {
        let header = format!("bytes={}-{}", range.start, range.end - 1);
        let mut reply = self.call("GET", path, &[("range", &header)], b"");
        assert_eq!(reply.status(), 206);
        let body = reply.body_mut().read_to_vec().unwrap();
        assert!(body == bytes[range.clone()], "wrong bytes for {range:?}");
    }
}

pub(super) struct Shape {
    pub(super) name: &'static str,
    pub(super) size: usize,
    pub(super) requests: usize,
    pub(super) range: Option<usize>,
}

pub(super) const RANDOM: Shape = Shape {
    name: "random",
    size: 2 << 20,
    requests: 20,
    range: Some(64 << 10),
};

pub(super) fn payload(size: usize) -> Vec<u8> {
    let mut bytes = vec![0; size];
    StdRng::seed_from_u64(42).fill_bytes(&mut bytes);
    bytes
}

pub(super) fn ranges(size: usize, len: usize, count: usize) -> impl Iterator<Item = Range<usize>> {
    let mut rng = StdRng::seed_from_u64(206);
    (0..count).map(move |_| {
        let start = rng.random_range(0..=size - len);
        start..start + len
    })
}
