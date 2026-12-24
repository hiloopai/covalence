//! Benchmark and test what an operation costs at a content-addressed store
//! (CAS) boundary.
//!
//! - [`CountingCas`] counts calls and payloads. Place it below the client or
//!   cache being tested. A batch is one call, even if the wrapped store
//!   implements it with a loop. Counts do not measure disk traffic or
//!   operations inside the wrapped store.
//! - [`Shape`] has the four workloads that benchmarks share.
//! - [`Suite`] times a case with [Criterion](criterion) and reports its
//!   counts per operation.
//!
//! A benchmark's `Cargo.toml` entry sets `harness = false` for Criterion and
//! `test = true`, so that `cargo test` runs each case once:
//!
//! ```
//! use std::sync::Arc;
//!
//! use covalence_cas_bench::{CountingCas, Shape, Suite, config, criterion::Criterion};
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::{Cas, Get, Put};
//!
//! fn reads(criterion: &mut Criterion) {
//!     let mut suite = Suite::new(criterion, "memory");
//!     for shape in Shape::ALL {
//!         let setup = || {
//!             let store = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
//!             let key = store.put(shape.payload().into()).unwrap();
//!             (store.clone(), (store, key))
//!         };
//!         suite.cold(shape.read("read"), setup, |(store, key)| {
//!             for window in shape.windows() {
//!                 let (start, len) = (window.start as u64, window.len() as u64);
//!                 store.get_range(key, start, len).unwrap().unwrap();
//!             }
//!         });
//!     }
//! }
//! # // A doctest is not a `[[bench]]` target; run the cases once, as `cargo test` does.
//! covalence_cas_bench::criterion::criterion_group! {
//!     name = benches;
//!     config = config();
//!     targets = reads
//! }
//! covalence_cas_bench::criterion::criterion_main!(benches);
//! ```
#![deny(missing_docs)]

mod shape;
mod suite;

pub use criterion;
pub use shape::Shape;
pub use suite::{Case, Suite, config};

use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;

/// Completed calls (including misses and errors) and successful payloads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Whole-block reads, including fact lookups.
    pub get: u64,
    /// Range reads, including clipped and empty ranges.
    pub get_range: u64,
    /// Batch reads via `get_facts_unchecked`.
    pub get_many: u64,
    /// Size queries.
    pub size: u64,
    /// Individual presence checks.
    pub has: u64,
    /// Batch presence checks.
    pub missing: u64,
    /// Individual writes, including facts.
    pub put: u64,
    /// Batch writes.
    pub put_many: u64,
    /// Bytes returned, counting each occurrence in a batch.
    pub bytes_read: u64,
    /// Bytes accepted, even when the store already had them.
    pub bytes_written: u64,
}

impl Counts {
    /// Total measured calls, including metadata probes.
    pub fn calls(&self) -> u64 {
        self.get
            + self.get_range
            + self.get_many
            + self.size
            + self.has
            + self.missing
            + self.put
            + self.put_many
    }
}

/// Count synchronous and asynchronous block operations on a store.
///
/// Use this for block I/O, not scope management or asynchronous streaming.
/// Those operations retain the trait defaults.
pub struct CountingCas {
    inner: Arc<dyn Cas>,
    counts: Mutex<Counts>,
}

impl CountingCas {
    /// Start with zero counts around `inner`.
    pub fn new(inner: Arc<dyn Cas>) -> Self {
        Self {
            inner,
            counts: Mutex::default(),
        }
    }

    /// Return the counts and start a fresh measurement interval.
    pub fn take(&self) -> Counts {
        std::mem::take(&mut *self.counts.lock().unwrap())
    }

    fn read<T>(
        &self,
        result: Result<Option<T>, Error>,
        len: impl FnOnce(&T) -> u64,
    ) -> Result<Option<T>, Error> {
        let mut counts = self.counts.lock().unwrap();
        counts.get += 1;
        if let Ok(Some(value)) = &result {
            counts.bytes_read += len(value);
        }
        result
    }

