//! Finite lists as an ordinary parameterized typedef over the new Nat.
//!
//! The source is the graph space `Nat -> A -> Bool`. The representation
//! predicate is directly least closed under an empty graph and a successor
//! shift defined by the derived generic Nat recursor. Proofs are ordinary HOL
//! certificates, with an actual empty-membership witness for the typedef.
//! No primitive List syntax or datatype/induction inference is used here.

use crate::nat_foundation::proof::{Proof, Writer};
use crate::typedef::{TypedefProofs, application, lambda};
use crate::{
    Hol, NamedProof, all, bool_type, equal, forall, function_type, imp, type_variable, variable,
};
use serde_json::{Value, json};

pub mod representation;
pub mod special;

use representation::{closed_condition, construct, predicate_at};
pub use representation::{constructor_type, graph_at, raw_cons_body, raw_empty_body, source_type};

fn generic_element() -> Value {
    type_variable("A")
}
fn scheme(cid: special::Cid, element: &Value, ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid.to_string()},"tys":[element],"ty":ty})
}

/// Installed ordinary empty-graph scheme; all instances share one definition.
pub fn raw_empty(element: &Value) -> Value {
    scheme(special::RAW_EMPTY_DEF_CID, element, &source_type(element))
}
/// Installed ordinary graph-shift constructor scheme.
pub fn raw_cons(element: &Value) -> Value {
    scheme(
        special::RAW_CONS_DEF_CID,
        element,
        &constructor_type(element),
    )
}
/// Apply the graph constructor at an explicit checked element type.
pub fn raw_prepend(element: &Value, head: &Value, tail: &Value) -> Value {
    construct(element, &raw_cons(element), head, tail)
}
/// The direct least closed predicate, using installed constructor identities.
pub fn representation_predicate(element: &Value) -> Value {
    representation::least_predicate(element, &raw_empty(element), &raw_cons(element))
}
/// Closed, alpha-canonical, unary typedef descriptor.
pub fn descriptor() -> Value {
    crate::canonical_syntax(
        &json!({"$type":"vc.cov.def#typedef","name":"List","params":["A"],"predicate":representation_predicate(&generic_element())}),
    )
}
/// A new List instance, distinct from the existing primitive List constructor.
pub fn list_type(element: &Value) -> Value {
    json!({"$type":"vc.cov.ty#app","op":{"$link":special::LIST_TYPE_CID.to_string()},"arity":1,"args":[element]})
}
/// Generic ordinary abstraction declaration inferred by the typedef rule.
pub fn abs_declaration() -> Value {
    let element = generic_element();
    json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{}:abs",special::LIST_TYPE_CID.to_string()),"params":["A"],"ty":function_type(&source_type(&element),&list_type(&element))})
}
/// Generic ordinary representation declaration inferred by the typedef rule.
pub fn rep_declaration() -> Value {
    let element = generic_element();
    json!({"$type":"vc.cov.def#schemeDecl","name":format!("typedef:{}:rep",special::LIST_TYPE_CID.to_string()),"params":["A"],"ty":function_type(&list_type(&element),&source_type(&element))})
}
/// Authenticated scheme instance; the address supplies no representation law.
pub fn abstraction(element: &Value) -> Value {
    scheme(
        special::LIST_ABS_CID,
        element,
        &function_type(&source_type(element), &list_type(element)),
    )
}
/// Authenticated representation scheme instance.
pub fn representation(element: &Value) -> Value {
    scheme(
        special::LIST_REP_CID,
        element,
        &function_type(&list_type(element), &source_type(element)),
    )
}
fn abs(element: &Value, graph: &Value) -> Value {
    application(&abstraction(element), graph, &list_type(element))
}
fn rep(element: &Value, list: &Value) -> Value {
    application(&representation(element), list, &source_type(element))
}
/// Closed generic empty constructor body.
pub fn empty_body(element: &Value) -> Value {
    abs(element, &raw_empty(element))
}
/// Closed generic cons constructor body.
pub fn cons_body(element: &Value) -> Value {
    let head = variable("x", element);
    let tail = variable("xs", &list_type(element));
    lambda(
        &head,
        &lambda(
            &tail,
            &abs(element, &raw_prepend(element, &head, &rep(element, &tail))),
        ),
    )
}
/// Installed ordinary empty constructor, carrying its actual type instance.
pub fn empty(element: &Value) -> Value {
    scheme(special::EMPTY_DEF_CID, element, &list_type(element))
}
/// Installed ordinary cons constructor.
pub fn constructor(element: &Value) -> Value {
    let list = list_type(element);
    scheme(
        special::CONS_DEF_CID,
        element,
        &function_type(element, &function_type(&list, &list)),
    )
}
/// A constructor application; compact literal interpretation is a separate law.
pub fn cons(element: &Value, head: &Value, tail: &Value) -> Value {
    let list = list_type(element);
    application(
        &application(&constructor(element), head, &function_type(&list, &list)),
        tail,
        &list,
    )
}
fn member(element: &Value, graph: &Value) -> Value {
    predicate_at(&representation_predicate(element), graph)
}
fn source_closed(element: &Value, predicate: &Value) -> Value {
    closed_condition(element, predicate, &raw_empty(element), &raw_cons(element))
}
fn list_closed(element: &Value, predicate: &Value) -> Value {
    let head = variable("x", element);
    let tail = variable("xs", &list_type(element));
    all(&[
        predicate_at(predicate, &empty(element)),
        forall(
            &head,
            &forall(
                &tail,
                &imp(
                    &predicate_at(predicate, &tail),
                    &predicate_at(predicate, &cons(element, &head, &tail)),
                ),
            ),
        ),
    ])
}
fn abs_rep_statement(element: &Value) -> Value {
    let list = variable("xs", &list_type(element));
    forall(
        &list,
        &equal(&[abs(element, &rep(element, &list)), list.clone()]),
    )
}
fn rep_abs_statement(element: &Value) -> Value {
    let graph = variable("r", &source_type(element));
    forall(
        &graph,
        &equal(&[
            member(element, &graph),
            equal(&[rep(element, &abs(element, &graph)), graph.clone()]),
        ]),
    )
}

