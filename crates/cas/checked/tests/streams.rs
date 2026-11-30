use std::io::{self, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use covalence_cas_checked::{
    BoundedKv, CheckedStream, Error, Evidence, IrohOutboard, IrohProof, Legacy, Operation,
    Provider, Query, RangeLimits, Scope, View, spool_async,
};
use covalence_cas_kv::{Compression, KvCas};
use covalence_cas_trait::Put;
use covalence_kv_memory::MemoryKv;
use covalence_kv_trait::{Error as KvError, Kv, KvFuture, ready};
use covalence_lib_cid::range::CheckedRange;
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;
use tokio::io::AsyncWriteExt;

fn scope() -> Scope {
    Scope::new(
        "caller".into(),
        "tenant".into(),
        "snapshot".into(),
        1,
        Instant::now() + Duration::from_secs(60),
    )
}

fn view(provider: impl Provider + 'static) -> View {
    View::new(
        scope(),
        Arc::new(|_: &Scope, _: Operation, _: &Cid| Ok(())),
        Arc::new(provider),
    )
}

struct ProofStore {
    outboard: IrohOutboard,
    fact: Fact,
    response: Response,
    whole_reads: Arc<AtomicUsize>,
    proofs: AtomicUsize,
}

#[derive(Clone, Copy)]
enum Response {
    Valid,
    Unavailable,
    Miss,
    Denied,
    BadTail,
    EvictAfterOne,
    MissAfterOne,
    WrongOutboard,
}

impl Provider for ProofStore {
    fn read(&self, _: &Query<'_>) -> Result<Option<Evidence>, Error> {
        self.whole_reads.fetch_add(1, Ordering::Relaxed);
        Ok(Some(Evidence::Fact(self.fact.clone())))
    }

    fn prove(&self, query: &Query<'_>, range: Range<u64>) -> Result<Option<IrohProof>, Error> {
        match self.response {
            response @ (Response::EvictAfterOne | Response::MissAfterOne)
                if self.proofs.fetch_add(1, Ordering::Relaxed) > 0 =>
            {
                return match response {
                    Response::EvictAfterOne => Err(Error::ProofUnavailable),
                    _ => Ok(None),
                };
            }
            Response::Unavailable => return Err(Error::ProofUnavailable),
            Response::Miss => return Ok(None),
            Response::Denied => return Err(Error::Denied),
            _ => {}
        }
        let mut proof = self.outboard.prove(range, query.max_bytes())?;
        if matches!(self.response, Response::BadTail) {
            proof.bytes.truncate(proof.bytes.len() - 1);
        }
        Ok(Some(proof))
    }
}

fn checked_fixture() -> Fact<Blake3> {
    Fact::of(
        (0..50_177usize)
            .map(|offset| (offset ^ (offset >> 5) ^ (offset >> 12)) as u8)
            .collect::<Vec<u8>>()
            .into(),
    )
}

fn proof_store(fact: &Fact<Blake3>, response: Response, reads: Arc<AtomicUsize>) -> ProofStore {
    let source = if matches!(response, Response::WrongOutboard) {
        Fact::of(vec![255; fact.bytes().len()].into())
    } else {
        fact.clone()
    };
    ProofStore {
        outboard: IrohOutboard::new(source, 1024).unwrap(),
        fact: fact.clone().widen(),
        response,
        whole_reads: reads,
        proofs: AtomicUsize::new(0),
    }
}

#[test]
fn outboard_provider_refuses_stage_queries() {
    struct Redirect(IrohOutboard);

    impl Provider for Redirect {
        fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
            self.0.read(query)
        }

        fn stage(&self, query: &Query<'_>, _: Fact) -> Result<(), Error> {
            assert!(matches!(self.0.read(query), Err(Error::Denied)));
            assert!(matches!(
                Provider::prove(&self.0, query, 0..1),
                Err(Error::Denied)
            ));
            Err(Error::Unsupported)
        }
    }

    let fact = checked_fixture();
    let key = (*fact.claim()).into();
    let view = view(Redirect(IrohOutboard::new(fact.clone(), 1024).unwrap()));
    assert!(matches!(
        view.stage(
            key,
            fact.bytes().len() as u64,
            fact.bytes().as_ref(),
            fact.bytes().len()
        ),
        Err(Error::Unsupported)
    ));
}

