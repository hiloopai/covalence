use std::collections::BTreeMap;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::{DecodeProfile, MAX_DEPTH, Value};
use js_sys::{Array, Object, Reflect, Uint8Array, WeakSet};
use wasm_bindgen::{JsCast, prelude::*};

use crate::{MAX_LEN, errors};

#[wasm_bindgen(typescript_custom_section)]
const DASL: &str = r#"
export type DecodeProfile = "lenient" | "bdasl" | "strict";
export type DaslLink = { "/": string };
export type DaslValue = null | boolean | number | bigint | Uint8Array | string
  | DaslValue[] | { [key: string]: DaslValue } | DaslLink;
"#;

thread_local! {
    // A decoded literal map can have the same shape as a link.
    static LITERAL_MAPS: WeakSet = WeakSet::new();
}

fn link(text: &str) -> Option<Cid<Bdasl>> {
    text.parse().ok()
}

pub(crate) fn object(fields: impl IntoIterator<Item = (&'static str, JsValue)>) -> Object {
    let result = Object::new();
    for (key, value) in fields {
        set(&result, key, &value);
    }
    result
}

pub(crate) fn set(result: &Object, key: &str, value: &JsValue) {
    // Define an own data property even when the key is "__proto__".
    let descriptor = Object::new();
    for (field, value) in [
        ("value", value.clone()),
        ("writable", true.into()),
        ("enumerable", true.into()),
        ("configurable", true.into()),
    ] {
        let _ = Reflect::set(&descriptor, &field.into(), &value);
    }
    Object::define_property(result, &key.into(), &descriptor);
}

pub(crate) fn get(input: &JsValue, key: &str) -> Result<JsValue, JsValue> {
    Reflect::get(input, &key.into()).map_err(|cause| {
        errors::error(
            errors::Code::Invalid,
            "could not read property",
            Some(cause),
        )
    })
}

pub(crate) fn bytes(value: &JsValue) -> Result<Vec<u8>, JsValue> {
    value
        .dyn_ref::<Uint8Array>()
        .map(Uint8Array::to_vec)
        .ok_or_else(|| errors::invalid("expected Uint8Array"))
}

pub(crate) fn array(value: &JsValue) -> Result<&Array, JsValue> {
    if Array::is_array(value) {
        Ok(value.unchecked_ref())
    } else {
        Err(errors::invalid("expected an array"))
    }
}

pub(crate) fn exact_number(value: u64) -> Result<f64, JsValue> {
    if value > MAX_LEN {
        return Err(errors::invalid(
            "count exceeds the JavaScript safe integer limit",
        ));
    }
    Ok(value as f64)
}

pub(crate) fn option(options: &JsValue, key: &str) -> Result<Option<JsValue>, JsValue> {
    if options.is_undefined() || options.is_null() {
        return Ok(None);
    }
    if !options.is_object() || Array::is_array(options) {
        return Err(errors::invalid("expected an options object"));
    }
    let value = get(options, key)?;
    Ok((!value.is_undefined()).then_some(value))
}

pub(crate) fn limit(options: &JsValue, key: &str, default: usize) -> Result<usize, JsValue> {
    option(options, key)?.map_or(Ok(default), |value| {
        value
            .as_f64()
            .and_then(crate::whole)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| errors::invalid("expected a nonnegative 32-bit integer limit"))
    })
}

pub(crate) fn text_option(options: &JsValue, key: &str) -> Result<Option<String>, JsValue> {
    option(options, key)?
        .map(|value| {
            value
                .as_string()
                .ok_or_else(|| errors::invalid("expected a string option"))
        })
        .transpose()
}

pub(crate) fn from_js(value: &JsValue) -> Result<Value, JsValue> {
    convert(value, 0)
}