/// Complete ordinary syntax dependencies; inserting them proves no law.
pub fn syntax_values() -> Vec<(special::Cid, Value)> {
    let element = generic_element();
    let declaration = |body| {
        crate::canonical_syntax(
            &json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":body}),
        )
    };
    vec![
        (
            special::RAW_EMPTY_DEF_CID,
            declaration(raw_empty_body(&element)),
        ),
        (
            special::RAW_CONS_DEF_CID,
            declaration(raw_cons_body(&element)),
        ),
        (special::LIST_TYPE_CID, descriptor()),
        (special::LIST_ABS_CID, abs_declaration()),
        (special::LIST_REP_CID, rep_declaration()),
        (special::EMPTY_DEF_CID, declaration(empty_body(&element))),
        (special::CONS_DEF_CID, declaration(cons_body(&element))),
    ]
}

/// Exact generic statements for the first representation/induction checkpoint.
/// Raw constructor injectivity and recursion are subsequent derived laws.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let element = generic_element();
    let head = variable("x", &element);
    let graph = variable("r", &source_type(&element));
    let predicate = variable("P", &function_type(&source_type(&element), &bool_type()));
    let list = variable("xs", &list_type(&element));
    let list_predicate = variable("P", &function_type(&list_type(&element), &bool_type()));
    vec![
        (
            "list_rep_empty".into(),
            member(&element, &raw_empty(&element)),
        ),
        (
            "list_rep_cons".into(),
            forall(
                &head,
                &forall(
                    &graph,
                    &imp(
                        &member(&element, &graph),
                        &member(&element, &raw_prepend(&element, &head, &graph)),
                    ),
                ),
            ),
        ),
        (
            "list_rep_least".into(),
            forall(
                &predicate,
                &imp(
                    &source_closed(&element, &predicate),
                    &forall(
                        &graph,
                        &imp(&member(&element, &graph), &predicate_at(&predicate, &graph)),
                    ),
                ),
            ),
        ),
        ("list_abs_rep".into(), abs_rep_statement(&element)),
        ("list_rep_abs".into(), rep_abs_statement(&element)),
        (
            "list_rep_membership".into(),
            forall(&list, &member(&element, &rep(&element, &list))),
        ),
        (
            "list_empty_definition".into(),
            equal(&[empty(&element), empty_body(&element)]),
        ),
        (
            "list_cons_definition".into(),
            equal(&[constructor(&element), cons_body(&element)]),
        ),
        (
            "list_induction".into(),
            forall(
                &list_predicate,
                &imp(
                    &list_closed(&element, &list_predicate),
                    &forall(&list, &predicate_at(&list_predicate, &list)),
                ),
            ),
        ),
    ]
}

mod proof;
pub use proof::{constructor_theorems, run_list_constructor_library, run_list_foundation_library};

#[cfg(test)]
mod tests;
