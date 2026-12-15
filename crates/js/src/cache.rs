//! JavaScript values in the shared Rust weighted cache.

use std::time::Duration;

use covalence_lib_cache::{Cache, MemoryLruCache as Lru};
use js_sys::{ArrayBuffer, Function, Object};
use wasm_bindgen::{JsCast, prelude::*};

use crate::{dasl, errors};

#[wasm_bindgen(typescript_custom_section)]
const CACHE_TYPES: &str = r#"
/** Entry cost and fixed lifetime in seconds, overriding the defaults. */
export interface CacheOptions { cost?: number; ttl?: number }

/** A frozen snapshot of the cache's counters and live entries. */
export interface CacheStats {
  readonly hits: number;
  readonly misses: number;
  readonly evictions: number;
  readonly entries: number;
  readonly weight: number;
  readonly budget: number;
}
"#;

fn budget(value: JsValue) -> Result<usize, JsValue> {
    value
        .as_f64()
        .and_then(crate::whole)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| errors::invalid("cache budget and cost must be nonnegative 32-bit integers"))
}

pub(crate) fn memory<K: Eq + std::hash::Hash + Clone, V: Clone>(
    capacity: JsValue,
    ttl: Option<JsValue>,
) -> Result<Lru<K, V>, JsValue> {
    Ok(Lru::new(budget(capacity)?, lifetime(ttl)?))
}

fn lifetime(ttl: Option<JsValue>) -> Result<Option<Duration>, JsValue> {
    ttl.map(|v| Duration::try_from_secs_f64(v.as_f64().unwrap_or(f64::NAN)))
        .transpose()
        .map_err(|_| errors::invalid("expected a finite, nonnegative TTL in seconds"))
}

fn weight(options: &JsValue, value: &JsValue) -> Result<usize, JsValue> {
    if let Some(cost) = dasl::option(options, "cost")? {
        budget(cost)
    } else if ArrayBuffer::is_view(value) || value.is_instance_of::<ArrayBuffer>() {
        budget(dasl::get(value, "byteLength")?)
    } else {
        Ok(1)
    }
}

/// A weighted, least-recently-used cache of JavaScript values under string keys.
#[wasm_bindgen]
pub struct MemoryLruCache(Lru<String, JsValue>);

#[wasm_bindgen]
impl MemoryLruCache {
    /// Start an empty cache with an optional fixed TTL in seconds.
    #[wasm_bindgen(constructor)]
    pub fn new(
        #[wasm_bindgen(unchecked_param_type = "number")] capacity: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "number")] seconds: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        memory(capacity, seconds).map(Self)
    }

    /// Return a live value and refresh its recency, or the supplied fallback.
    #[wasm_bindgen(unchecked_return_type = "unknown")]
    pub fn get(
        &self,
        key: String,
        #[wasm_bindgen(unchecked_optional_param_type = "unknown")] fallback: JsValue,
    ) -> JsValue {
        self.0.get(&key).unwrap_or(fallback)
    }

    /// Save a value by reference, weighing buffers and views by byte length by default.
    pub fn set(
        &self,
        key: String,
        #[wasm_bindgen(unchecked_param_type = "unknown")] value: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "CacheOptions")] options: JsValue,
    ) -> Result<(), JsValue> {
        let cost = weight(&options, &value)?;
        self.0
            .set(key, value, cost, lifetime(dasl::option(&options, "ttl")?)?);
        Ok(())
    }

    /// Load a missing value synchronously. A thrown exception propagates unchanged.
    #[wasm_bindgen(js_name = getOrSet, unchecked_return_type = "unknown")]
    pub fn get_or_set(
        &self,
        key: String,
        #[wasm_bindgen(unchecked_param_type = "() => unknown")] loader: Function,
        #[wasm_bindgen(unchecked_optional_param_type = "CacheOptions")] options: JsValue,
    ) -> Result<JsValue, JsValue> {
        self.0.get_or_try_set(
            key,
            || {
                let value = loader.call0(&JsValue::UNDEFINED)?;
                let cost = weight(&options, &value)?;
                Ok((value, cost))
            },
            lifetime(dasl::option(&options, "ttl")?)?,
        )
    }

    /// Remove and return a live value, or return the supplied fallback.
    #[wasm_bindgen(unchecked_return_type = "unknown")]
    pub fn pop(
        &self,
        key: String,
        #[wasm_bindgen(unchecked_optional_param_type = "unknown")] fallback: JsValue,
    ) -> JsValue {
        self.0.pop(&key).unwrap_or(fallback)
    }

    /// Remove a key and return whether it was live.
    pub fn delete(&self, key: String) -> bool {
        self.0.delete(&key)
    }

    /// Check for a live key without refreshing its recency.
    pub fn has(&self, key: String) -> bool {
        self.0.contains(&key)
    }

    /// Remove all entries.
    pub fn clear(&self) {
        self.0.clear();
    }

    /// The number of live entries.
    #[wasm_bindgen(getter)]
    pub fn size(&self) -> usize {
        self.0.len()
    }

    /// Return frozen counters, capacity and live usage.
    #[wasm_bindgen(unchecked_return_type = "CacheStats")]
    pub fn stats(&self) -> Result<JsValue, JsValue> {
        let stats = self.0.stats();
        let fields = dasl::object([
            ("hits", dasl::exact_number(stats.hits)?.into()),
            ("misses", dasl::exact_number(stats.misses)?.into()),
            ("evictions", dasl::exact_number(stats.evictions)?.into()),
            ("entries", (stats.entries as f64).into()),
            ("weight", (stats.weight as f64).into()),
            ("budget", (stats.budget as f64).into()),
        ]);
        Ok(Object::freeze(&fields).into())
    }
}
