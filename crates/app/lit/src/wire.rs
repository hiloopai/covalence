use std::collections::BTreeMap;

use covalence_cas_object_index::{
    ObjectId,
    citation::{AtCutCitation, EntityRef},
};
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::{DecodeProfile, Value};
use serde::{Deserialize, Serialize};

use crate::{Error, Operation, invalid};

pub(crate) fn encode<T: Serialize>(record: &T) -> Result<Value, Error> {
    let json = serde_json::to_string(record).context("serialize record")?;
    let value = Value::from_json(&json).context("read DASL JSON")?;
    value.encode().context("validate BDASL")?;
    Ok(value)
}

pub(crate) fn decode<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T, Error> {
    value.encode().context("validate BDASL")?;
    let json = value.to_json().context("write DASL JSON")?;
    serde_json::from_str(&json).context("deserialize record")
}

pub(crate) fn parse_yaml(text: &str) -> Result<Value, Error> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(text).context("parse YAML")?;
    check_yaml(&yaml)?;
    let json = serde_json::to_string(&yaml).context("convert YAML")?;
    Value::from_json(&json).context("read DASL from YAML")
}

fn check_yaml(value: &serde_yaml::Value) -> Result<(), Error> {
    use serde_yaml::Value as Yaml;
    match value {
        Yaml::Number(n) if n.as_i64().is_none() => Err(invalid("expected signed 64-bit integer")),
        Yaml::Tagged(_) => Err(invalid("YAML tags are unsupported")),
        Yaml::Sequence(items) => items.iter().try_for_each(check_yaml),
        Yaml::Mapping(entries) => entries.iter().try_for_each(|(key, value)| {
            if !key.is_string() {
                return Err(invalid("expected string map key"));
            }
            check_yaml(value)
        }),
        _ => Ok(()),
    }
}

pub(crate) fn tagged(tag: &str, mut fields: BTreeMap<String, Value>) -> Value {
    fields.insert("$type".into(), Value::String(tag.into()));
    Value::Map(fields)
}

pub(crate) fn untag(value: &Value, tag: &str) -> Result<BTreeMap<String, Value>, Error> {
    match value {
        Value::Map(fields) if fields.get("$type") == Some(&Value::String(tag.into())) => {
            let mut fields = fields.clone();
            fields.remove("$type");
            Ok(fields)
        }
        _ => Err(invalid("unexpected record type")),
    }
}

pub(crate) fn store(cas: &dyn Cas, value: &Value) -> Result<Cid<Bdasl>, Error> {
    let cid = value.cid().context("compute record CID")?;
    let bytes = value.encode().context("encode record")?;
    if !cas
        .put(bytes.into())
        .context("store record")?
        .same_multihash(&cid.into())
    {
        return Err(invalid("store returned a different digest"));
    }
    Ok(cid)
}

pub(crate) fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Value, Error> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(invalid("expected a DRISL/BLAKE3 CID"));
    }
    let fact = cas
        .get_fact(&cid.into())
        .context("read record")?
        .ok_or_else(|| invalid("missing record"))?;
    let value =
        Value::from_fact_with_profile(&fact, DecodeProfile::Bdasl).context("decode record")?;
    if value.encode().context("encode record")?.as_slice() != fact.bytes().as_ref() {
        return Err(invalid("noncanonical record"));
    }
    Ok(value)
}

macro_rules! record {
    ($name:ident, $tag:literal) => {
        impl $name {
            /// The permanent payload type tag.
            pub const TAG: &str = $tag;

            /// The object-index payload schema for this record.
            pub const PROFILE: covalence_cas_object_index::citation::PayloadProfile<'static> =
                covalence_cas_object_index::citation::PayloadProfile {
                    tag: Self::TAG,
                    validate: |value| Self::from_value(value).is_ok(),
                };

            /// Validate and encode the typed record as a canonical BDASL value.
            pub fn to_value(&self) -> Result<Value, crate::Error> {
                crate::validation::Validate::validate(self)?;
                let Value::Map(fields) = wire::encode(self)? else {
                    return Err(crate::invalid("expected record fields"));
                };
                let value = wire::tagged(Self::TAG, fields);
                value.encode().context("validate typed record")?;
                Ok(value)
            }

            /// Parse an untagged JSON record and validate its payload schema.
            pub fn from_json(text: &str) -> Result<Self, crate::Error> {
                let value = Value::from_json(text).context("read record JSON")?;
                let record: Self = wire::decode(&value)?;
                record.to_value()?;
                Ok(record)
            }

            /// Parse an untagged YAML record and validate its payload schema.
            pub fn from_yaml(text: &str) -> Result<Self, crate::Error> {
                let record: Self = wire::decode(&wire::parse_yaml(text)?)?;
                record.to_value()?;
                Ok(record)
            }

            /// Decode and validate a typed record.
            pub fn from_value(value: &Value) -> Result<Self, crate::Error> {
                let record: Self = wire::decode(&Value::Map(wire::untag(value, Self::TAG)?))?;
                if record.to_value()? != *value {
                    return Err(crate::invalid("noncanonical record fields"));
                }
                Ok(record)
            }
        }
    };
}

