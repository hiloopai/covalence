//! Untrusted raw finite-graph syntax over the Ind-derived Nat.
//!
//! This module is shared with the offline pin generator. It introduces no
//! type, datatype rule, reduction handler, or theorem authority.

use crate::nat_foundation::{nat_type, recursion};
use crate::typedef::{application, lambda};
use crate::{all, bool_type, equal, forall, function_type, imp, variable};
use serde_json::{Value, json};

/// Representation space `Nat -> A -> Bool`.
pub fn source_type(element: &Value) -> Value {
    function_type(&nat_type(), &function_type(element, &bool_type()))
}

/// Type of the raw representation constructor `A -> R_A -> R_A`.
pub fn constructor_type(element: &Value) -> Value {
    let source = source_type(element);
    function_type(element, &function_type(&source, &source))
}

/// The empty graph has no indexed element.
pub fn raw_empty_body(element: &Value) -> Value {
    let index = variable("n", &nat_type());
    let item = variable("a", element);
    lambda(
        &index,
        &lambda(&item, &json!({"$type":"vc.cov.tm#boolLit","value":false})),
    )
}

/// `raw_cons x r 0 a = (a = x)` and
/// `raw_cons x r (succ n) a = r n a`, using generic Bool-valued recursion.
pub fn raw_cons_body(element: &Value) -> Value {
    let item = variable("x", element);
    let tail = variable("r", &source_type(element));
    let index = variable("n", &nat_type());
    let candidate = variable("a", element);
    let ignored = variable("ignored", &bool_type());
    let previous = variable("k", &nat_type());
    let at = graph_at(element, &tail, &previous, &candidate);
    let step = lambda(&ignored, &lambda(&previous, &at));
    let result = recursion::recurse_for(
        &bool_type(),
        &equal(&[candidate.clone(), item.clone()]),
        &step,
        &index,
    );
    lambda(
        &item,
        &lambda(&tail, &lambda(&index, &lambda(&candidate, &result))),
    )
}

/// An indexed relation application; no packed-byte interpretation is assumed.
pub fn graph_at(element: &Value, relation: &Value, index: &Value, item: &Value) -> Value {
    application(
        &application(relation, index, &function_type(element, &bool_type())),
        item,
        &bool_type(),
    )
}

pub(super) fn predicate_at(predicate: &Value, argument: &Value) -> Value {
    application(predicate, argument, &bool_type())
}

pub(super) fn construct(element: &Value, constructor: &Value, item: &Value, tail: &Value) -> Value {
    let source = source_type(element);
    application(
        &application(constructor, item, &function_type(&source, &source)),
        tail,
        &source,
    )
}

/// The exact closure premise for a predicate on raw graphs.
pub fn closed_condition(
    element: &Value,
    predicate: &Value,
    empty: &Value,
    constructor: &Value,
) -> Value {
    let item = variable("x", element);
    let tail = variable("r", &source_type(element));
    all(&[
        predicate_at(predicate, empty),
        forall(
            &item,
            &forall(
                &tail,
                &imp(
                    &predicate_at(predicate, &tail),
                    &predicate_at(predicate, &construct(element, constructor, &item, &tail)),
                ),
            ),
        ),
    ])
}

/// Direct least closed predicate. The caller supplies ordinary constructor
/// syntax; the production wrapper supplies the pinned closed scheme instances.
pub fn least_predicate(element: &Value, empty: &Value, constructor: &Value) -> Value {
    let relation = variable("r", &source_type(element));
    let predicate = variable("P", &function_type(&source_type(element), &bool_type()));
    lambda(
        &relation,
        &forall(
            &predicate,
            &imp(
                &closed_condition(element, &predicate, empty, constructor),
                &predicate_at(&predicate, &relation),
            ),
        ),
    )
}
