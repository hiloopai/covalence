//! The DRISL encoding of a receipt.
//!
//! A receipt is a BDASL record with the fields of [`Receipt`]. The `$type`
//! identifies its filesystem profile family, and an absent overlay is `null`.

use std::collections::BTreeMap;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;

use crate::{Closure, DurabilityClass, Error, Overlay, Receipt, WorkspaceId};

/// The `$type` of a receipt record.
pub const RECEIPT_TYPE: &str = "vc.cov.ws.x1.receipt";

/// The `$type` of a timestamp-profile receipt record.
pub const TIMESTAMP_RECEIPT_TYPE: &str = "vc.cov.ws.x2.receipt";

fn receipt_type(profile: covalence_cas_vfs::Profile) -> &'static str {
    if profile.has_modes() {
        "vc.cov.ws.x3.receipt"
    } else if profile == covalence_cas_vfs::Profile::TIMESTAMPS_32K {
        "vc.cov.ws.x2.receipt.c15.f10"
    } else if profile.has_timestamps() {
        TIMESTAMP_RECEIPT_TYPE
    } else {
        RECEIPT_TYPE
    }
}

fn int(value: u64) -> Result<Value, Error> {
    Ok(Value::Integer(i64::try_from(value).map_err(|_| {
        Error::Invalid {
            reason: "a receipt number does not fit a DASL integer",
        }
    })?))
}

fn overlay(overlay: Option<Overlay>) -> Value {
    match overlay {
        None => Value::Null,
        Some(Overlay { basis, delta }) => Value::Map(BTreeMap::from([
            ("basis".to_owned(), Value::Link(basis)),
            ("delta".to_owned(), Value::Link(delta)),
        ])),
    }
}

/// A closure statement as a DRISL map with a `kind`.
pub(crate) fn closure_value(closure: &Closure) -> Result<Value, Error> {
    let text = |value: &str| Value::String(value.to_owned());
    Ok(Value::Map(match closure {
        Closure::Local {
            copied_blocks,
            copied_bytes,
        } => BTreeMap::from([
            ("kind".to_owned(), text("local")),
            ("copied_blocks".to_owned(), int(*copied_blocks)?),
            ("copied_bytes".to_owned(), int(*copied_bytes)?),
        ]),
        Closure::RetainedBasis { claim } => BTreeMap::from([
            ("kind".to_owned(), text("retained-basis")),
            ("claim".to_owned(), text(claim)),
        ]),
        Closure::Hosted => BTreeMap::from([("kind".to_owned(), text("hosted"))]),
    }))
}

/// The closure statement in `value`.
pub(crate) fn closure_from(value: Value) -> Result<Closure, Error> {
    let corrupt = || Error::Corrupt {
        reason: "receipt record: closure".into(),
    };
    let Value::Map(mut map) = value else {
        return Err(corrupt());
    };
    let mut number = |key: &str| match map.remove(key) {
        Some(Value::Integer(n)) if n >= 0 => Ok(n as u64),
        _ => Err(corrupt()),
    };
    let copied = (number("copied_blocks"), number("copied_bytes"));
    match map.remove("kind") {
        Some(Value::String(kind)) if kind == "local" => Ok(Closure::Local {
            copied_blocks: copied.0?,
            copied_bytes: copied.1?,
        }),
        Some(Value::String(kind)) if kind == "retained-basis" => match map.remove("claim") {
            Some(Value::String(claim)) => Ok(Closure::RetainedBasis { claim }),
            _ => Err(corrupt()),
        },
        Some(Value::String(kind)) if kind == "hosted" => Ok(Closure::Hosted),
        _ => Err(corrupt()),
    }
}