pub(crate) use record;

fn serialize_value<S: serde::Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
    let json = value.to_json().map_err(serde::ser::Error::custom)?;
    let value: serde_json::Value =
        serde_json::from_str(&json).map_err(serde::ser::Error::custom)?;
    value.serialize(serializer)
}

fn deserialize_value<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Value, D::Error> {
    let data = serde_yaml::Value::deserialize(deserializer)?;
    check_yaml(&data).map_err(serde::de::Error::custom)?;
    let json = serde_json::to_string(&data).map_err(serde::de::Error::custom)?;
    Value::from_json(&json).map_err(serde::de::Error::custom)
}

macro_rules! adapter {
    ($module:ident, $ty:ty, $to:expr, $from:expr) => {
        pub(crate) mod $module {
            use super::*;

            pub(crate) fn serialize<S: serde::Serializer>(
                item: &$ty,
                serializer: S,
            ) -> Result<S::Ok, S::Error> {
                serialize_value(&$to(item), serializer)
            }

            pub(crate) fn deserialize<'de, D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> Result<$ty, D::Error> {
                $from(deserialize_value(deserializer)?).ok_or_else(|| {
                    serde::de::Error::custom(concat!("invalid ", stringify!($module)))
                })
            }
        }
    };
}

macro_rules! optional {
    ($module:ident, $ty:ty, $to:expr, $from:expr) => {
        adapter!(
            $module,
            Option<$ty>,
            |value: &Option<$ty>| value.as_ref().map_or(Value::Null, $to),
            |value| {
                match value {
                    Value::Null => Some(None),
                    other => $from(other).map(Some),
                }
            }
        );
    };
}

fn from_link(value: Value) -> Option<Cid<Bdasl>> {
    if let Value::Link(cid) = value {
        Some(cid)
    } else {
        None
    }
}

fn from_digest(value: Value) -> Option<[u8; 32]> {
    if let Value::Bytes(bytes) = value {
        bytes.as_ref().try_into().ok()
    } else {
        None
    }
}

fn from_object(value: Value) -> Option<ObjectId> {
    from_digest(value).map(|bytes| ObjectId(covalence_lib_cid::O256::from_array(bytes)))
}

fn to_object(value: &ObjectId) -> Value {
    Value::Bytes(value.0.as_bytes().to_vec().into())
}

adapter!(
    link,
    Cid<Bdasl>,
    |cid: &Cid<Bdasl>| Value::Link(*cid),
    from_link
);
optional!(
    opt_link,
    Cid<Bdasl>,
    |cid: &Cid<Bdasl>| Value::Link(*cid),
    from_link
);
adapter!(
    digest,
    [u8; 32],
    |bytes: &[u8; 32]| Value::Bytes(bytes.to_vec().into()),
    from_digest
);
optional!(
    opt_digest,
    [u8; 32],
    |bytes: &[u8; 32]| Value::Bytes(bytes.to_vec().into()),
    from_digest
);
adapter!(object, ObjectId, to_object, from_object);
optional!(opt_object, ObjectId, to_object, from_object);
adapter!(entity_ref, EntityRef, EntityRef::to_value, |value| {
    EntityRef::from_value(value).ok()
});
adapter!(at_cut, AtCutCitation, AtCutCitation::to_value, |value| {
    AtCutCitation::from_value(value).ok()
});
optional!(opt_cut, AtCutCitation, AtCutCitation::to_value, |value| {
    AtCutCitation::from_value(value).ok()
});
adapter!(values, BTreeMap<String, Value>, |values: &BTreeMap<String, Value>| Value::Map(values.clone()), |value| {
    if let Value::Map(fields) = value { Some(fields) } else { None }
});
