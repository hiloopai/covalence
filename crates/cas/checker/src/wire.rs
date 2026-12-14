//! Project records onto native DASL values, preserving links and explicit nulls.

use std::collections::BTreeMap;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;

use crate::{Error, Verdict};

// The field list defines both directions. Even optional fields must occur on
// the wire. Leave byte encoding, map ordering and link checks to Value.
macro_rules! record {
    ($tag:literal, $(#[$doc:meta])* pub struct $record:ident {
        $($(#[$field_doc:meta])* pub $field:ident: $ty:ty,)*
    }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub struct $record {
            $($(#[$field_doc])* pub $field: $ty,)*
        }

        impl $record {
            /// The v1 wire discriminator in the `type` field.
            pub const TAG: &'static str = $tag;

            /// Validate and return the complete v1 map for DRISL encoding.
            pub fn to_value(&self) -> Result<Value, Error> {
                self.validate()?;
                Ok(Value::Map([
                    ("type".into(), Value::String(Self::TAG.into())),
                    $((stringify!($field).into(), wire::Field::value(&self.$field)),)*
                ].into()))
            }

            /// Read and validate a complete v1 map, rejecting unknown fields.
            pub fn from_value(value: Value) -> Result<Self, Error> {
                let Value::Map(mut fields) = value else {
                    return Err(invalid(Self::TAG, "expected a map"));
                };
                if wire::take::<String>(&mut fields, "type")? != Self::TAG {
                    return Err(invalid("type", concat!("expected ", $tag)));
                }
                let record = Self {
                    $($field: wire::take(&mut fields, stringify!($field))?,)*
                };
                if !fields.is_empty() {
                    return Err(invalid(Self::TAG, "unexpected field"));
                }
                record.validate()?;
                Ok(record)
            }
        }
    };
}
pub(super) use record;

pub(super) fn take<T: Field>(
    fields: &mut BTreeMap<String, Value>,
    name: &'static str,
) -> Result<T, Error> {
    let value = fields
        .remove(name)
        .ok_or_else(|| crate::invalid(name, "missing field"))?;
    T::parse(value).ok_or_else(|| crate::invalid(name, "unexpected value"))
}

pub(super) trait Field: Sized {
    fn value(&self) -> Value;
    fn parse(value: Value) -> Option<Self>;
}

macro_rules! scalar {
    ($ty:ty, $variant:ident) => {
        impl Field for $ty {
            fn value(&self) -> Value {
                Value::$variant(self.to_owned())
            }

            fn parse(value: Value) -> Option<Self> {
                match value {
                    Value::$variant(inner) => Some(inner),
                    _ => None,
                }
            }
        }
    };
}

scalar!(String, String);
scalar!(i64, Integer);
scalar!(Cid<Bdasl>, Link);

impl Field for Verdict {
    fn value(&self) -> Value {
        Value::String(self.as_str().into())
    }

    fn parse(value: Value) -> Option<Self> {
        String::parse(value)?.parse().ok()
    }
}

impl<T: Field> Field for Option<T> {
    fn value(&self) -> Value {
        self.as_ref().map_or(Value::Null, T::value)
    }

    fn parse(value: Value) -> Option<Self> {
        match value {
            Value::Null => Some(None),
            other => T::parse(other).map(Some),
        }
    }
}

impl<T: Field> Field for Vec<T> {
    fn value(&self) -> Value {
        Value::List(self.iter().map(T::value).collect())
    }

    fn parse(value: Value) -> Option<Self> {
        let Value::List(items) = value else {
            return None;
        };
        items.into_iter().map(T::parse).collect()
    }
}

impl<T: Field> Field for BTreeMap<String, T> {
    fn value(&self) -> Value {
        Value::Map(self.iter().map(|(k, v)| (k.clone(), v.value())).collect())
    }

    fn parse(value: Value) -> Option<Self> {
        let Value::Map(items) = value else {
            return None;
        };
        items
            .into_iter()
            .map(|(k, v)| Some((k, T::parse(v)?)))
            .collect()
    }
}
