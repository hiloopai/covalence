use std::collections::BTreeMap;

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Blake3, Codec, Fact};
use covalence_lib_data::Bytes;

use crate::{Cid, Error, Result, Value, invalid, require};

/// Encode and store data. This confers no theorem authority.
pub fn intern(cas: &dyn Cas, value: &Value) -> Result<Cid> {
    let fact = Fact::<Blake3>::of(value.encode()?.into())
        .widen::<Bdasl>()
        .with_codec(Codec::Drisl.code())?;
    let cid: Cid = (*fact.claim()).into();
    require(
        cas.put_fact(fact.widen())?.same_multihash(&cid),
        "store returned a different content key",
    )?;
    Ok(cid)
}

/// Authenticate a requested DRISL block and reject a noncanonical encoding.
pub fn read(cas: &dyn Cas, cid: Cid) -> Result<(Bytes, Value)> {
    read_with_limit(cas, cid, 16 * 1024 * 1024)
}

/// Authenticate canonical DRISL with a byte budget before decoding.
/// The default [`read`] budget is 16 MiB; exceeding it proves nothing.
pub fn read_with_limit(cas: &dyn Cas, cid: Cid, max_bytes: usize) -> Result<(Bytes, Value)> {
    let _: Cid<Bdasl> = cid.try_into()?;
    require(cid.codec() == Codec::Drisl.code(), "expected a DRISL CID")?;
    let fact = cas
        .get_fact(&cid)?
        .ok_or(Error::Missing { cid })?
        .cast::<Bdasl>()?;
    if fact.bytes().len() > max_bytes {
        return Err(Error::Limit);
    }
    let value = Value::from_fact(&fact)?;
    require(
        value.encode()?.as_slice() == fact.bytes().as_ref(),
        "block is not canonical DRISL",
    )?;
    Ok((fact.bytes().clone(), value))
}

pub(crate) fn object<const N: usize>(tag: &str, fields: [(&str, Value); N]) -> Value {
    let mut map = BTreeMap::from([("$type".into(), Value::String(tag.into()))]);
    map.extend(fields.into_iter().map(|(key, value)| (key.into(), value)));
    Value::Map(map)
}

pub(crate) fn tag(value: &Value) -> Result<&str> {
    let Value::Map(fields) = value else {
        return Err(invalid("expected a tagged map"));
    };
    let Value::String(tag) = field(fields, "$type")? else {
        return Err(invalid("$type must be text"));
    };
    Ok(tag)
}

pub(crate) fn record<'a>(
    value: &'a Value,
    expected: &str,
    allowed: &[&str],
) -> Result<&'a BTreeMap<String, Value>> {
    require(tag(value)? == expected, format!("expected {expected}"))?;
    let Value::Map(fields) = value else {
        unreachable!()
    };
    require(
        fields
            .keys()
            .all(|key| key == "$type" || key == "meta" || allowed.contains(&key.as_str())),
        "unexpected record field",
    )?;
    Ok(fields)
}

pub(crate) fn field<'a>(fields: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value> {
    fields
        .get(key)
        .ok_or_else(|| invalid(format!("missing field {key}")))
}

pub(crate) fn list(value: &Value) -> Result<&[Value]> {
    let Value::List(values) = value else {
        return Err(invalid("expected a list"));
    };
    Ok(values)
}

pub(crate) fn text(value: &Value) -> Result<&str> {
    let Value::String(value) = value else {
        return Err(invalid("expected text"));
    };
    Ok(value)
}

pub(crate) fn link(value: &Value) -> Result<Cid> {
    let Value::Link(cid) = value else {
        return Err(invalid("expected a CID link"));
    };
    Ok((*cid).into())
}

pub(crate) fn cid_value(cid: Cid) -> Value {
    Value::Link(cid.cast().expect("checked BDASL CID"))
}
