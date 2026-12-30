//! What a subscriber sees of an operation.

use std::{
    future::Future,
    io,
    pin::pin,
    sync::{Arc, Mutex},
    task::{Context, Waker},
};

use covalence_lib_telemetry::{Failure, Operation, operation};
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

/// The spans that close while `call` runs, one per line, with their parents.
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
    let spans = text
        .lines()
        .map(|line| line.split_once(": covalence: close").unwrap().0);
    spans.map(|span| span.trim().to_owned()).collect()
}

fn kind(error: &&'static str) -> Failure {
    Failure::Error((*error).into())
}

fn nothing<T>(_: &Operation, _: &T) {}

#[test]
fn outcomes_and_results_are_recorded_under_the_caller() {
    let spans = closed(|| {
        let nested = || {
            operation!("cas.get", "memory").run(
                || Ok(Some(5)),
                |span, size| span.block(*size),
                kind,
            )
        };
        let _ = operation!("cas.map_get", "memory").run(nested, |span, _| span.hit(false), kind);
        let _ = operation!("cas.put", "memory").run(|| Err::<(), _>("io"), nothing, kind);
        let _ = operation!("cas.get_many", "memory").run(
            || Ok(()),
            |span, ()| span.blocks([Some(3), None, Some(4)]),
            kind,
        );
        let gave_up = |_: &()| Failure::Cancelled;
        let _ = operation!("cas.get", "memory").run(|| Err::<(), _>(()), nothing, gave_up);
    });
    assert_eq!(
        spans,
        [
            "cas.map_get{covalence.provider=\"memory\"}:cas.get{covalence.provider=\"memory\" covalence.hit=true covalence.bytes=5 covalence.outcome=\"ok\"}",
            "cas.map_get{covalence.provider=\"memory\" covalence.hit=false covalence.outcome=\"ok\"}",
            "cas.put{covalence.provider=\"memory\" covalence.outcome=\"error\" error.type=\"io\" otel.status_code=\"ERROR\"}",
            "cas.get_many{covalence.provider=\"memory\" covalence.batch.hits=2 covalence.batch.misses=1 covalence.bytes=7 covalence.outcome=\"ok\"}",
            "cas.get{covalence.provider=\"memory\" covalence.outcome=\"cancelled\"}",
        ]
    );
}

#[test]
fn a_dropped_future_is_cancelled_and_a_panic_is_an_error() {
    let spans = closed(|| {
        {
            let wait = std::future::pending::<Result<(), &str>>();
            let mut call =
                pin!(operation!("sandbox.launch", "docker").run_async(wait, nothing, kind));
            let mut context = Context::from_waker(Waker::noop());
            assert!(call.as_mut().poll(&mut context).is_pending());
        }
        let panics = || {
            operation!("cas.get", "memory").run(|| -> Result<(), _> { panic!("no") }, nothing, kind)
        };
        assert!(std::panic::catch_unwind(panics).is_err());
    });
    assert_eq!(
        spans,
        [
            "sandbox.launch{covalence.provider=\"docker\" covalence.outcome=\"cancelled\"}",
            "cas.get{covalence.provider=\"memory\" covalence.outcome=\"error\" error.type=\"panic\" otel.status_code=\"ERROR\"}",
        ]
    );
}

#[test]
fn only_plain_references_are_recorded() {
    let digest = format!("name@sha256:{}", "a".repeat(64));
    let recorded = |image: &str| {
        let spans = closed(|| operation!("sandbox.launch", "docker").image(image));
        spans[0].contains("covalence.image")
    };
    for image in ["python", "registry.test:5000/team/image:tag", &digest] {
        assert!(recorded(image), "{image}");
    }
    let long = "a".repeat(257);
    for image in [
        "",
        "https://user:secret@registry.test/image",
        "user:secret@registry.test/image",
        "--flag",
        "two words",
        "name@sha256:short",
        &long,
    ] {
        assert!(!recorded(image), "{image}");
    }
}

#[test]
fn nothing_is_evaluated_unless_a_subscriber_records_it() {
    fn never() -> &'static str {
        panic!("evaluated")
    }
    let span = operation!("cas.get", never());
    assert!(!span.is_recording());
    let result = span.run(
        || Ok::<_, ()>(1),
        |_, _| panic!("described"),
        |()| panic!("described"),
    );
    assert_eq!(result, Ok(1));
}

#[test]
fn registered_subscribers_do_not_enable_spans_on_an_unsubscribed_thread() {
    // With multiple dispatchers tracing caches their combined interest, even
    // on a thread where neither of them is installed.
    let _first = tracing::Dispatch::new(tracing_subscriber::fmt().finish());
    let _second = tracing::Dispatch::new(tracing_subscriber::fmt().finish());
    let provider = || -> &'static str { panic!("provider evaluated") };
    assert!(!operation!("wasm.run", provider()).is_recording());
}