fn convert(value: &JsValue, depth: usize) -> Result<Value, JsValue> {
    let invalid = || errors::invalid("expected a DASL value");
    if value.is_null() {
        return Ok(Value::Null);
    }
    if let Some(value) = value.as_bool() {
        return Ok(Value::Bool(value));
    }
    if let Some(n) = value.as_f64() {
        if n.fract() != 0.0 || n.abs() > MAX_LEN as f64 {
            return Err(errors::invalid("expected a safe integer or bigint"));
        }
        return Ok(Value::Integer(n as i64));
    }
    if value.is_bigint() {
        return i64::try_from(value.clone())
            .map(Value::Integer)
            .map_err(|_| errors::invalid("bigint is outside the signed 64-bit range"));
    }
    if let Some(text) = value.as_string() {
        if JsValue::from_str(&text) != *value {
            return Err(errors::invalid("string contains an unpaired surrogate"));
        }
        return Ok(Value::String(text));
    }
    if let Some(value) = value.dyn_ref::<Uint8Array>() {
        return Ok(Value::Bytes(value.to_vec().into()));
    }
    if depth >= MAX_DEPTH {
        return Err(errors::invalid("DASL nesting limit exceeded"));
    }
    if Array::is_array(value) {
        let items = array(value)?;
        return (0..items.length())
            .map(|index| {
                let item = Reflect::get(value, &index.into())?;
                convert(&item, depth + 1)
            })
            .collect::<Result<_, _>>()
            .map(Value::List);
    }
    let value: &Object = value.dyn_ref().ok_or_else(invalid)?;
    let prototype = Reflect::get_prototype_of(value).map_err(|cause| {
        errors::error(
            errors::Code::Invalid,
            "could not read object prototype",
            Some(cause),
        )
    })?;
    if !JsValue::from(prototype.clone()).is_null()
        && prototype != Object::get_prototype_of(&Object::new())
    {
        return Err(invalid());
    }
    let keys = Object::keys(value);
    if keys.length() == 1
        && keys.get(0).as_string().as_deref() == Some("/")
        && let Some(text) = get(value, "/")?.as_string()
        && let Some(cid) = link(&text)
        && !LITERAL_MAPS.with(|maps| maps.has(value))
    {
        return Ok(Value::Link(cid));
    }
    let mut entries = BTreeMap::new();
    for key in keys.iter() {
        let text = key.as_string().ok_or_else(invalid)?;
        if JsValue::from_str(&text) != key {
            return Err(errors::invalid("map key contains an unpaired surrogate"));
        }
        entries.insert(text.clone(), convert(&get(value, &text)?, depth + 1)?);
    }
    Ok(Value::Map(entries))
}

pub(crate) fn to_js(value: &Value) -> JsValue {
    match value {
        Value::Null => JsValue::NULL,
        Value::Bool(value) => (*value).into(),
        Value::Integer(value) if value.unsigned_abs() <= MAX_LEN => (*value as f64).into(),
        Value::Integer(value) => (*value).into(),
        Value::Bytes(value) => Uint8Array::from(value.as_ref()).into(),
        Value::String(value) => value.as_str().into(),
        Value::List(items) => items.iter().map(to_js).collect::<Array>().into(),
        Value::Map(entries) => {
            let result = Object::new();
            for (key, value) in entries {
                set(&result, key, &to_js(value));
            }
            if entries.len() == 1
                && let Some(Value::String(text)) = entries.get("/")
                && link(text).is_some()
            {
                LITERAL_MAPS.with(|maps| maps.add(&result));
            }
            result.into()
        }
        Value::Link(cid) => object([("/", cid.to_string().into())]).into(),
    }
}

pub(crate) fn links(value: &Value) -> Array {
    fn collect(value: &Value, out: &Array) {
        match value {
            Value::Link(cid) => {
                out.push(&cid.to_string().into());
            }
            Value::Map(entries) => entries.values().for_each(|item| collect(item, out)),
            Value::List(items) => items.iter().for_each(|item| collect(item, out)),
            _ => {}
        }
    }
    let result = Array::new();
    collect(value, &result);
    result
}

/// Decode canonical DRISL bytes using the given profile (BDASL by default).
#[wasm_bindgen(js_name = decodeDrisl, unchecked_return_type = "DaslValue")]
pub fn decode_drisl(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] bytes: &[u8],
    #[wasm_bindgen(unchecked_optional_param_type = "DecodeProfile")] profile: Option<String>,
) -> Result<JsValue, JsValue> {
    let profile = match profile.as_deref() {
        None | Some("bdasl") => DecodeProfile::Bdasl,
        Some("strict") => DecodeProfile::Strict,
        Some("lenient") => DecodeProfile::Lenient,
        _ => return Err(errors::invalid("unknown DRISL decode profile")),
    };
    let value = Value::decode_with_profile(bytes, profile)
        .map_err(|error| errors::invalid(&error.to_string()))?;
    Ok(to_js(&value))
}

/// Encode a JavaScript DASL value as canonical BDASL bytes.
#[wasm_bindgen(js_name = encodeDrisl)]
pub fn encode_drisl(
    #[wasm_bindgen(unchecked_param_type = "DaslValue")] value: JsValue,
) -> Result<Vec<u8>, JsValue> {
    from_js(&value)?
        .encode()
        .map_err(|error| errors::invalid(&error.to_string()))
}
