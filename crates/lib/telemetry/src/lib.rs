#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::borrow::Cow;

#[doc(hidden)]
pub use tracing;
use tracing::{Instrument as _, Span};

/// The target of every span that [`operation!`] opens.
pub const TARGET: &str = "covalence";

/// Open the span of one operation, by name and provider.
///
/// The name is a constant, such as `"cas.get"`. The provider is a string, and
/// is only evaluated if something records the span.
#[macro_export]
macro_rules! operation {
    ($name:expr, $provider:expr) => {
        // Interest is cached across dispatchers. A scoped subscriber on
        // another thread can make info_span! evaluate fields even when
        // the current thread has no subscriber.
        if $crate::tracing::Level::INFO > $crate::tracing::level_filters::LevelFilter::current()
            || $crate::tracing::dispatcher::get_default(|d| d.is::<$crate::tracing::subscriber::NoSubscriber>())
        {
            $crate::Operation::from($crate::tracing::Span::none())
        } else {
            $crate::Operation::from($crate::tracing::info_span!(
                target: $crate::TARGET,
                $name,
                covalence.provider = $provider,
                covalence.outcome = $crate::tracing::field::Empty,
                covalence.hit = $crate::tracing::field::Empty,
                covalence.bytes = $crate::tracing::field::Empty,
                covalence.wasm.fuel = $crate::tracing::field::Empty,
                covalence.batch.count = $crate::tracing::field::Empty,
                covalence.batch.hits = $crate::tracing::field::Empty,
                covalence.batch.misses = $crate::tracing::field::Empty,
                covalence.sandbox.id = $crate::tracing::field::Empty,
                covalence.sandbox.health = $crate::tracing::field::Empty,
                covalence.image = $crate::tracing::field::Empty,
                covalence.resources.cpu = $crate::tracing::field::Empty,
                covalence.resources.memory = $crate::tracing::field::Empty,
                covalence.resources.gpu = $crate::tracing::field::Empty,
                covalence.resources.gpu_model = $crate::tracing::field::Empty,
                error.type = $crate::tracing::field::Empty,
                otel.status_code = $crate::tracing::field::Empty,
            ))
        }
    };
}

/// How an operation that returned an error ended.
pub enum Failure {
    /// It failed, with this kind of error. Never pass a message.
    Error(Cow<'static, str>),
    /// The caller gave up on it.
    Cancelled,
}

/// The span of one operation. Dropping it before it has run marks it cancelled.
pub struct Operation {
    span: Span,
    ended: bool,
}

/// Prefer [`operation!`], which declares every attribute.
impl From<Span> for Operation {
    fn from(span: Span) -> Self {
        Self { span, ended: false }
    }
}

impl Operation {
    /// Whether anything records this span. If not, skip work done only for it.
    pub fn is_recording(&self) -> bool {
        !self.span.is_disabled()
    }

    /// Run a blocking call inside the span, then describe its result.
    pub fn run<T, E>(
        self,
        call: impl FnOnce() -> Result<T, E>,
        ok: impl FnOnce(&Self, &T),
        failure: impl FnOnce(&E) -> Failure,
    ) -> Result<T, E> {
        self.run_with(|_| call(), ok, failure)
    }

    /// Run a blocking call that records measurements even when it fails.
    pub fn run_with<T, E>(
        self,
        call: impl FnOnce(&Self) -> Result<T, E>,
        ok: impl FnOnce(&Self, &T),
        failure: impl FnOnce(&E) -> Failure,
    ) -> Result<T, E> {
        let result = self.span.in_scope(|| call(&self));
        self.end(&result, ok, failure);
        result
    }

    /// Await a call inside the span, then describe its result.
    ///
    /// Dropping the future before it is done marks the span cancelled.
    pub async fn run_async<T, E>(
        self,
        call: impl Future<Output = Result<T, E>>,
        ok: impl FnOnce(&Self, &T),
        failure: impl FnOnce(&E) -> Failure,
    ) -> Result<T, E> {
        let result = call.instrument(self.span.clone()).await;
        self.end(&result, ok, failure);
        result
    }

