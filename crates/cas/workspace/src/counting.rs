//! A store wrapper that counts blocks and bytes, for measurements.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put};
use covalence_lib_cid::{Blake3, Cid, Codec, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

/// Reads and writes of one kind of block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    /// Blocks read.
    pub reads: u64,
    /// Bytes read.
    pub read_bytes: u64,
    /// Blocks written, including blocks the store already had.
    pub writes: u64,
    /// Bytes written.
    pub write_bytes: u64,
}

/// What a [`CountingCas`] has seen, by kind of block.
///
/// Raw blocks are file payload. DRISL records are keyed by their `$type`,
/// such as `vc.cov.prolly.leaf` and `vc.cov.prolly.branch` for directory
/// and change-map nodes, `vc.cov.fs.x1.file` for file index nodes and
/// `vc.cov.fs.x1.delta` for delta records. A written block counts as a
/// record when its bytes decode as a DRISL map with a `$type`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Raw blocks: file chunks and single-block files.
    pub payload: Tally,
    /// DRISL records by `$type`; `?` for a record without one.
    pub records: BTreeMap<String, Tally>,
}

impl Counts {
    /// Directory nodes read: Prolly leaves and branches.
    pub fn directory_nodes_read(&self) -> u64 {
        self.prolly().reads
    }

    /// Directory nodes written: Prolly leaves and branches.
    pub fn directory_nodes_written(&self) -> u64 {
        self.prolly().writes
    }

    /// Reads and writes of every Prolly node, directories and change maps.
    fn prolly(&self) -> Tally {
        let mut total = Tally::default();
        for (kind, tally) in &self.records {
            if kind.starts_with("vc.cov.prolly.") {
                total.reads += tally.reads;
                total.read_bytes += tally.read_bytes;
                total.writes += tally.writes;
                total.write_bytes += tally.write_bytes;
            }
        }
        total
    }
}

/// A store that forwards to another and counts what passes through.
pub struct CountingCas {
    inner: Arc<dyn Cas>,
    counts: Mutex<Counts>,
}

impl CountingCas {
    /// Count what passes to and from `inner`.
    pub fn new(inner: Arc<dyn Cas>) -> Self {
        CountingCas {
            inner,
            counts: Mutex::new(Counts::default()),
        }
    }

    /// The counts so far.
    pub fn counts(&self) -> Counts {
        self.counts.lock().expect("counts lock").clone()
    }

    /// Reset the counts to zero.
    pub fn reset(&self) {
        *self.counts.lock().expect("counts lock") = Counts::default();
    }

    /// Count a read of `key` or a write of `bytes`. A read is classified by
    /// its key's codec. A write's key need not carry the codec it will be
    /// read under, so a write is a record if it decodes as a DRISL record
    /// with a `$type`, and payload otherwise.
    fn tally(&self, key: &Cid, bytes: &[u8], write: bool) {
        let kind = if write {
            record_type(bytes)
        } else if key.codec() == Codec::Raw.code() {
            None
        } else {
            Some(record_type(bytes).unwrap_or_else(|| "?".to_owned()))
        };
        let mut counts = self.counts.lock().expect("counts lock");
        let tally = match kind {
            None => &mut counts.payload,
            Some(kind) => counts.records.entry(kind).or_default(),
        };
        if write {
            tally.writes += 1;
            tally.write_bytes += bytes.len() as u64;
        } else {
            tally.reads += 1;
            tally.read_bytes += bytes.len() as u64;
        }
    }
}

/// The `$type` of the DRISL record in `bytes`, if it is one.
fn record_type(bytes: &[u8]) -> Option<String> {
    match Value::decode(bytes) {
        Ok(Value::Map(map)) => match map.get("$type") {
            Some(Value::String(kind)) => Some(kind.clone()),
            _ => None,
        },
        _ => None,
    }
}

impl Get for CountingCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        let bytes = self.inner.get_unchecked(key)?;
        if let Some(bytes) = &bytes {
            self.tally(key, bytes, false);
        }
        Ok(bytes)
    }

    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        let bytes = self.inner.get(key)?;
        if let Some(bytes) = &bytes {
            self.tally(key, bytes, false);
        }
        Ok(bytes)
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        let fact = self.inner.get_fact_unchecked(key)?;
        if let Some(fact) = &fact {
            self.tally(key, fact.bytes(), false);
        }
        Ok(fact)
    }
}

impl AsyncGet for CountingCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            let bytes = self.inner.aget_unchecked(key).await?;
            if let Some(bytes) = &bytes {
                self.tally(key, bytes, false);
            }
            Ok(bytes)
        })
    }
}

impl Put for CountingCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        let key = self.inner.put(bytes.clone())?;
        self.tally(&key, &bytes, true);
        Ok(key)
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        let claim = *fact.claim();
        let bytes = fact.bytes().clone();
        let key = self.inner.put_fact(fact)?;
        self.tally(&claim, &bytes, true);
        Ok(key)
    }
}

impl AsyncPut for CountingCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            let key = self.inner.aput(bytes.clone()).await?;
            self.tally(&key, &bytes, true);
            Ok(key)
        })
    }
}

impl Cas for CountingCas {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        self.inner.has(key)
    }

    fn put_from(
        &self,
        cid: Blake3,
        reader: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<Cid, Error> {
        let key = self.inner.put_from(cid, reader, len)?;
        let mut counts = self.counts.lock().expect("counts lock");
        counts.payload.writes += 1;
        counts.payload.write_bytes += len;
        Ok(key)
    }
}
