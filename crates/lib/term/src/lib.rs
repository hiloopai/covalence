//! Canonical binder spelling for serialized Covalence terms.
//!
//! This module transforms syntax only. It does not check term types, authenticate
//! bytes, load definitions, or establish a proposition. The kernel must still
//! decode and validate every term before an inference can use it.

#![deny(missing_docs)]

use std::{borrow::Cow, collections::BTreeSet};

use covalence_lib_dasl::Value;

/// Canonicalize the bound variables of one named, typed term.
///
/// Binders use `_b0`, `_b1`, ... by lexical depth, with apostrophes appended to
/// avoid every free-variable name in the term. Occurrences resolve to the
/// nearest binder with the same original name **and type**. Free variables and
/// type annotations retain their exact identities. The optional `meta` field
/// on mathematical term/type records is erased, as in the checked decoder.
/// Lambda, universal and
/// Hilbert-selection binders share the same lexical scoping rule.
///
/// Apply this to a complete term, rather than independently to its subterms or
/// to a record containing several terms: freshness is relative to that term's
/// free variables. Definition, judgment and certificate wrappers are separate
/// wire domains and should canonicalize each term field individually.
///
/// Apart from metadata erasure, malformed variable/binder records are preserved
/// for the checked decoder to reject; this spelling operation never makes
/// untrusted syntax valid. Original display spellings can be retained separately
/// from the canonical wire value.
#[must_use]
pub fn canonicalize(value: &Value) -> Value {
    // Kernel-built terms carry no metadata; avoid copying them to erase none.
    let value = if has_metadata(value) {
        Cow::Owned(without_metadata(value))
    } else {
        Cow::Borrowed(value)
    };
    let mut free_names = BTreeSet::new();
    collect_free_names(&value, &mut Vec::new(), &mut free_names);
    rewrite(&value, &mut Vec::new(), &free_names)
}

/// Whether [`without_metadata`] would remove any field.
fn has_metadata(value: &Value) -> bool {
    match value {
        Value::List(items) => items.iter().any(has_metadata),
        Value::Map(fields) => {
            (erases_metadata(value) && fields.contains_key("meta"))
                || fields.values().any(has_metadata)
        }
        _ => false,
    }
}

/// Whether a record is term or type syntax, whose `meta` field is erased.
fn erases_metadata(value: &Value) -> bool {
    tag(value).is_some_and(|tag| tag.starts_with("vc.cov.tm#") || tag.starts_with("vc.cov.ty#"))
}

fn without_metadata(value: &Value) -> Value {
    match value {
        Value::List(items) => Value::List(items.iter().map(without_metadata).collect()),
        Value::Map(fields) => {
            let mathematical = erases_metadata(value);
            Value::Map(
                fields
                    .iter()
                    .filter(|(key, _)| !(mathematical && key.as_str() == "meta"))
                    .map(|(key, field)| (key.clone(), without_metadata(field)))
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}

fn tag(value: &Value) -> Option<&str> {
    let Value::Map(fields) = value else {
        return None;
    };
    match fields.get("$type") {
        Some(Value::String(tag)) => Some(tag),
        _ => None,
    }
}

fn variable_name(value: &Value) -> Option<&str> {
    let Value::Map(fields) = value else {
        return None;
    };
    if tag(value) != Some("vc.cov.tm#var") || fields.len() != 3 || !fields.contains_key("ty") {
        return None;
    }
    match fields.get("name") {
        Some(Value::String(name)) if !name.is_empty() => Some(name),
        _ => None,
    }
}

fn is_binder(value: &Value) -> bool {
    matches!(
        tag(value),
        Some("vc.cov.tm#lambda" | "vc.cov.tm#forall" | "vc.cov.tm#select")
    )
}

fn binder(value: &Value) -> Option<(&Value, &Value)> {
    let Value::Map(fields) = value else {
        return None;
    };
    if !is_binder(value) || fields.len() != 3 {
        return None;
    }
    let var = fields.get("var")?;
    variable_name(var)?;
    Some((var, fields.get("body")?))
}

fn collect_free_names<'a>(
    value: &'a Value,
    bound: &mut Vec<&'a Value>,
    free: &mut BTreeSet<String>,
) {
    if tag(value) == Some("vc.cov.tm#var") {
        if let Some(name) = variable_name(value)
            && !bound.contains(&value)
        {
            free.insert(name.to_owned());
        }
    } else if is_binder(value) {
        if let Some((var, body)) = binder(value) {
            bound.push(var);
            collect_free_names(body, bound, free);
            bound.pop();
        }
    } else {
        match value {
            Value::List(items) => {
                for item in items {
                    collect_free_names(item, bound, free);
                }
            }
            Value::Map(fields) => {
                for field in fields.values() {
                    collect_free_names(field, bound, free);
                }
            }
            _ => {}
        }
    }
}

fn rewrite(value: &Value, bound: &mut Vec<(Value, Value)>, free: &BTreeSet<String>) -> Value {
    if tag(value) == Some("vc.cov.tm#var") {
        return bound
            .iter()
            .rev()
            .find(|(original, _)| original == value)
            .map(|(_, canonical)| canonical.clone())
            .unwrap_or_else(|| value.clone());
    }
    if is_binder(value) {
        let Some((var, body)) = binder(value) else {
            return value.clone();
        };
        let mut name = format!("_b{}", bound.len());
        while free.contains(&name) {
            name.push('\'');
        }
        let mut canonical = var.clone();
        let Value::Map(fields) = &mut canonical else {
            unreachable!("binder() checked the variable record")
        };
        fields.insert("name".into(), Value::String(name));
        bound.push((var.clone(), canonical.clone()));
        let mut body = Some(rewrite(body, bound, free));
        bound.pop();
        let Value::Map(fields) = value else {
            unreachable!("binder() checked the binder record")
        };
        // Copy the tag but not the old variable and body, which are replaced.
        let mut canonical = Some(canonical);
        return Value::Map(
            fields
                .iter()
                .map(|(key, field)| {
                    let replaced = match key.as_str() {
                        "var" => canonical.take(),
                        "body" => body.take(),
                        _ => None,
                    };
                    (key.clone(), replaced.unwrap_or_else(|| field.clone()))
                })
                .collect(),
        );
    }
    match value {
        Value::List(items) => Value::List(
            items
                .iter()
                .map(|item| rewrite(item, bound, free))
                .collect(),
        ),
        Value::Map(fields) => Value::Map(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), rewrite(field, bound, free)))
                .collect(),
        ),
        _ => value.clone(),
    }
}
