//! Read-only v1 objects in wire order. A flat table avoids a separate tree
//! node allocation for each short record and an insertion per artifact.

use std::{
    borrow::{Borrow, Cow},
    fmt,
    marker::PhantomData,
    range::Range,
};

use covalence_lib_serde::serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use serde_json::Value;

use crate::{
    error::{Error, Result as CacheResult, invalid},
    mapping,
};

pub(super) struct FlatMap<K, V>(pub(super) Box<[(K, V)]>);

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
        Ok(FlatMap(table.into_boxed_slice()))
    }
}

// Borrow unescaped UTF-8 from the verified root. Escaped keys and
// values (and publisher-owned strings) need owned storage.
#[derive(Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(crate = "covalence_lib_serde::serde", transparent)]
pub(super) struct Key<'a>(#[serde(borrow)] pub(super) Cow<'a, str>);

impl Borrow<str> for Key<'_> {
    fn borrow(&self) -> &str {
        &self.0
    }
}

type Object<'a> = FlatMap<Key<'a>, Field<'a>>;

// A selected record outlives its input window. Keep its checked wire bytes
// instead of rebuilding an owned tree that a local record hit never uses.
pub(super) struct Record<'a>(Contents<'a>);

enum Contents<'a> {
    Parsed(Object<'a>),
    Encoded(Box<[u8]>),
}

impl<'de: 'a, 'a> Deserialize<'de> for Record<'a> {
    fn deserialize<D: Deserializer<'de>>(reader: D) -> Result<Self, D::Error> {
        Object::deserialize(reader).map(|fields| Self(Contents::Parsed(fields)))
    }
}

impl Serialize for Record<'_> {
    fn serialize<S: Serializer>(&self, writer: S) -> Result<S::Ok, S::Error> {
        self.with_fields(|fields| fields.serialize(writer))
            .map_err(ser::Error::custom)?
    }
}

// Let serde_json parse the tokens and enforce its normal nesting limit.
// Unlike Value, keep strings borrowed at every depth. Splitting borrowed
// and owned text avoids carrying a String capacity in every field.
#[derive(Serialize)]
#[serde(crate = "covalence_lib_serde::serde", untagged)]
enum Field<'a> {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    Text(&'a str),
    Owned(Box<str>),
    Array(Box<[Field<'a>]>),
    Object(Object<'a>),
}

impl<'de: 'a, 'a> Deserialize<'de> for Field<'a> {
    fn deserialize<D: Deserializer<'de>>(reader: D) -> Result<Self, D::Error> {
        reader.deserialize_any(Fields)
    }
}

struct Fields;

impl<'de> de::Visitor<'de> for Fields {
    type Value = Field<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON field")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Field::Null)
    }

    fn visit_bool<E>(self, val: bool) -> Result<Self::Value, E> {
        Ok(Field::Bool(val))
    }

    fn visit_i64<E>(self, val: i64) -> Result<Self::Value, E> {
        Ok(Field::Number(val.into()))
    }

    fn visit_u64<E>(self, val: u64) -> Result<Self::Value, E> {
        Ok(Field::Number(val.into()))
    }

    fn visit_f64<E: de::Error>(self, val: f64) -> Result<Self::Value, E> {
        serde_json::Number::from_f64(val)
            .map(Field::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }

    fn visit_str<E>(self, val: &str) -> Result<Self::Value, E> {
        Ok(Field::Owned(val.into()))
    }

    fn visit_string<E>(self, val: String) -> Result<Self::Value, E> {
        Ok(Field::Owned(val.into_boxed_str()))
    }

    fn visit_borrowed_str<E>(self, val: &'de str) -> Result<Self::Value, E> {
        Ok(Field::Text(val))
    }

    fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
        Entries(PhantomData).visit_map(map).map(Field::Object)
    }

    fn visit_seq<S: de::SeqAccess<'de>>(self, seq: S) -> Result<Self::Value, S::Error> {
        Deserialize::deserialize(de::value::SeqAccessDeserializer::new(seq)).map(Field::Array)
    }
}

impl Field<'_> {
    fn collect<'a>(&'a self, names: &mut mapping::Names<'a>) -> CacheResult<()> {
        match self {
            Self::Null | Self::Bool(_) => Ok(()),
            Self::Number(n) => names.number(n),
            Self::Text(s) => names.file(s),
            Self::Owned(s) => names.file(s),
            Self::Array(items) => items.iter().try_for_each(|v| v.collect(names)),
            Self::Object(fields) => fields
                .entries()
                .iter()
                .try_for_each(|(_, v)| v.collect(names)),
        }
    }
}

// The complete retained record has already passed canonical validation. Walk
// only its data, collecting names straight from the retained bytes. Canonical
// artifact names are ASCII without escapes; numbers still need a generated
// name. Use the same ordered, first-name-per-hash collector as parsed records.
struct Files<'a, 'de>(&'a mut mapping::Names<'de>);