/// The DRISL bytes of `receipt`.
pub fn encode(receipt: &Receipt) -> Result<Vec<u8>, Error> {
    let durability = match receipt.durability {
        DurabilityClass::LocalJournal => "local-journal",
        DurabilityClass::LocalDeltaOnRetainedBasis => "local-delta-on-retained-basis",
        DurabilityClass::Hosted => "hosted",
    };
    let record = BTreeMap::from([
        (
            "$type".to_owned(),
            Value::String(receipt_type(receipt.profile).to_owned()),
        ),
        (
            "workspace".to_owned(),
            Value::Bytes(Bytes::copy_from_slice(&receipt.workspace.0)),
        ),
        (
            "request".to_owned(),
            Value::Bytes(Bytes::copy_from_slice(&receipt.request_id)),
        ),
        (
            "profile".to_owned(),
            Value::String(receipt.profile.to_string()),
        ),
        ("tree".to_owned(), Value::Link(receipt.tree)),
        ("origin".to_owned(), overlay(receipt.origin)),
        ("previous".to_owned(), overlay(receipt.previous)),
        ("cut".to_owned(), int(receipt.cut)?),
        (
            "previous_version".to_owned(),
            int(receipt.previous_version)?,
        ),
        ("version".to_owned(), int(receipt.version)?),
        (
            "durability".to_owned(),
            Value::String(durability.to_owned()),
        ),
        ("pin".to_owned(), Value::String(receipt.pin.clone())),
        ("closure".to_owned(), closure_value(&receipt.closure)?),
    ]);
    Value::Map(record)
        .encode_with_profile(DecodeProfile::Bdasl)
        .map_err(|_| Error::Invalid {
            reason: "a receipt cannot be encoded",
        })
}

/// The receipt in DRISL `bytes`.
pub fn decode(bytes: &[u8]) -> Result<Receipt, Error> {
    let corrupt = |what: &str| Error::Corrupt {
        reason: format!("receipt record: {what}"),
    };
    let Ok(Value::Map(mut record)) = Value::decode(bytes) else {
        return Err(corrupt("not a DRISL map"));
    };
    let mut take = |key: &str| record.remove(key).ok_or_else(|| corrupt(key));
    let kind = take("$type")?;
    let id16 = |value: Value, what: &str| -> Result<[u8; 16], Error> {
        match value {
            Value::Bytes(bytes) => bytes.as_ref().try_into().map_err(|_| corrupt(what)),
            _ => Err(corrupt(what)),
        }
    };
    let link = |value: Value, what: &str| -> Result<Cid<Bdasl>, Error> {
        match value {
            Value::Link(cid) => Ok(cid),
            _ => Err(corrupt(what)),
        }
    };
    let number = |value: Value, what: &str| -> Result<u64, Error> {
        match value {
            Value::Integer(n) if n >= 0 => Ok(n as u64),
            _ => Err(corrupt(what)),
        }
    };
    let overlay = |value: Value, what: &str| -> Result<Option<Overlay>, Error> {
        match value {
            Value::Null => Ok(None),
            Value::Map(mut pair) => Ok(Some(Overlay {
                basis: link(pair.remove("basis").ok_or_else(|| corrupt(what))?, what)?,
                delta: link(pair.remove("delta").ok_or_else(|| corrupt(what))?, what)?,
            })),
            _ => Err(corrupt(what)),
        }
    };
    let text = |value: Value, what: &str| -> Result<String, Error> {
        match value {
            Value::String(text) => Ok(text),
            _ => Err(corrupt(what)),
        }
    };
    let workspace = WorkspaceId(id16(take("workspace")?, "workspace")?);
    let request_id = id16(take("request")?, "request")?;
    let profile = text(take("profile")?, "profile")?
        .parse()
        .map_err(|_| corrupt("profile"))?;
    if kind != Value::String(receipt_type(profile).to_owned()) {
        return Err(corrupt("$type/profile pair"));
    }
    let tree = link(take("tree")?, "tree")?;
    let origin = overlay(take("origin")?, "origin")?;
    let previous = overlay(take("previous")?, "previous")?;
    let cut = number(take("cut")?, "cut")?;
    let previous_version = number(take("previous_version")?, "previous_version")?;
    let version = number(take("version")?, "version")?;
    let durability = match text(take("durability")?, "durability")?.as_str() {
        "local-journal" => DurabilityClass::LocalJournal,
        "local-delta-on-retained-basis" => DurabilityClass::LocalDeltaOnRetainedBasis,
        "hosted" => DurabilityClass::Hosted,
        _ => return Err(corrupt("durability")),
    };
    let pin = text(take("pin")?, "pin")?;
    let closure = closure_from(take("closure")?)?;
    Ok(Receipt {
        workspace,
        request_id,
        profile,
        tree,
        origin,
        previous,
        cut,
        previous_version,
        version,
        durability,
        pin,
        closure,
    })
}
