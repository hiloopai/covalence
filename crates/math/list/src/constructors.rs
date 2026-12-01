//! Ordinary polymorphic constructor bodies over the current primitive List.
//!
//! These checked schemes share definition identities across type instances.
//! An instantiated constant and a typed compact literal occupy separate term
//! domains; neither naming a CID nor building syntax provides theorem authority.

use covalence_math_hol::{function_type, variable};
use serde_json::{Value, json};

use crate::{cons, lambda, list, list_type, special};

/// Empty's closed polymorphic body, `[] : List A`.
pub fn empty_body(element: &Value) -> Value {
    list(element, &[])
}

/// Cons's closed polymorphic body, `λx xs. cons x xs`.
pub fn cons_body(element: &Value) -> Value {
    let x = variable("x", element);
    let xs = variable("xs", &list_type(element));
    lambda(&x, &lambda(&xs, &cons(&x, &xs)))
}

/// Explicitly instantiated ordinary empty scheme, retaining its shared CID.
pub fn empty_symbol(element: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":special::EMPTY_DEF_CID.to_string()},"tys":[element],"ty":list_type(element)})
}

/// Explicitly instantiated ordinary cons scheme, distinct from primitive syntax.
pub fn cons_symbol(element: &Value) -> Value {
    let list = list_type(element);
    json!({"$type":"vc.cov.tm#const","def":{"$link":special::CONS_DEF_CID.to_string()},"tys":[element],"ty":function_type(element,&function_type(&list,&list))})
}

#[cfg(test)]
mod tests;
