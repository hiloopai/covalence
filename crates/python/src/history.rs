use std::ops::Bound as RangeBound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put};
use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{self, prelude::*, types::PyBytes, wrap_pyfunction};

use crate::{PyCid, PyValue, fail, maps};

fn parts<'a>(base: &[u8], target: &'a [u8]) -> (usize, usize, &'a [u8]) {
    let prefix = base.iter().zip(target).take_while(|(a, b)| a == b).count();
    let suffix = base[prefix..]
        .iter()
        .rev()
        .zip(target[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (prefix, suffix, &target[prefix..target.len() - suffix])
}

fn apply(base: &[u8], prefix: usize, suffix: usize, middle: &[u8]) -> Option<Vec<u8>> {
    let tail = base.len().checked_sub(suffix)?;
    let head = base.get(..prefix).filter(|_| prefix <= tail)?;
    let size = prefix.checked_add(suffix)?.checked_add(middle.len())?;
    let mut output = Vec::new();
    output.try_reserve_exact(size).ok()?;
    output.extend_from_slice(head);
    output.extend_from_slice(middle);
    output.extend_from_slice(&base[tail..]);
    Some(output)
}

/// Split target bytes into an unchanged prefix, unchanged suffix and replacement.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _history_delta<'py>(
    py: Python<'py>,
    base: &[u8],
    target: &[u8],
) -> (usize, usize, Bound<'py, PyBytes>) {
    let (prefix, suffix, middle) = parts(base, target);
    (prefix, suffix, PyBytes::new(py, middle))
}

/// Apply a history delta, rejecting ranges that overlap or exceed the base.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _history_patch<'py>(
    py: Python<'py>,
    base: &[u8],
    prefix: usize,
    suffix: usize,
    middle: &[u8],
) -> PyResult<Bound<'py, PyBytes>> {
    let output = apply(base, prefix, suffix, middle)
        .ok_or_else(|| fail("invalid Wikipedia delta ranges or output size"))?;
    Ok(PyBytes::new(py, &output))
}

type Rows = Vec<(Bytes, covalence_lib_dasl::Value)>;

impl super::PyCas {
    pub(super) fn history_rows(&self, py: Python<'_>, root: &PyCid) -> PyResult<Rows> {
        let map = Map::open(self.inner.clone(), root.dasl()?);
        py.detach(|| {
            map.range((RangeBound::<&[u8]>::Unbounded, RangeBound::Unbounded))?
                .collect::<Result<Rows, _>>()
        })
        .map_err(maps::error)
    }

    pub(super) fn history_lookup(
        &self,
        py: Python<'_>,
        root: &PyCid,
        key: &[u8],
    ) -> PyResult<(Option<PyValue>, u64, u64)> {
        let meter = Arc::new(ReadMeter {
            store: self.inner.clone(),
            blocks: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        });
        let map = Map::open(meter.clone(), root.dasl()?);
        let value = py
            .detach(|| map.get(key))
            .map_err(maps::error)?
            .map(|inner| PyValue { inner });
        Ok((
            value,
            meter.blocks.load(Ordering::Relaxed),
            meter.bytes.load(Ordering::Relaxed),
        ))
    }
}

struct ReadMeter {
    store: Arc<dyn Cas>,
    blocks: AtomicU64,
    bytes: AtomicU64,
}

impl Get for ReadMeter {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.store.get_unchecked(key)
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        let fact = self.store.get_fact_unchecked(key)?;
        if let Some(fact) = &fact {
            self.blocks.fetch_add(1, Ordering::Relaxed);
            self.bytes
                .fetch_add(fact.bytes().len() as u64, Ordering::Relaxed);
        }
        Ok(fact)
    }
}

impl AsyncGet for ReadMeter {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        covalence_cas_trait::ready(self.get_unchecked(key))
    }
}

impl Put for ReadMeter {
    fn put(&self, data: Bytes) -> Result<Cid, Error> {
        self.store.put(data)
    }
}

impl AsyncPut for ReadMeter {
    fn aput(&self, data: Bytes) -> CasFuture<'_, Cid> {
        self.store.aput(data)
    }
}

impl Cas for ReadMeter {}

pub(super) fn add(module: &pyo3::Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr("_history_delta", wrap_pyfunction!(_history_delta, module)?)?;
    module.setattr("_history_patch", wrap_pyfunction!(_history_patch, module)?)
}

#[cfg(test)]
mod tests {
    use super::{apply, parts};

    #[test]
    fn patch_roundtrips_bytes() {
        for (base, target) in [
            (&b"abc"[..], &b"abc"[..]),
            (b"abc", b"ab\x00\xffc"),
            (b"abcabc", b"abc"),
            (b"abc", b"abcabc"),
            (b"left old right", b"left new right"),
            (b"old", b"new"),
            (b"", b"new"),
            (b"old", b""),
        ] {
            let (prefix, suffix, middle) = parts(base, target);
            assert_eq!(apply(base, prefix, suffix, middle).unwrap(), target);
        }
    }

    #[test]
    fn patch_rejects_overlapping_and_out_of_bounds_ranges() {
        assert!(apply(b"abc", 2, 2, b"").is_none());
        assert!(apply(b"abc", 4, 0, b"").is_none());
        assert!(apply(b"abc", 0, usize::MAX, b"").is_none());
    }
}