impl<'de> de::DeserializeSeed<'de> for Files<'_, 'de> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, reader: D) -> Result<(), D::Error> {
        reader.deserialize_any(self)
    }
}

impl<'de> de::Visitor<'de> for Files<'_, 'de> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Lake output descriptor")
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, n: u64) -> Result<(), E> {
        self.0.number(&n.into()).map_err(E::custom)
    }

    fn visit_borrowed_str<E: de::Error>(self, name: &'de str) -> Result<(), E> {
        self.0.file(name).map_err(E::custom)
    }

    fn visit_seq<S: de::SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        while let Some(()) = seq.next_element_seed(Files(self.0))? {}
        Ok(())
    }

    fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while map.next_key::<de::IgnoredAny>()?.is_some() {
            map.next_value_seed(Files(self.0))?;
        }
        Ok(())
    }
}

fn read_files<'de, D: Deserializer<'de>>(reader: D) -> Result<mapping::Names<'de>, D::Error> {
    let mut names = mapping::Names::default();
    reader.deserialize_any(Files(&mut names))?;
    Ok(names)
}

fn record_error(source: serde_json::Error) -> Error {
    Error::Json {
        operation: "convert snapshot record".into(),
        source,
    }
}

impl Record<'_> {
    // Only borrowed strings under `data` can be substituted. Visit all of
    // them in wire order, including repeated hashes: the next record may
    // split a shared reference, or introduce an alias of its own.
    pub(super) fn file_slots(&self, bytes: &[u8], slots: &mut Vec<Range<usize>>) -> bool {
        fn visit(field: &Field, bytes: &[u8], slots: &mut Vec<Range<usize>>) -> bool {
            match field {
                Field::Null | Field::Bool(_) => true,
                Field::Text(s) => {
                    let Some(range) = bytes.subslice_range(s.as_bytes()) else {
                        return false;
                    };
                    slots.push(range);
                    true
                }
                Field::Object(fields) => {
                    fields.entries().iter().all(|(_, v)| visit(v, bytes, slots))
                }
                Field::Array(items) => items.iter().all(|v| visit(v, bytes, slots)),
                Field::Number(_) | Field::Owned(_) => false,
            }
        }
        let Contents::Parsed(fields) = &self.0 else {
            return false;
        };
        fields
            .get("data")
            .is_some_and(|data| visit(data, bytes, slots))
    }

    // Copy one complete canonical record only after the stream reader has
    // checked service, nesting, and every name, just as for skipped records.
    pub(super) fn retained(bytes: &[u8]) -> Record<'static> {
        Record(Contents::Encoded(bytes.into()))
    }

    fn with_fields<T>(&self, visit: impl FnOnce(&Object) -> T) -> Result<T, serde_json::Error> {
        match &self.0 {
            Contents::Parsed(fields) => Ok(visit(fields)),
            Contents::Encoded(bytes) => Ok(visit(&serde_json::from_slice(bytes)?)),
        }
    }

    pub(super) fn from_output(mut record: Value) -> CacheResult<Self> {
        // Feature unification can enable serde_json's preserve_order.
        record.sort_all_objects();
        Self::deserialize(record).map_err(record_error)
    }

    // A streamed record is decoded by itself. Count the root, packages,
    // package, records and record objects against serde_json's 128 limit.
    pub(super) fn within_depth(&self) -> bool {
        fn check(v: &Field, depth: usize) -> bool {
            match v {
                Field::Object(map) => {
                    depth < 127 && map.entries().iter().all(|(_, v)| check(v, depth + 1))
                }
                Field::Array(items) => depth < 127 && items.iter().all(|v| check(v, depth + 1)),
                _ => true,
            }
        }
        self.with_fields(|fields| fields.entries().iter().all(|(_, v)| check(v, 5)))
            .unwrap_or(false)
    }

    pub(super) fn local(&self) -> bool {
        self.with_fields(|fields| matches!(fields.get("service"), None | Some(Field::Null)))
            .unwrap_or(false)
    }

    pub(super) fn names(&self) -> CacheResult<impl Iterator<Item = Cow<'_, str>>> {
        let names = match &self.0 {
            Contents::Parsed(fields) => {
                let data = fields
                    .get("data")
                    .ok_or_else(|| invalid("snapshot record lacks data"))?;
                let mut names = mapping::Names::default();
                data.collect(&mut names)?;
                names
            }
            Contents::Encoded(bytes) => {
                #[derive(Deserialize)]
                #[serde(crate = "covalence_lib_serde::serde")]
                struct Descriptor<'a> {
                    #[serde(borrow, deserialize_with = "read_files")]
                    data: mapping::Names<'a>,
                }
                serde_json::from_slice::<Descriptor>(bytes)
                    .map_err(record_error)?
                    .data
            }
        };
        Ok(names.into_files())
    }

    // Install the exact canonical bytes retained by the row reader.
    // Publisher records still have their fields.
    pub(super) fn encoded(&self) -> CacheResult<Cow<'_, [u8]>> {
        match &self.0 {
            Contents::Parsed(fields) => crate::error::encode(fields).map(Cow::Owned),
            Contents::Encoded(bytes) => Ok(Cow::Borrowed(bytes)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::encode;
    use serde_json::json;

    #[test]
    fn record_borrows_keys_and_nested_names_but_decodes_escapes() {
        let bytes = br#"{"data":{"a\nb":["0123456789abcdef.olean",1]},"extra":["a\tb",-2,1.25]}"#;
        let record: Record = serde_json::from_slice(bytes).unwrap();
        let Contents::Parsed(fields) = &record.0 else {
            panic!("expected parsed record")
        };
        let (Key(Cow::Borrowed(key)), _) = &fields.entries()[0] else {
            panic!("copied unescaped record key");
        };
        let files = record.names().unwrap().collect::<Vec<_>>();
        let [Cow::Owned(hash), Cow::Borrowed(name)] = files.as_slice() else {
            panic!("expected a formatted hash and a borrowed name");
        };
        assert_eq!(hash, "0000000000000001.art");
        assert_eq!(*name, "0123456789abcdef.olean");
        for text in [*key, *name] {
            assert!(bytes.as_ptr_range().contains(&text.as_ptr()));
        }
        let encoded = record.encoded().unwrap();
        assert_eq!(&*encoded, bytes);
        let output: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(output["data"]["a\nb"][1], 1);
        assert_eq!(output["extra"][0], "a\tb");
        assert_eq!(encode(&output).unwrap(), bytes);
        assert_eq!(
            encode(&Record::from_output(output).unwrap()).unwrap(),
            bytes
        );
    }

    #[test]
    fn spilled_record_survives_window_reuse_with_the_same_names_and_fields() {
        let mut window = encode(&json!({
            "data": {"a\nb": ["0000000000000001.first", 1, u64::MAX], "extra": null},
            "meta": ["λ\t", {"n": -1.25}], "service": null
        }))
        .unwrap();
        let expected = window.clone();
        let stored = Record::retained(&window);
        window.fill(0);
        assert!(stored.local() && stored.within_depth());
        assert_eq!(
            stored.names().unwrap().collect::<Vec<_>>(),
            ["0000000000000001.first", "ffffffffffffffff.art"]
        );
        assert_eq!(encode(&stored).unwrap(), expected);
        let Cow::Borrowed(bytes) = stored.encoded().unwrap() else {
            panic!("copied a spilled record");
        };
        assert_eq!(bytes, expected);
        let mut files = stored.names().unwrap();
        let Some(Cow::Borrowed(name)) = files.next() else {
            panic!("copied a name from a spilled record");
        };
        assert!(bytes.as_ptr_range().contains(&name.as_ptr()));
        assert!(matches!(files.next(), Some(Cow::Owned(_))));
    }

    #[test]
    fn spilled_names_check_aliases_even_after_switching_to_the_tree() {
        let first: Vec<_> = (1..=9).map(|i| format!("{i:016x}.first")).collect();
        let wire = |last| {
            encode(&json!({
                "data": [first, {"λ\n": [null, false, 1, last]}],
                "extra": {"data": "not a file"}
            }))
            .unwrap()
        };
        let bytes = wire("0000000000000001.alias");
        let stored = Record::retained(&bytes);
        assert_eq!(stored.names().unwrap().collect::<Vec<_>>(), first);
        assert!(
            Record::retained(&wire("0000000000000001.bad/name"))
                .names()
                .is_err()
        );
    }

    #[test]
    fn invalid_nested_leaves_fail_even_after_a_valid_name() {
        for bad in [json!(-1), json!(0.5), json!("0123456789abcdef.../outside")] {
            let data = json!(["0123456789abcdef.olean", {"more": [bad]}]);
            assert!(mapping::names(&data).is_err());
            let bytes = encode(&json!({"data": data})).unwrap();
            let record: Record = serde_json::from_slice(&bytes).unwrap();
            assert!(record.names().is_err());
            assert!(Record::retained(&bytes).names().is_err());
        }
    }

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
                reader.names().unwrap().collect::<Vec<_>>(),
                mapping::names(&original["data"]).unwrap()
            );
            assert_eq!(reader.encoded().unwrap(), bytes);
            assert_eq!(
                Record::retained(&bytes)
                    .names()
                    .unwrap()
                    .collect::<Vec<_>>(),
                reader.names().unwrap().collect::<Vec<_>>()
            );
        }
    }
}