#[test]
fn only_unavailable_proof_allows_explicit_bounded_fallback() {
    let fact = checked_fixture();
    let key = (*fact.claim()).into();
    let expected = CheckedRange::from_fact(&fact.clone().widen(), 17_011..18_117).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let limits = RangeLimits {
        proof_bytes: 16_384,
        fallback_bytes: Some(fact.bytes().len()),
    };
    for response in [
        Response::Valid,
        Response::Miss,
        Response::Denied,
        Response::BadTail,
        Response::WrongOutboard,
        Response::Unavailable,
    ] {
        let view = view(proof_store(&fact, response, reads.clone()));
        let checked = view.get_range(key, expected.interval(), limits);
        match response {
            Response::Valid
            | Response::Unavailable
            | Response::EvictAfterOne
            | Response::MissAfterOne => {
                assert_eq!(checked.unwrap().unwrap(), expected)
            }
            Response::Miss => assert!(matches!(checked, Ok(None))),
            Response::Denied => assert!(matches!(checked, Err(Error::Denied))),
            Response::BadTail | Response::WrongOutboard => {
                assert!(matches!(checked, Err(Error::Corrupt)))
            }
        }
        assert_eq!(
            reads.load(Ordering::Relaxed),
            usize::from(matches!(response, Response::Unavailable))
        );
    }
    let evicted = view(proof_store(&fact, Response::Unavailable, reads.clone()));
    assert!(matches!(
        evicted.get_range(
            key,
            0..1,
            RangeLimits {
                fallback_bytes: None,
                ..limits
            }
        ),
        Err(Error::ProofUnavailable)
    ));
    assert!(matches!(
        evicted.get_range(
            key,
            0..1,
            RangeLimits {
                fallback_bytes: Some(0),
                ..limits
            }
        ),
        Err(Error::Budget)
    ));
}

#[test]
fn verifies_order_exact_extent_and_eof_before_stream_completion() {
    let fact = checked_fixture();
    let key = (*fact.claim()).into();
    let size = fact.bytes().len() as u64;
    let view = view(proof_store(&fact, Response::Valid, Arc::default()));
    let window = NonZeroU64::new(4096).unwrap();
    let windows = NonZeroUsize::new(16).unwrap();
    let mut stream = view
        .proof_stream(key, size, window, windows, 16_384)
        .unwrap()
        .unwrap();
    let mut actual = Vec::new();
    for interval in &mut stream {
        let interval = interval.unwrap();
        assert_eq!(interval.interval().start, actual.len() as u64);
        actual.extend_from_slice(interval.bytes());
    }
    assert_eq!(stream.finish().unwrap().extent().len(), size);
    assert_eq!(actual, fact.bytes().as_ref());
    assert!(matches!(
        view.proof_stream(key, size - 1, window, windows, 16_384),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        view.proof_stream(key, size, window, NonZeroUsize::new(1).unwrap(), 16_384),
        Err(Error::Budget)
    ));

    let fact = fact.widen();
    let start = CheckedRange::from_fact(&fact, 0..25).unwrap();
    let end = CheckedRange::from_fact(&fact, 25..size).unwrap();
    let mut early = CheckedStream::new(key, [Ok(start.clone()), Ok(end.clone())].into_iter());
    assert!(early.next().unwrap().is_ok());
    assert!(early.next().unwrap().is_ok());
    assert!(matches!(early.finish(), Err(Error::Incomplete)));

    let mut gap = CheckedStream::new(key, [Ok(end.clone()), Ok(start.clone())].into_iter());
    assert!(matches!(gap.next(), Some(Err(Error::Corrupt))));
    assert!(gap.next().is_none());

    let mut transport = CheckedStream::new(
        key,
        [
            Ok(start),
            Ok(end),
            Err(io::Error::other("terminal failure").into()),
        ]
        .into_iter(),
    );
    assert!(transport.next().unwrap().is_ok());
    assert!(transport.next().unwrap().is_ok());
    assert!(matches!(transport.next(), Some(Err(Error::Io { .. }))));
    assert!(matches!(transport.finish(), Err(Error::Incomplete)));
}

