use std::io::{Read, Write};

#[cfg(feature = "batch")]
use covalence_cas_trait::CasExt as _;
use covalence_cas_trait::{
    AsyncGet, AsyncGetExt as _, AsyncPut, Cas, CasFuture, Error, Get, GetExt as _, Put,
};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_telemetry::{Failure, Operation, operation};

/// A store whose operations are [`covalence_lib_telemetry`] spans.
///
/// - Each call to this store is one span, such as `cas.get` or `cas.put_many`.
///   Code that reads many blocks one at a time opens as many spans.
/// - Wrap a [`crate::VerifiedCas`] to trace its callers, or its upstream to
///   trace only cache misses.
/// - Facts are checked within the span, so a corrupt block is an error there.
/// - Scopes and streams of the store below are not forwarded.
///
/// ```
/// use covalence_cas_client::{Traced, VerifiedCas};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::{Get, Put};
///
/// let store = VerifiedCas::new(Traced::new(MemoryCas::default(), "memory"));
/// let cid = store.put("hello".into())?;
/// assert_eq!(store.get(&cid)?.unwrap(), "hello");
/// # Ok::<(), covalence_cas_trait::Error>(())
/// ```
pub struct Traced<S> {
    store: S,
    name: &'static str,
}

impl<S> Traced<S> {
    /// Trace a store under this provider name.
    pub fn new(store: S, name: &'static str) -> Self {
        Self { store, name }
    }
}

/// The variant of an error, without its message.
fn failure(error: &Error) -> Failure {
    let kind = match error {
        Error::Mismatch => "mismatch",
        Error::Check { .. } => "check",
        Error::InvalidDrisl { .. } => "invalid_drisl",
        Error::Unsupported { .. } => "unsupported",
        Error::Scope { .. } => "scope",
        Error::Backend { .. } => "backend",
        Error::Io { .. } => "io",
        #[cfg(feature = "batch")]
        Error::ByteLimit => "byte_limit",
        #[allow(unreachable_patterns, reason = "another crate can enable batch")]
        _ => "other",
    };
    Failure::Error(kind.into())
}

fn len(bytes: &Bytes) -> u64 {
    bytes.len() as u64
}

fn block(span: &Operation, bytes: &Option<Bytes>) {
    span.block(bytes.as_ref().map(len));
}

fn fact(span: &Operation, fact: &Option<Fact>) {
    span.block(fact.as_ref().map(|fact| len(fact.bytes())));
}

fn size(span: &Operation, size: &Option<u64>) {
    span.block(*size);
}

fn nothing<T>(_: &Operation, _: &T) {}

fn writing(span: Operation, bytes: u64) -> Operation {
    span.bytes(bytes);
    span
}

impl<S: Get> Get for Traced<S> {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        operation!("cas.get", self.name).run(|| self.store.get_unchecked(key), block, failure)
    }

    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        operation!("cas.get", self.name).run(|| self.store.get(key), block, failure)
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        operation!("cas.get_fact", self.name).run(|| self.store.get_fact(key), fact, failure)
    }

    fn get_retained_fact(&self, key: &Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        self.store.get_retained_fact(key, max_bytes)
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        operation!("cas.size", self.name).run(|| self.store.size_unchecked(key), size, failure)
    }

    fn size(&self, key: &Cid) -> Result<Option<u64>, Error> {
        operation!("cas.size", self.name).run(|| self.store.size(key), size, failure)
    }

    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        let read = || self.store.get_range_unchecked(key, start, len);
        operation!("cas.get_range", self.name).run(read, block, failure)
    }

    fn get_range(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        let read = || self.store.get_range(key, start, len);
        operation!("cas.get_range", self.name).run(read, block, failure)
    }
}

impl<S: Put> Put for Traced<S> {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        writing(operation!("cas.put", self.name), len(&bytes)).run(
            || self.store.put(bytes),
            nothing,
            failure,
        )
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        writing(operation!("cas.put", self.name), len(fact.bytes())).run(
            || self.store.put_fact(fact),
            nothing,
            failure,
        )
    }

    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        let span = operation!("cas.put_many", self.name);
        if span.is_recording() {
            span.batch(values.len());
            span.bytes(values.iter().map(len).sum());
        }
        span.run(|| self.store.put_many(values), nothing, failure)
    }
}

impl<S: AsyncGet> AsyncGet for Traced<S> {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            let read = self.store.aget_unchecked(key);
            operation!("cas.get", self.name)
                .run_async(read, block, failure)
                .await
        })
    }

    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            let read = self.store.aget(key);
            operation!("cas.get", self.name)
                .run_async(read, block, failure)
                .await
        })
    }

    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        Box::pin(async move {
            let read = self.store.aget_fact(key);
            operation!("cas.get_fact", self.name)
                .run_async(read, fact, failure)
                .await
        })
    }

    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        Box::pin(async move {
            let read = self.store.asize_unchecked(key);
            operation!("cas.size", self.name)
                .run_async(read, size, failure)
                .await
        })
    }

    fn asize<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        Box::pin(async move {
            let read = self.store.asize(key);
            operation!("cas.size", self.name)
                .run_async(read, size, failure)
                .await
        })
    }

    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            let read = self.store.aget_range_unchecked(key, start, len);
            operation!("cas.get_range", self.name)
                .run_async(read, block, failure)
                .await
        })
    }

    fn aget_range<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            let read = self.store.aget_range(key, start, len);
            operation!("cas.get_range", self.name)
                .run_async(read, block, failure)
                .await
        })
    }
}

impl<S: AsyncPut> AsyncPut for Traced<S> {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            let span = writing(operation!("cas.put", self.name), len(&bytes));
            span.run_async(self.store.aput(bytes), nothing, failure)
                .await
        })
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            let span = writing(operation!("cas.put", self.name), len(fact.bytes()));
            span.run_async(self.store.aput_fact(fact), nothing, failure)
                .await
        })
    }
}

impl<S: Cas> Cas for Traced<S> {
    #[cfg(feature = "batch")]
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        let span = operation!("cas.get_many", self.name);
        span.batch(keys.len());
        span.run(
            || self.store.get_facts(keys, max_bytes),
            |span, facts| {
                span.blocks(
                    facts
                        .iter()
                        .map(|f| f.as_ref().map(|fact| len(fact.bytes()))),
                )
            },
            failure,
        )
    }

    fn has(&self, key: &Cid) -> Result<bool, Error> {
        operation!("cas.has", self.name).run(
            || self.store.has(key),
            |span, hit| span.hit(*hit),
            failure,
        )
    }

    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        let span = operation!("cas.missing", self.name);
        span.batch(keys.len());
        span.run(|| self.store.missing(keys), nothing, failure)
    }

    fn info(&self) -> Result<Value, Error> {
        self.store.info()
    }

    fn stats(&self) -> Result<Value, Error> {
        self.store.stats()
    }

    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        writing(operation!("cas.put_from", self.name), len).run(
            || self.store.put_from(cid, reader, len),
            nothing,
            failure,
        )
    }

    fn get_to(&self, key: &Cid, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        operation!("cas.get_to", self.name).run(|| self.store.get_to(key, writer), size, failure)
    }

    fn erase(&self, keys: &[Blake3]) -> Result<(), Error> {
        let span = operation!("cas.erase", self.name);
        span.batch(keys.len());
        span.run(|| self.store.erase(keys), nothing, failure)
    }
}
