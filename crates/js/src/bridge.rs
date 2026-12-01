//! Replay synchronous CAS operations as verified host blocks arrive.

use std::{
    collections::HashMap,
    fmt::Display,
    rc::Rc,
    sync::{Arc, Mutex},
};

use covalence_cas_kv::KvCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;
use wasm_bindgen::JsValue;

use crate::errors::{self, Code};

#[derive(Default)]
pub(crate) struct Cache {
    blocks: Mutex<HashMap<[u8; 32], Option<Bytes>>>,
    dirty: Mutex<Vec<Bytes>>,
    missing: Mutex<Option<Cid>>,
}

impl Get for Cache {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, Error> {
        let Some(raw) = cid.raw_blake3() else {
            return Ok(None);
        };
        let digest = raw.into_o256().into_bytes();
        if let Some(bytes) = self.blocks.lock().expect("cache lock").get(&digest) {
            return Ok(bytes.clone());
        }
        self.missing.lock().expect("cache lock").get_or_insert(*cid);
        Err(Error::Backend {
            source: std::io::Error::other("block must be fetched from the host").into(),
        })
    }
}

impl Put for Cache {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        let raw = Blake3::of(&bytes);
        let previous = self
            .blocks
            .lock()
            .expect("cache lock")
            .insert(raw.into_o256().into_bytes(), Some(bytes.clone()));
        if previous.flatten().is_none() {
            self.dirty.lock().expect("cache lock").push(bytes);
        }
        Ok(raw.into())
    }
}

impl AsyncGet for Cache {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}

impl AsyncPut for Cache {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Cache {}

pub(crate) struct Bridge {
    host: Rc<KvCas>,
    cache: Arc<Cache>,
}

impl Bridge {
    pub(crate) fn new(host: &Rc<KvCas>) -> Self {
        Self {
            host: host.clone(),
            cache: Arc::default(),
        }
    }

    pub(crate) fn cas(&self) -> Arc<dyn Cas> {
        self.cache.clone()
    }

    pub(crate) async fn flush(self) -> Result<(), JsValue> {
        let dirty = std::mem::take(&mut *self.cache.dirty.lock().expect("cache lock"));
        for bytes in dirty {
            self.host.aput(bytes).await.map_err(errors::cas)?;
        }
        Ok(())
    }

    pub(crate) async fn drive_js<T>(
        &self,
        op: impl FnMut() -> Result<T, JsValue>,
    ) -> Result<T, JsValue> {
        drive_js(&[self], 4096, op).await
    }

    pub(crate) async fn drive<T, E: Display>(
        &self,
        op: impl FnMut() -> Result<T, E>,
    ) -> Result<T, JsValue> {
        drive(&[self], 4096, op).await
    }
}

pub(crate) async fn drive<T, E: Display>(
    bridges: &[&Bridge],
    budget: usize,
    mut op: impl FnMut() -> Result<T, E>,
) -> Result<T, JsValue> {
    drive_js(bridges, budget, || {
        op().map_err(|error| errors::invalid(&error.to_string()))
    })
    .await
}

async fn drive_js<T>(
    bridges: &[&Bridge],
    budget: usize,
    mut op: impl FnMut() -> Result<T, JsValue>,
) -> Result<T, JsValue> {
    for fetched in 0..=budget {
        let result = op();
        // Some native APIs express absence as a bool and swallow the sentinel.
        let miss = bridges.iter().find_map(|bridge| {
            bridge
                .cache
                .missing
                .lock()
                .expect("cache lock")
                .take()
                .map(|cid| (*bridge, cid))
        });
        let Some((bridge, cid)) = miss else {
            return result;
        };
        if fetched == budget {
            break;
        }
        let bytes = bridge.host.aget(&cid).await.map_err(errors::cas)?;
        let digest = cid
            .raw_blake3()
            .expect("cache requested a BLAKE3 block")
            .into_o256()
            .into_bytes();
        bridge
            .cache
            .blocks
            .lock()
            .expect("cache lock")
            .insert(digest, bytes);
    }
    Err(errors::error(
        Code::Store,
        &format!("operation exceeded {budget} block fetches"),
        None,
    ))
}
