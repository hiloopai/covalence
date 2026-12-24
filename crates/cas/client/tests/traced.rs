//! The spans of a traced store.
#![cfg(feature = "batch")]

use std::{
    io,
    sync::{Arc, Mutex},
};

use covalence_cas_client::{Traced, VerifiedCas, get_drisl};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasExt, CasFuture, Error, Get, GetExt, Put, PutDrisl, ready,
};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The spans that close while `call` runs, without the attributes they share.
fn closed(call: impl FnOnce()) -> Vec<String> {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_span_events(FmtSpan::CLOSE)
        .with_ansi(false)
        .without_time()
        .with_level(false)
        .finish();
    tracing::subscriber::with_default(subscriber, call);
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let text = text
        .replace("covalence.", "")
        .replace(": covalence: close", "");
    text.lines().map(|line| line.trim().to_owned()).collect()
}

/// A store that answers every read with the same bytes.
struct Corrupt;

impl Get for Corrupt {
    fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(Some("private".into()))
    }
}

impl AsyncGet for Corrupt {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Corrupt {
    fn put(&self, _: Bytes) -> Result<Cid, Error> {
        Err(Error::Backend {
            source: "private".into(),
        })
    }
}

impl AsyncPut for Corrupt {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Corrupt {}

#[test]
fn blocking_calls_have_sizes_and_hits() {
    let absent: Cid = Blake3::of(b"absent").into();
    let spans = closed(|| {
        let store = Traced::new(MemoryCas::default(), "memory");
        let key = store.put("hello".into()).unwrap();
        store.put_many(vec!["a".into(), "bc".into()]).unwrap();
        assert_eq!(store.get(&key).unwrap().unwrap(), "hello");
        assert!(store.get_fact(&absent).unwrap().is_none());
        assert_eq!(store.get_range(&key, 1, 3).unwrap().unwrap(), "ell");
        assert_eq!(store.size(&key).unwrap(), Some(5));
        assert!(!store.has(&absent).unwrap());
        assert_eq!(store.missing(&[key, absent]).unwrap(), [absent]);
        assert_eq!(store.get_facts(&[key, absent, key], 10).unwrap().len(), 3);
        assert!(store.get_facts(&[key], 1).is_err());
        assert_eq!(store.get_to(&key, &mut Vec::new()).unwrap(), Some(5));
        let from = store.put_from(Blake3::of(b"hello"), &mut &b"hello"[..], 5);
        assert_eq!(from.unwrap(), key);
        store.erase(&[Blake3::of(b"hello")]).unwrap();
        assert!(store.get(&key).unwrap().is_none());
    });
    assert_eq!(
        spans,
        [
            r#"cas.put{provider="memory" bytes=5 outcome="ok"}"#,
            r#"cas.put_many{provider="memory" batch.count=2 bytes=3 outcome="ok"}"#,
            r#"cas.get{provider="memory" hit=true bytes=5 outcome="ok"}"#,
            r#"cas.get_fact{provider="memory" hit=false outcome="ok"}"#,
            r#"cas.get_range{provider="memory" hit=true bytes=3 outcome="ok"}"#,
            r#"cas.size{provider="memory" hit=true bytes=5 outcome="ok"}"#,
            r#"cas.has{provider="memory" hit=false outcome="ok"}"#,
            r#"cas.missing{provider="memory" batch.count=2 outcome="ok"}"#,
            r#"cas.get_many{provider="memory" batch.count=3 batch.hits=2 batch.misses=1 bytes=10 outcome="ok"}"#,
            r#"cas.get_many{provider="memory" batch.count=1 outcome="error" error.type="byte_limit" otel.status_code="ERROR"}"#,
            r#"cas.get_to{provider="memory" hit=true bytes=5 outcome="ok"}"#,
            r#"cas.put_from{provider="memory" bytes=5 outcome="ok"}"#,
            r#"cas.erase{provider="memory" batch.count=1 outcome="ok"}"#,
            r#"cas.get{provider="memory" hit=false outcome="ok"}"#,
        ]
    );
}

#[test]
fn clients_above_and_awaited_calls_are_traced_too() {
    let spans = closed(|| {
        let store = VerifiedCas::new(Traced::new(MemoryCas::default(), "memory"));
        let root = store
            .put_bdasl(Value::Null.encode().unwrap().into())
            .unwrap();
        let read = get_drisl(&store, root.into(), DecodeProfile::Bdasl);
        assert_eq!(read.unwrap(), Some(Value::Null));
        pollster::block_on(async {
            let key = store.aput("hello".into()).await.unwrap();
            assert_eq!(store.aget(&key).await.unwrap().unwrap(), "hello");
            // A future that is never polled reads nothing.
            drop(Traced::new(MemoryCas::default(), "memory").aget(&key));
        });
    });
    assert_eq!(
        spans,
        [
            r#"cas.put{provider="memory" bytes=1 outcome="ok"}"#,
            r#"cas.get_fact{provider="memory" hit=true bytes=1 outcome="ok"}"#,
            r#"cas.put{provider="memory" bytes=5 outcome="ok"}"#,
            r#"cas.get_fact{provider="memory" hit=true bytes=5 outcome="ok"}"#,
        ]
    );
}

#[test]
fn errors_have_a_kind_but_no_message() {
    let spans = closed(|| {
        let store = Traced::new(Corrupt, "corrupt");
        assert!(store.put("x".into()).is_err());
        assert!(store.get_fact(&Blake3::of(b"x").into()).is_err());
    });
    assert_eq!(
        spans,
        [
            r#"cas.put{provider="corrupt" bytes=1 outcome="error" error.type="backend" otel.status_code="ERROR"}"#,
            r#"cas.get_fact{provider="corrupt" outcome="error" error.type="check" otel.status_code="ERROR"}"#,
        ]
    );
}