    fn range(&self, result: Result<Option<Bytes>, Error>) -> Result<Option<Bytes>, Error> {
        let mut counts = self.counts.lock().unwrap();
        counts.get_range += 1;
        if let Ok(Some(bytes)) = &result {
            counts.bytes_read += bytes.len() as u64;
        }
        result
    }

    fn measured_size(&self, result: Result<Option<u64>, Error>) -> Result<Option<u64>, Error> {
        self.counts.lock().unwrap().size += 1;
        result
    }

    fn write(&self, len: u64, result: Result<Cid, Error>) -> Result<Cid, Error> {
        let mut counts = self.counts.lock().unwrap();
        counts.put += 1;
        if result.is_ok() {
            counts.bytes_written += len;
        }
        result
    }
}

fn fact_len(fact: &Fact) -> u64 {
    fact.bytes().len() as u64
}

impl Get for CountingCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.read(self.inner.get_unchecked(key), |b| b.len() as u64)
    }
    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.read(self.inner.get(key), |b| b.len() as u64)
    }
    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.read(self.inner.get_fact_unchecked(key), fact_len)
    }
    fn get_retained_fact(&self, key: &Cid, limit: usize) -> Result<Option<Fact>, Error> {
        self.read(self.inner.get_retained_fact(key, limit), fact_len)
    }
    fn get_range(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.range(self.inner.get_range(key, start, len))
    }
    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.range(self.inner.get_range_unchecked(key, start, len))
    }
    fn size(&self, key: &Cid) -> Result<Option<u64>, Error> {
        self.measured_size(self.inner.size(key))
    }
    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        self.measured_size(self.inner.size_unchecked(key))
    }
}

impl AsyncGet for CountingCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move { self.read(self.inner.aget_unchecked(key).await, |b| b.len() as u64) })
    }
    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move { self.read(self.inner.aget(key).await, |b| b.len() as u64) })
    }
    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        Box::pin(async move { self.read(self.inner.aget_fact_unchecked(key).await, fact_len) })
    }
    fn aget_range<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move { self.range(self.inner.aget_range(key, start, len).await) })
    }
    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move { self.range(self.inner.aget_range_unchecked(key, start, len).await) })
    }
    fn asize<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        Box::pin(async move { self.measured_size(self.inner.asize(key).await) })
    }
    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        Box::pin(async move { self.measured_size(self.inner.asize_unchecked(key).await) })
    }
}

impl Put for CountingCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.write(bytes.len() as u64, self.inner.put(bytes))
    }
    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        self.write(fact_len(&fact), self.inner.put_fact(fact))
    }
    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        let len: u64 = values.iter().map(|b| b.len() as u64).sum();
        let result = self.inner.put_many(values);
        let mut counts = self.counts.lock().unwrap();
        counts.put_many += 1;
        if result.is_ok() {
            counts.bytes_written += len;
        }
        result
    }
}

impl AsyncPut for CountingCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move { self.write(bytes.len() as u64, self.inner.aput(bytes).await) })
    }
    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        Box::pin(async move { self.write(fact_len(&fact), self.inner.aput_fact(fact).await) })
    }
}

impl Cas for CountingCas {
    fn get_facts_unchecked(&self, keys: &[Cid], limit: u64) -> Result<Vec<Option<Fact>>, Error> {
        let result = self.inner.get_facts_unchecked(keys, limit);
        let mut counts = self.counts.lock().unwrap();
        counts.get_many += 1;
        if let Ok(facts) = &result {
            counts.bytes_read += facts.iter().flatten().map(fact_len).sum::<u64>();
        }
        result
    }
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        let result = self.inner.has(key);
        self.counts.lock().unwrap().has += 1;
        result
    }
    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        let result = self.inner.missing(keys);
        self.counts.lock().unwrap().missing += 1;
        result
    }
    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        self.write(len, self.inner.put_from(cid, reader, len))
    }
    fn get_to(&self, key: &Cid, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        self.read(self.inner.get_to(key, writer), |n| *n)
    }
}
