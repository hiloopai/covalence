//! Read-only v1 objects in wire order. A flat table avoids a separate tree
//! node allocation for each short record and an insertion per artifact.

use std::{borrow::Borrow, fmt, marker::PhantomData};

use covalence_lib_serde::serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use serde_json::Value;

use crate::{
    error::{Error, Result as CacheResult, invalid},
    mapping,
};

pub(super) struct FlatMap<K, V>(pub(super) Vec<(K, V)>);

impl<K: Borrow<str>, V> FlatMap<K, V> {
    pub(super) fn entries(&self) -> &[(K, V)] {
        &self.0
    }

    pub(super) fn get(&self, name: &str) -> Option<&V> {
        self.0
            .binary_search_by_key(&name, |(k, _)| k.borrow())
            .ok()
            .map(|i| &self.0[i].1)
    }
}

impl<K: Serialize + Ord, V: Serialize> Serialize for FlatMap<K, V> {
    fn serialize<S: Serializer>(&self, writer: S) -> Result<S::Ok, S::Error> {
        // Canonical comparison must not accept unordered or duplicate keys
        // merely because this representation preserves the input order.
        if self.0.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(ser::Error::custom("noncanonical snapshot map order"));
        }
        writer.collect_map(self.0.iter().map(|(k, v)| (k, v)))
    }
}

impl<'de, K: Deserialize<'de>, V: Deserialize<'de>> Deserialize<'de> for FlatMap<K, V> {
    fn deserialize<D: Deserializer<'de>>(reader: D) -> Result<Self, D::Error> {
        reader.deserialize_map(Entries(PhantomData))
    }
}

struct Entries<K, V>(PhantomData<(K, V)>);

impl<'de, K: Deserialize<'de>, V: Deserialize<'de>> de::Visitor<'de> for Entries<K, V> {
    type Value = FlatMap<K, V>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a snapshot map")
    }

    fn visit_map<M: de::MapAccess<'de>>(self, mut entries: M) -> Result<Self::Value, M::Error> {
        let mut table = Vec::new();
        while let Some(entry) = entries.next_entry()? {
            table.push(entry);
        }
        Ok(FlatMap(table))
    }
}

// Retain the outer record and its object fields (usually just `data`) as
// flat maps. Deeper extension values use the normal JSON representation.
#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", transparent)]
pub(super) struct Record(FlatMap<String, Field>);

#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", untagged, from = "Value")]
enum Field {
    Object(FlatMap<String, Value>),
    Other(Value),
}

impl From<Value> for Field {
    fn from(mut value: Value) -> Self {
        // Feature unification can enable serde_json's preserve_order.
        value.sort_all_objects();
        match value {
            Value::Object(fields) => Self::Object(FlatMap(fields.into_iter().collect())),
            other => Self::Other(other),
        }
    }
}

impl Record {
    pub(super) fn from_output(record: Value) -> CacheResult<Self> {
        let Value::Object(mut fields) = record else {
            return Err(invalid("snapshot record is not an object"));
        };
        fields.sort_keys();
        Ok(Self(FlatMap(
            fields.into_iter().map(|(k, v)| (k, v.into())).collect(),
        )))
    }

    pub(super) fn local(&self) -> bool {
        matches!(
            self.0.get("service"),
            None | Some(Field::Other(Value::Null))
        )
    }

    pub(super) fn names(&self) -> CacheResult<Vec<String>> {
        match self.0.get("data") {
            Some(Field::Object(fields)) => mapping::names_in(fields.0.iter().map(|(_, v)| v)),
            Some(Field::Other(data)) => mapping::names(data),
            None => Err(invalid("snapshot record lacks data")),
        }
    }

    // Rebuild just the next missing record at the existing installer boundary.
    pub(super) fn output(&self) -> CacheResult<Value> {
        serde_json::to_value(self).map_err(|source| Error::Json {
            operation: "restore snapshot record".into(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::encode;
    use serde_json::json;

    #[test]
    fn descriptors_keep_field_order_extensions_and_the_first_name_per_hash() {
        for data in [
            json!({"z": ["0000000000000001.second", 2], "a": "0000000000000001.first"}),
            json!([false, null, {"inner": [u64::MAX, 0]}]),
            json!("0000000000000000.bin"),
            json!(null),
        ] {
            let mut original =
                json!({"extra": {"z": [3, {"z": null, "a": "λ"}], "a": false}, "data": data});
            let writer = Record::from_output(original.clone()).unwrap();
            original.sort_all_objects();
            let bytes = encode(&writer).unwrap();
            assert_eq!(bytes, encode(&original).unwrap());
            let reader: Record = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                reader.names().unwrap(),
                mapping::names(&original["data"]).unwrap()
            );
            assert_eq!(encode(&reader.output().unwrap()).unwrap(), bytes);
        }
    }
}