#[test]
fn proof_stream_distinguishes_open_miss_from_midstream_failure() {
    let fact = checked_fixture();
    let outboard = view(IrohOutboard::new(fact.clone(), 1024).unwrap());
    let absent = Blake3::of(b"not stored").into();
    assert!(
        outboard
            .proof_stream(absent, 1, NonZeroU64::MIN, NonZeroUsize::MIN, 1024)
            .unwrap()
            .is_none()
    );

    for response in [Response::EvictAfterOne, Response::MissAfterOne] {
        let reads = Arc::new(AtomicUsize::new(0));
        let view = view(proof_store(&fact, response, reads.clone()));
        let mut stream = view
            .proof_stream(
                (*fact.claim()).into(),
                fact.bytes().len() as u64,
                NonZeroU64::new(4096).unwrap(),
                NonZeroUsize::new(16).unwrap(),
                16_384,
            )
            .unwrap()
            .unwrap();
        assert_eq!(stream.next().unwrap().unwrap().interval(), 0..4096);
        assert!(matches!(
            (response, stream.next()),
            (Response::EvictAfterOne, Some(Err(Error::ProofUnavailable)))
                | (Response::MissAfterOne, Some(Err(Error::Incomplete)))
        ));
        assert!(stream.next().is_none());
        assert!(matches!(stream.finish(), Err(Error::Incomplete)));
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn proof_stream_reauthorizes_the_buffered_first_frame() {
    let fact = checked_fixture();
    let key = (*fact.claim()).into();
    let size = fact.bytes().len() as u64;
    let revoked = Arc::new(AtomicBool::new(false));
    let policy = revoked.clone();
    let reader = View::new(
        scope(),
        Arc::new(move |_: &Scope, _: Operation, _: &Cid| {
            if policy.load(Ordering::Relaxed) {
                Err(Error::Denied)
            } else {
                Ok(())
            }
        }),
        Arc::new(IrohOutboard::new(fact, 1024).unwrap()),
    );
    let mut stream = reader
        .proof_stream(
            key,
            size,
            NonZeroU64::new(4096).unwrap(),
            NonZeroUsize::new(16).unwrap(),
            16_384,
        )
        .unwrap()
        .unwrap();
    revoked.store(true, Ordering::Relaxed);
    assert!(matches!(stream.next(), Some(Err(Error::Denied))));
    assert!(matches!(stream.finish(), Err(Error::Incomplete)));
}

#[test]
fn outboard_provider_checks_empty_and_out_of_extent_reads() {
    let limits = RangeLimits {
        proof_bytes: 16_384,
        fallback_bytes: None,
    };
    let fact = checked_fixture();
    let key = (*fact.claim()).into();
    let len = fact.bytes().len() as u64;
    let from_outboard = view(IrohOutboard::new(fact, 1024).unwrap());
    assert!(matches!(
        from_outboard.get_range(key, len..len + 1, limits),
        Err(Error::Bounds)
    ));
    assert!(
        from_outboard
            .get_range(key, len..len, limits)
            .unwrap()
            .unwrap()
            .bytes()
            .is_empty()
    );

    let empty = Fact::<Blake3>::of(Default::default());
    let key = (*empty.claim()).into();
    let mut no_frame = CheckedStream::new(key, std::iter::empty());
    assert!(no_frame.next().is_none());
    assert!(matches!(no_frame.finish(), Err(Error::Incomplete)));
    let from_outboard = view(IrohOutboard::new(empty, 0).unwrap());
    let mut stream = from_outboard
        .proof_stream(key, 0, NonZeroU64::MIN, NonZeroUsize::MIN, 0)
        .unwrap()
        .unwrap();
    assert!(stream.next().unwrap().unwrap().extent().is_empty());
    assert!(stream.next().is_none());
    assert!(stream.finish().unwrap().extent().is_empty());
}

#[derive(Default)]
struct CountedSource {
    memory: MemoryKv,
    stored: AtomicUsize,
    transferred: AtomicUsize,
}

struct CountedWriter<'a>(&'a mut dyn Write, &'a AtomicUsize);

impl Write for CountedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.0.write(bytes)?;
        self.1.fetch_add(written, Ordering::Relaxed);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Kv for CountedSource {
    fn get(&self, _: &[u8]) -> Result<Option<Bytes>, KvError> {
        panic!("attempted an unbounded read")
    }

    fn put(&self, key: &[u8], value: Bytes) -> Result<(), KvError> {
        self.memory.put(key, value)
    }

    fn put_new(&self, key: &[u8], value: Bytes) -> Result<bool, KvError> {
        let len = value.len();
        let created = self.memory.put_new(key, value)?;
        if created {
            self.stored.store(len, Ordering::Relaxed);
        }
        Ok(created)
    }

    fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
        ready(self.get(key))
    }

    fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
        ready(self.put(key, value))
    }
}