    fn end<T, E>(
        mut self,
        result: &Result<T, E>,
        ok: impl FnOnce(&Self, &T),
        failure: impl FnOnce(&E) -> Failure,
    ) {
        self.ended = true;
        if !self.is_recording() {
            return;
        }
        match result {
            Ok(value) => {
                ok(&self, value);
                self.span.record("covalence.outcome", "ok");
            }
            Err(error) => self.fail(failure(error)),
        }
    }

    fn fail(&self, failure: Failure) {
        match failure {
            Failure::Error(kind) => {
                self.span.record("covalence.outcome", "error");
                self.span.record("error.type", &*kind);
                self.span.record("otel.status_code", "ERROR");
            }
            Failure::Cancelled => {
                self.span.record("covalence.outcome", "cancelled");
            }
        }
    }

    /// Record instruction fuel consumed by a WebAssembly invocation.
    pub fn wasm_fuel(&self, fuel: u64) {
        self.span.record("covalence.wasm.fuel", fuel);
    }

    /// Record the payload size.
    pub fn bytes(&self, bytes: u64) {
        self.span.record("covalence.bytes", bytes);
    }

    /// Record whether a read found something.
    pub fn hit(&self, hit: bool) {
        self.span.record("covalence.hit", hit);
    }

    /// Record a read of one block by its size, or `None` for a miss.
    pub fn block(&self, bytes: Option<u64>) {
        self.hit(bytes.is_some());
        if let Some(bytes) = bytes {
            self.bytes(bytes);
        }
    }

    /// Record how many blocks are asked for or written together.
    pub fn batch(&self, count: usize) {
        self.span.record("covalence.batch.count", count);
    }

    /// Record the blocks of a batch read by size, with `None` for each miss.
    pub fn blocks(&self, blocks: impl IntoIterator<Item = Option<u64>>) {
        let (mut hits, mut misses, mut bytes) = (0u64, 0u64, 0u64);
        for block in blocks {
            match block {
                Some(size) => (hits, bytes) = (hits + 1, bytes + size),
                None => misses += 1,
            }
        }
        self.span.record("covalence.batch.hits", hits);
        self.span.record("covalence.batch.misses", misses);
        self.bytes(bytes);
    }

    /// Record the sandbox that the call names.
    pub fn sandbox(&self, name: &str) {
        self.span.record("covalence.sandbox.id", name);
    }

    /// Record the health that a provider reported.
    pub fn health(&self, health: &'static str) {
        self.span.record("covalence.sandbox.health", health);
    }

    /// Record the image to launch, unless it is more than a plain reference.
    ///
    /// A URL could hold credentials.
    pub fn image(&self, image: &str) {
        if is_plain(image) {
            self.span.record("covalence.image", image);
        }
    }

    /// Record the resources a launch asks for: thousandths of a core, MiB, and
    /// the model and number of accelerators.
    pub fn resources(&self, cpu_millis: u32, memory_mib: u32, gpu: Option<(&str, u32)>) {
        let cores = f64::from(cpu_millis) / 1000.0;
        self.span.record("covalence.resources.cpu", cores);
        self.span.record("covalence.resources.memory", memory_mib);
        let (model, count) = gpu.unwrap_or_default();
        self.span.record("covalence.resources.gpu", count);
        if is_plain(model) {
            self.span.record("covalence.resources.gpu_model", model);
        }
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.fail(if std::thread::panicking() {
            Failure::Error("panic".into())
        } else {
            Failure::Cancelled
        });
    }
}

/// Whether text has the shape of an image reference: no scheme, user or spaces.
fn is_plain(text: &str) -> bool {
    let (name, digest) = match text.split_once('@') {
        Some((name, digest)) => (name, Some(digest)),
        None => (text, None),
    };
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._:/-".contains(&b);
    (1..=256).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(allowed)
        && !name.contains("//")
        && digest.is_none_or(|digest| {
            digest
                .strip_prefix("sha256:")
                .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        })
}
