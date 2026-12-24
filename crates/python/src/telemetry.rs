//! Export Covalence's `tracing` spans through a Python OpenTelemetry tracer.
//!
//! The extension holds its own copy of `tracing`, so [`Bridge`] is the only
//! subscriber in it. Until Python asks for spans, and again once it has turned
//! them off, `tracing` skips every span after reading one atomic.
//!
//! No Python code runs while a lock is held: it could need the same lock.

use std::{
    cell::Cell,
    collections::HashMap,
    fmt::Debug,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use covalence_lib_python::pyo3::{
    BoundObject,
    exceptions::{PyException, PyRuntimeError},
    prelude::*,
    types::PyDict,
};
use covalence_lib_telemetry::{
    Failure, Operation, TARGET,
    tracing::{
        self, Event, Metadata, Subscriber, callsite,
        field::{Field, Visit},
        level_filters::LevelFilter,
        span,
        subscriber::Interest,
    },
};

/// The Python functions that make a span and set it as the current one.
struct Tracer {
    start_span: Py<PyAny>,
    set_span_in_context: Py<PyAny>,
    attach: Py<PyAny>,
    detach: Py<PyAny>,
    error: Py<PyAny>,
}

impl Tracer {
    fn new(tracer: &Bound<'_, PyAny>) -> PyResult<Self> {
        let trace = tracer.py().import("opentelemetry.trace")?;
        let context = tracer.py().import("opentelemetry.context")?;
        Ok(Self {
            start_span: tracer.getattr("start_span")?.unbind(),
            set_span_in_context: trace.getattr("set_span_in_context")?.unbind(),
            attach: context.getattr("attach")?.unbind(),
            detach: context.getattr("detach")?.unbind(),
            error: trace.getattr("StatusCode")?.getattr("ERROR")?.unbind(),
        })
    }
}

/// A span that has not ended, with the tracer that started it.
struct Open {
    tracer: Arc<Tracer>,
    span: Py<PyAny>,
    context: Py<PyAny>,
    /// Set when the span ends, in one call.
    attributes: Attributes,
    /// How to make the previous span current again, for each entry.
    entered: Vec<Py<PyAny>>,
    handles: usize,
}

static TRACER: Mutex<Option<Arc<Tracer>>> = Mutex::new(None);
static OPEN: Mutex<Option<HashMap<u64, Open>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Use an open span, unless its tracer failed to start it.
fn open<T>(id: &span::Id, use_span: impl FnOnce(&mut Open) -> T) -> Option<T> {
    lock(&OPEN).as_mut()?.get_mut(&id.into_u64()).map(use_span)
}

thread_local! {
    /// An exception that interrupted the bridge, for [`interrupted`] to raise.
    static INTERRUPT: Cell<Option<PyErr>> = const { Cell::new(None) };
}

/// Call the tracer. Its failures are reported, but never fail an operation.
///
/// Python runs signal handlers when it next runs code, which after a long
/// native call is here. What they raise, such as KeyboardInterrupt, belongs to
/// the caller of the operation.
fn python<T>(call: impl FnOnce(Python<'_>) -> PyResult<T>) -> Option<T> {
    Python::try_attach(|py| {
        if let Err(signal) = py.check_signals() {
            INTERRUPT.set(Some(signal));
        }
        call(py)
            .map_err(|error| {
                if error.is_instance_of::<PyException>(py) {
                    error.write_unraisable(py, None);
                } else {
                    INTERRUPT.set(Some(error));
                }
            })
            .ok()
    })?
}

/// Raise what interrupted the bridge during an operation, if anything.
pub(crate) fn interrupted<T>(result: PyResult<T>) -> PyResult<T> {
    INTERRUPT.take().map_or(result, Err)
}

#[derive(Default)]
struct Attributes(Vec<(&'static str, Attribute)>);

enum Attribute {
    Bool(bool),
    Count(u64),
    Number(f64),
    Text(String),
}

impl Attributes {
    fn dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        for (name, value) in &self.0 {
            let value = match value {
                Attribute::Bool(value) => value.into_pyobject(py)?.into_any().into_bound(),
                Attribute::Count(value) => value.into_pyobject(py)?.into_any(),
                Attribute::Number(value) => value.into_pyobject(py)?.into_any(),
                Attribute::Text(value) => value.into_pyobject(py)?.into_any(),
            };
            dict.set_item(name, value)?;
        }
        Ok(dict)
    }
}

impl Visit for Attributes {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.push((field.name(), Attribute::Bool(value)));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.push((field.name(), Attribute::Count(value)));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.push((field.name(), Attribute::Number(value)));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push((field.name(), Attribute::Text(value.into())));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let text = Attribute::Text(format!("{value:?}"));
        self.0.push((field.name(), text));
    }
}

/// Sends the spans of [`TARGET`] to the tracer, and no other crate's.
struct Bridge;

impl Subscriber for Bridge {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.enabled(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span() && metadata.target() == TARGET && lock(&TRACER).is_some()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(if lock(&TRACER).is_some() {
            LevelFilter::INFO
        } else {
            LevelFilter::OFF
        })
    }

    /// The parent is the span that is current in Python on this thread.
    fn new_span(&self, new: &span::Attributes<'_>) -> span::Id {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut attributes = Attributes::default();
        new.record(&mut attributes);
        python(|py| {
            let Some(tracer) = lock(&TRACER).clone() else {
                return Ok(());
            };
            let options = PyDict::new(py);
            options.set_item("attributes", attributes.dict(py)?)?;
            let name = (new.metadata().name(),);
            let span = tracer.start_span.bind(py).call(name, Some(&options))?;
            let context = tracer.set_span_in_context.call1(py, (&span,))?;
            let span = Open {
                tracer,
                span: span.unbind(),
                context,
                attributes: Attributes::default(),
                entered: Vec::new(),
                handles: 1,
            };
            lock(&OPEN).get_or_insert_default().insert(id, span);
            Ok(())
        });
        span::Id::from_u64(id)
    }

    fn record(&self, id: &span::Id, values: &span::Record<'_>) {
        open(id, |span| values.record(&mut span.attributes));
    }

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, id: &span::Id) {
        python(|py| {
            let span = open(id, |span| (span.tracer.clone(), span.context.clone_ref(py)));
            if let Some((tracer, context)) = span {
                let token = tracer.attach.call1(py, (context,))?;
                open(id, |span| span.entered.push(token));
            }
            Ok(())
        });
    }

    fn exit(&self, id: &span::Id) {
        python(|py| {
            let token = open(id, |span| Some((span.tracer.clone(), span.entered.pop()?)));
            if let Some((tracer, token)) = token.flatten() {
                tracer.detach.call1(py, (token,))?;
            }
            Ok(())
        });
    }

    fn clone_span(&self, id: &span::Id) -> span::Id {
        open(id, |span| span.handles += 1);
        id.clone()
    }

    fn try_close(&self, id: span::Id) -> bool {
        let last = open(&id, |span| {
            span.handles -= 1;
            span.handles == 0
        });
        if last != Some(true) {
            return false;
        }
        python(|py| {
            let closed = lock(&OPEN)
                .as_mut()
                .and_then(|all| all.remove(&id.into_u64()));
            let Some(Open {
                tracer,
                span,
                mut attributes,
                ..
            }) = closed
            else {
                return Ok(());
            };
            let given = attributes.0.len();
            attributes.0.retain(|(name, _)| *name != "otel.status_code");
            let span = span.bind(py);
            let described = attributes
                .dict(py)
                .and_then(|attributes| span.call_method1("set_attributes", (attributes,)));
            // Only failures set a status.
            let described = described.and_then(|_| {
                if attributes.0.len() < given {
                    span.call_method1("set_status", (&tracer.error,))?;
                }
                Ok(())
            });
            span.call_method0("end")?;
            described
        });
        true
    }
}

/// Run an operation in its span, naming errors by their Python class.
pub(crate) fn run<T>(
    py: Python<'_>,
    span: Operation,
    call: impl FnOnce() -> PyResult<T>,
    ok: impl FnOnce(&Operation, &T),
) -> PyResult<T> {
    if !span.is_recording() {
        return call();
    }
    interrupted(span.run(call, ok, |error| failure(py, error)))
}

fn failure(py: Python<'_>, error: &PyErr) -> Failure {
    let cancelled = py
        .import("asyncio")
        .and_then(|asyncio| asyncio.getattr("CancelledError"));
    if cancelled.is_ok_and(|class| error.matches(py, class).unwrap_or(false)) {
        return Failure::Cancelled;
    }
    let class = error.get_type(py).name();
    Failure::Error(class.map_or("exception".into(), |name| name.to_string().into()))
}

/// The class of a client, in lowercase.
pub(crate) fn provider(client: &Bound<'_, PyAny>) -> String {
    let class = client.get_type().name();
    class.map_or("unknown".into(), |name| name.to_string().to_lowercase())
}

/// Turn the export on with this tracer, or off without one.
fn set(tracer: Option<Tracer>) -> PyResult<()> {
    static INSTALLED: Mutex<bool> = Mutex::new(false);
    let mut installed = lock(&INSTALLED);
    let previous = std::mem::replace(&mut *lock(&TRACER), tracer.map(Arc::new));
    if *installed {
        callsite::rebuild_interest_cache();
    } else if lock(&TRACER).is_some() {
        tracing::subscriber::set_global_default(Bridge)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        *installed = true;
    }
    drop(installed);
    // Freeing a Python object can run Python code.
    drop(previous);
    Ok(())
}

/// Record a span for each store and sandbox call with OpenTelemetry.
///
/// Spans go to `tracer`, or else to the "covalence" tracer of the global
/// provider, which logfire.configure() sets too. Each one is a child of the
/// caller's current span. The README lists the spans and their attributes.
///
/// This applies to the whole process. Calling it again replaces the tracer and
/// never duplicates a span. It needs the opentelemetry-api package, and raises
/// ImportError without it.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (*, tracer = None))]
fn instrument_telemetry(py: Python<'_>, tracer: Option<Bound<'_, PyAny>>) -> PyResult<()> {
    let tracer = match tracer {
        Some(tracer) => tracer,
        None => {
            let version = py.import("covalence")?.getattr("__version__")?;
            py.import("opentelemetry.trace")?
                .call_method1("get_tracer", ("covalence", version))?
        }
    };
    set(Some(Tracer::new(&tracer)?))
}

/// Stop recording spans, for example between tests.
///
/// Spans that are open still end. Does nothing if nothing is recorded.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn uninstrument_telemetry() -> PyResult<()> {
    set(None)
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    for function in [
        wrap_pyfunction!(instrument_telemetry, m)?,
        wrap_pyfunction!(uninstrument_telemetry, m)?,
    ] {
        function.setattr("__module__", "covalence")?;
        m.add_function(function)?;
    }
    Ok(())
}