impl BoundedKv for CountedSource {
    fn get_to_bounded(
        &self,
        key: &[u8],
        writer: &mut dyn Write,
        max_bytes: u64,
    ) -> Result<Option<u64>, Error> {
        self.memory.get_to_bounded(
            key,
            &mut CountedWriter(writer, &self.transferred),
            max_bytes,
        )
    }
}

#[test]
fn compressed_legacy_store_independently_bounds_source_and_spool() {
    let fact = checked_fixture();
    let source = Arc::new(CountedSource::default());
    let compression = Compression::gzip(6);
    let store = KvCas::new(source.clone()).with_compression(compression.clone());
    let key = Put::<Blake3>::put(&store, fact.bytes().clone())
        .unwrap()
        .into();
    let encoded = source.stored.load(Ordering::Relaxed);
    let decoded = fact.bytes().len();
    assert!(encoded > 0 && encoded < decoded);
    let one_under = view(Legacy::streaming(
        source.clone(),
        compression.clone(),
        encoded as u64 - 1,
    ));
    assert!(matches!(one_under.get(key, decoded), Err(Error::Budget)));
    assert_eq!(source.transferred.load(Ordering::Relaxed), 0);

    let view = view(Legacy::streaming(
        source.clone(),
        compression,
        encoded as u64,
    ));
    assert!(
        view.get(Blake3::of(b"not stored").into(), decoded)
            .unwrap()
            .is_none()
    );
    let limits = RangeLimits {
        proof_bytes: 0,
        fallback_bytes: Some(decoded),
    };
    let range = view.get_range(key, 19..41, limits).unwrap().unwrap();
    assert_eq!(range.bytes().as_ref(), &fact.bytes()[19..41]);
    assert_eq!(range.extent().len(), decoded as u64);
    assert_eq!(source.transferred.load(Ordering::Relaxed), encoded);
    assert!(matches!(view.get(key, decoded - 1), Err(Error::Budget)));
}

#[test]
fn compressed_legacy_store_refuses_an_unbounded_source() {
    struct Unbounded;

    impl Kv for Unbounded {
        fn get(&self, _: &[u8]) -> Result<Option<Bytes>, KvError> {
            panic!("attempted access to an unbounded source")
        }

        fn put(&self, _: &[u8], _: Bytes) -> Result<(), KvError> {
            unreachable!()
        }

        fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
            ready(self.get(key))
        }

        fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
            ready(self.put(key, value))
        }
    }

    impl BoundedKv for Unbounded {}

    let view = view(Legacy::streaming(
        Arc::new(Unbounded),
        Compression::gzip(6),
        1024,
    ));
    assert!(matches!(
        view.get(Blake3::of(b"key").into(), 1024),
        Err(Error::Unsupported)
    ));
}

#[tokio::test]
async fn async_spool_checks_final_byte_and_eof_and_cancels_without_release() {
    let key = Blake3::of(b"abcd").into();
    assert_eq!(
        spool_async(key, 4, &b"abcd"[..], 4).await.unwrap().bytes(),
        "abcd"
    );
    assert!(matches!(
        spool_async(key, 4, &b"abcX"[..], 4).await,
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        spool_async(key, 4, &b"abc"[..], 4).await,
        Err(Error::Incomplete)
    ));
    assert!(matches!(
        spool_async(key, 4, &b"abcdx"[..], 4).await,
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        spool_async(key, 4, &b"abcd"[..], 3).await,
        Err(Error::Budget)
    ));

    let (reader, mut writer) = tokio::io::duplex(1);
    let task = tokio::spawn(spool_async(key, 4, reader, 4));
    writer.write_all(b"ab").await.unwrap();
    assert!(!task.is_finished());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        writer.write_all(b"c").await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}
