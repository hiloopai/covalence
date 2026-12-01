//! Polymorphic primitive recursion derived from Nat induction and HOL choice.
//!
//! Argument order is `e : A`, `f : A -> Nat -> A`, `n : Nat`: the step receives
//! the preceding result before its index, following HOL Light `nums.ml`.
//! Every operation emits ordinary checked certificates. The internal least
//! graph and the public epsilon-selected recursor are conservative definitions;
//! no recursor or induction inference is added to the trusted basis.

use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use serde_json::{Value, json};

use super::proof::{Proof, Writer};
use super::{exists, nat_type, predicate_at, select, suc, zero};
use crate::typedef::{application, lambda};
use crate::{
    Hol, NamedProof, all, bool_type, equal, forall, function_type, imp, not, type_variable,
    variable,
};

/// Pinned conservative least-graph definition; generated offline from its RHS.
pub const GRAPH_DEF_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\x99\xb5\x56\xd8\xa8\x2a\x03\xe9\xe9\x57\xff\xfc\xef\x90\xe5\x98\x72\x1b\x2b\xcb\xf3\x78\x59\xd9\x1c\xc9\xfb\xd5\xe2\x3c\x0a\x30");
/// Pinned generic epsilon-selected recursor definition.
pub const NATREC_DEF_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\x29\xe4\x82\x7a\x30\xb9\x85\x3a\xa6\x5b\x03\xb8\xd0\x4e\x13\x70\x7e\xf4\xd8\xf7\x72\xbc\x10\x02\xdc\x23\x5e\xf0\x76\xa7\xbe\x12");
/// Canonical generic recursor type, separate from definition and term domains.
pub const NATREC_TYPE_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\xc6\xed\xc2\x7d\xf1\x66\x40\x1f\x4d\xc2\xe1\x52\x40\x0c\x92\xeb\x93\xb3\xd2\x32\xb8\x24\xeb\xe9\xde\xe7\x93\xa8\xd5\xe5\x21\x5e");
/// Generic recursor constant term with its explicit result type parameter.
pub const NATREC_TM_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\x84\xd3\x96\x20\x66\x93\xdd\xa3\x8d\x3d\x74\x21\x36\x5b\x7b\x17\x8c\xe9\x57\xe0\x54\xf8\x46\x27\x0f\xc5\x28\xc2\xa6\xd0\xa9\x73");
/// Boolean-result instance of the same recursor definition.
pub const NATREC_BOOL_TM_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\xb7\x95\x4b\x3e\x72\xb2\xce\x16\xaf\x05\x50\x8d\x24\x0d\x30\x18\xfb\xa5\x7b\x02\x91\xf4\xe2\x10\x69\xcb\x34\x88\xe4\xec\xd4\x3d");
/// New-Nat-result instance of the same recursor definition.
pub const NATREC_NAT_TM_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\x71\x62\xec\x6c\x32\x3b\x51\x16\x9b\xca\x50\xf1\xca\xec\xfe\xfe\x50\x62\xe8\x0c\x8c\x0f\xc5\x56\x86\x7d\xbc\x9f\xc2\x98\x94\x9d");

fn a_type() -> Value {
    type_variable("A")
}
fn step_type() -> Value {
    function_type(&a_type(), &function_type(&nat_type(), &a_type()))
}
fn result_function_type() -> Value {
    function_type(&nat_type(), &a_type())
}
fn relation_type() -> Value {
    function_type(&nat_type(), &function_type(&a_type(), &bool_type()))
}
fn graph_type() -> Value {
    function_type(&a_type(), &function_type(&step_type(), &relation_type()))
}
/// The generic recursor's complete type, in the documented argument order.
pub fn recursor_type() -> Value {
    recursor_type_for(&a_type())
}
/// Instantiate the recursor's result type without changing its definition CID.
pub fn recursor_type_for(result: &Value) -> Value {
    let step = function_type(result, &function_type(&nat_type(), result));
    function_type(
        result,
        &function_type(&step, &function_type(&nat_type(), result)),
    )
}
fn scheme(cid: Cid<Bdasl>, ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid.to_string()},"tys":[a_type()],"ty":ty})
}
fn relation_at(r: &Value, n: &Value, a: &Value) -> Value {
    application(
        &application(r, n, &function_type(&a_type(), &bool_type())),
        a,
        &bool_type(),
    )
}
fn next(f: &Value, a: &Value, n: &Value) -> Value {
    application(
        &application(f, a, &function_type(&nat_type(), &a_type())),
        n,
        &a_type(),
    )
}
fn function_at(function: &Value, n: &Value) -> Value {
    application(function, n, &a_type())
}
fn graph_function(e: &Value, f: &Value) -> Value {
    application(
        &application(
            &scheme(GRAPH_DEF_CID, &graph_type()),
            e,
            &function_type(&step_type(), &relation_type()),
        ),
        f,
        &relation_type(),
    )
}
fn graph(e: &Value, f: &Value, n: &Value, a: &Value) -> Value {
    relation_at(&graph_function(e, f), n, a)
}
fn closed_relation(r: &Value, e: &Value, f: &Value) -> Value {
    let n = variable("$graph_n", &nat_type());
    let a = variable("$graph_a", &a_type());
    all(&[
        relation_at(r, &zero(), e),
        forall(
            &n,
            &forall(
                &a,
                &imp(
                    &relation_at(r, &n, &a),
                    &relation_at(r, &suc(&n), &next(f, &a, &n)),
                ),
            ),
        ),
    ])
}
fn graph_formula(e: &Value, f: &Value, n: &Value, a: &Value) -> Value {
    let r = variable("$graph_R", &relation_type());
    forall(&r, &imp(&closed_relation(&r, e, f), &relation_at(&r, n, a)))
}
/// Closed impredicative least-graph RHS, with its sole type parameter `A`.
pub fn graph_body() -> Value {
    let e = variable("$graph_e", &a_type());
    let f = variable("$graph_f", &step_type());
    let n = variable("$graph_index", &nat_type());
    let a = variable("$graph_value", &a_type());
    lambda(
        &e,
        &lambda(&f, &lambda(&n, &lambda(&a, &graph_formula(&e, &f, &n, &a)))),
    )
}
fn laws(e: &Value, f: &Value, function: &Value) -> Value {
    let n = variable("$rec_index", &nat_type());
    all(&[
        equal(&[function_at(function, &zero()), e.clone()]),
        forall(
            &n,
            &equal(&[
                function_at(function, &suc(&n)),
                next(f, &function_at(function, &n), &n),
            ]),
        ),
    ])
}
fn selected_function(e: &Value, f: &Value) -> Value {
    let function = variable("$rec_function", &result_function_type());
    select(&function, &laws(e, f, &function))
}
/// Closed generic recursor RHS, selected after proving recursion existence.
pub fn recursor_body() -> Value {
    let e = variable("$rec_base", &a_type());
    let f = variable("$rec_step", &step_type());
    lambda(&e, &lambda(&f, &selected_function(&e, &f)))
}
/// Installed generic recursor constant; its CID alone supplies no equations.
pub fn recursor() -> Value {
    recursor_for(&a_type())
}
/// Explicit result-type instance of the same authenticated generic recursor.
pub fn recursor_for(result: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":NATREC_DEF_CID.to_string()},"tys":[result],"ty":recursor_type_for(result)})
}
/// Apply a generic recursor to a base, result-first step, and Nat index.
pub fn recurse(e: &Value, f: &Value, n: &Value) -> Value {
    recurse_for(&a_type(), e, f, n)
}
/// Apply an explicit result-type instance in base, result-first step, index order.
pub fn recurse_for(result: &Value, e: &Value, f: &Value, n: &Value) -> Value {
    let step = function_type(result, &function_type(&nat_type(), result));
    let function = function_type(&nat_type(), result);
    application(
        &application(
            &application(&recursor_for(result), e, &function_type(&step, &function)),
            f,
            &function,
        ),
        n,
        result,
    )
}
/// Explicit conservative definition dependencies of the recursion library.
pub fn definition_values() -> Vec<(Cid<Bdasl>, Value)> {
    vec![
        (
            GRAPH_DEF_CID,
            json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":graph_body()}),
        ),
        (
            NATREC_DEF_CID,
            json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":recursor_body()}),
        ),
    ]
}
/// Canonical type identity of the generic recursor.
pub fn type_values() -> Vec<(Cid<Bdasl>, Value)> {
    vec![(NATREC_TYPE_CID, recursor_type())]
}
/// Typed recursor instances, distinct from the shared definition identity.
pub fn term_values() -> Vec<(Cid<Bdasl>, Value)> {
    vec![
        (NATREC_TM_CID, recursor()),
        (NATREC_BOOL_TM_CID, recursor_for(&crate::bool_type())),
        (NATREC_NAT_TM_CID, recursor_for(&nat_type())),
    ]
}
/// Full polymorphic statements, with actual installed recursor/constructor CIDs.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let e = variable("e", &a_type());
    let f = variable("f", &step_type());
    let n = variable("n", &nat_type());
    let h = variable("h", &result_function_type());
    let k = variable("k", &result_function_type());
    vec![
        (
            "natrec_exists".into(),
            forall(&e, &forall(&f, &exists(&h, &laws(&e, &f, &h)))),
        ),
        (
            "natrec_unique".into(),
            forall(
                &e,
                &forall(
                    &f,
                    &forall(
                        &h,
                        &forall(
                            &k,
                            &imp(
                                &laws(&e, &f, &h),
                                &imp(&laws(&e, &f, &k), &equal(&[h.clone(), k.clone()])),
                            ),
                        ),
                    ),
                ),
            ),
        ),
        (
            "natrec_zero".into(),
            forall(
                &e,
                &forall(&f, &equal(&[recurse(&e, &f, &zero()), e.clone()])),
            ),
        ),
        (
            "natrec_succ".into(),
            forall(
                &e,
                &forall(
                    &f,
                    &forall(
                        &n,
                        &equal(&[
                            recurse(&e, &f, &suc(&n)),
                            next(&f, &recurse(&e, &f, &n), &n),
                        ]),
                    ),
                ),
            ),
        ),
    ]
}

fn define<E>(
    w: &mut Writer<'_, '_, E>,
    cid: Cid<Bdasl>,
    body: &Value,
    ty: &Value,
) -> Result<Proof, E> {
    let proof = w
        .hol
        .submit(&json!({"$type":"vc.cov.proof#defIntro","params":["A"],"body":body}))?;
    Ok(w.wrap(proof, equal(&[scheme(cid, ty), body.clone()]), &[]))
}

// Normalize only a lambda application's head spine, emitting each beta and
// congruence step. No binder body or arbitrary syntax is rewritten unchecked.
pub(crate) fn head_beta<E>(
    w: &mut Writer<'_, '_, E>,
    term: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    if term["$type"] != "vc.cov.tm#app" {
        return w.reflexivity(term, assumptions);
    }
    let function = head_beta(w, &term["fn"], assumptions)?;
    let arg = w.reflexivity(&term["arg"], assumptions)?;
    let mapped = w.congruence(&function, &arg)?;
    if mapped.term["args"][1]["fn"]["$type"] == "vc.cov.tm#lambda" {
        let beta = w.beta(&mapped.term["args"][1], assumptions)?;
        let reduced = w.transitivity(&mapped, &beta)?;
        let rest = head_beta(w, &reduced.term["args"][1], assumptions)?;
        w.transitivity(&reduced, &rest)
    } else {
        Ok(mapped)
    }
}
pub(crate) fn fold<E>(w: &mut Writer<'_, '_, E>, proof: &Proof, term: &Value) -> Result<Proof, E> {
    let beta = head_beta(w, term, &proof.assumptions)?;
    let beta = w.symmetry(&beta)?;
    w.equality_mp(&beta, proof)
}
pub(crate) fn unfold<E>(w: &mut Writer<'_, '_, E>, proof: &Proof) -> Result<Proof, E> {
    let beta = head_beta(w, &proof.term, &proof.assumptions)?;
    w.equality_mp(&beta, proof)
}
pub(crate) fn apply_eq<E>(
    w: &mut Writer<'_, '_, E>,
    equation: &Proof,
    arg: &Value,
) -> Result<Proof, E> {
    let refl = w.reflexivity(arg, &equation.assumptions)?;
    w.congruence(equation, &refl)
}
pub(crate) fn argument_eq<E>(
    w: &mut Writer<'_, '_, E>,
    function: &Value,
    equation: &Proof,
) -> Result<Proof, E> {
    let refl = w.reflexivity(function, &equation.assumptions)?;
    w.congruence(&refl, equation)
}
pub(crate) fn exists_intro<E>(
    w: &mut Writer<'_, '_, E>,
    proof: &Proof,
    var: &Value,
    body: &Value,
    witness: &Value,
) -> Result<Proof, E> {
    let mut assumptions = proof.assumptions.clone();
    assumptions.push(forall(var, &not(body)));
    let negative = w.assumption(&assumptions, assumptions.len() - 1)?;
    let negative = w.specialize(&negative, witness)?;
    let proof = w.lift(proof, &assumptions)?;
    let contradiction = w.mp(&negative, &proof)?;
    w.discharge(&contradiction)
}
fn explosion<E>(
    w: &mut Writer<'_, '_, E>,
    falsehood: &Proof,
    conclusion: &Value,
) -> Result<Proof, E> {
    let p = variable("$rec_explosion", &bool_type());
    let law = w.tautology(
        &imp(&crate::boolean(false), &p),
        &[(p, conclusion.clone())],
        &falsehood.assumptions,
    )?;
    w.mp(&law, falsehood)
}
fn graph_unfold<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    e: &Value,
    f: &Value,
    n: &Value,
    a: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let mut equation = w.lift(definition, assumptions)?;
    for arg in [e, f, n, a] {
        equation = apply_eq(w, &equation, arg)?;
    }
    let beta = head_beta(w, &equation.term["args"][1], assumptions)?;
    w.transitivity(&equation, &beta)
}
fn graph_fold<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    proof: &Proof,
    e: &Value,
    f: &Value,
    n: &Value,
    a: &Value,
) -> Result<Proof, E> {
    let equation = graph_unfold(w, definition, e, f, n, a, &proof.assumptions)?;
    let equation = w.symmetry(&equation)?;
    w.equality_mp(&equation, proof)
}
fn graph_specialize<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    proof: &Proof,
    values: [&Value; 5],
    closed: &Proof,
) -> Result<Proof, E> {
    let [e, f, n, a, r] = values;
    let equation = graph_unfold(w, definition, e, f, n, a, &proof.assumptions)?;
    let expanded = w.equality_mp(&equation, proof)?;
    let conditional = w.specialize(&expanded, r)?;
    let result = w.mp(&conditional, closed)?;
    unfold(w, &result)
}

struct GraphProofs {
    step: Proof,
    zero_inversion: Proof,
    total: Proof,
    single: Proof,
}

fn graph_rules<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    e: &Value,
    f: &Value,
) -> Result<(Proof, Proof), E> {
    let r = variable("$graph_R", &relation_type());
    let condition = closed_relation(&r, e, f);
    let assumptions = vec![condition.clone()];
    let closed = w.assumption(&assumptions, 0)?;
    let base = w.project(&closed, 0)?;
    let base = w.discharge(&base)?;
    let base = w.generalize(&base, &r)?;
    let base = graph_fold(w, definition, &base, e, f, &zero(), e)?;
    let n = variable("n", &nat_type());
    let a = variable("a", &a_type());
    let ga = graph(e, f, &n, &a);
    let assumptions = vec![ga.clone(), condition];
    let member = w.assumption(&assumptions, 0)?;
    let closed = w.assumption(&assumptions, 1)?;
    let ra = graph_specialize(w, definition, &member, [e, f, &n, &a, &r], &closed)?;
    let step = w.project(&closed, 1)?;
    let step = w.specialize(&step, &n)?;
    let step = w.specialize(&step, &a)?;
    let result = w.mp(&step, &ra)?;
    let result = w.discharge(&result)?;
    let result = w.generalize(&result, &r)?;
    let result = graph_fold(w, definition, &result, e, f, &suc(&n), &next(f, &a, &n))?;
    let step = w.discharge(&result)?;
    let step = w.generalize(&step, &a)?;
    let step = w.generalize(&step, &n)?;
    Ok((base, step))
}

fn zero_inversion<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    distinct: &Proof,
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let i = variable("$zero_i", &nat_type());
    let a = variable("$zero_a", &a_type());
    let q = lambda(
        &i,
        &lambda(
            &a,
            &imp(
                &equal(&[i.clone(), zero()]),
                &equal(&[a.clone(), e.clone()]),
            ),
        ),
    );
    let assumptions = vec![equal(&[zero(), zero()])];
    let base = w.reflexivity(e, &assumptions)?;
    let base = w.discharge(&base)?;
    let base = fold(w, &base, &relation_at(&q, &zero(), e))?;
    let assumptions = vec![relation_at(&q, &i, &a), equal(&[suc(&i), zero()])];
    let impossible = w.assumption(&assumptions, 1)?;
    let omission = w.lift(distinct, &assumptions)?;
    let omission = w.specialize(&omission, &i)?;
    let falsehood = w.mp(&omission, &impossible)?;
    let step = explosion(w, &falsehood, &equal(&[next(f, &a, &i), e.clone()]))?;
    let step = w.discharge(&step)?;
    let step = fold(w, &step, &relation_at(&q, &suc(&i), &next(f, &a, &i)))?;
    let step = w.discharge(&step)?;
    let step = w.generalize(&step, &a)?;
    let step = w.generalize(&step, &i)?;
    let closed = w.conjoin(&[base, step])?;
    let a = variable("a", &a_type());
    let assumptions = vec![graph(e, f, &zero(), &a)];
    let member = w.assumption(&assumptions, 0)?;
    let closed = w.lift(&closed, &assumptions)?;
    let conditional = graph_specialize(w, definition, &member, [e, f, &zero(), &a, &q], &closed)?;
    let refl = w.reflexivity(&zero(), &assumptions)?;
    let result = w.mp(&conditional, &refl)?;
    let result = w.discharge(&result)?;
    w.generalize(&result, &a)
}

fn succ_witness(e: &Value, f: &Value, n: &Value, a: &Value, b: &Value) -> Value {
    all(&[graph(e, f, n, b), equal(&[a.clone(), next(f, b, n)])])
}
fn succ_inversion<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    premises: [&Proof; 4],
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let [graph_base, graph_step, injectivity, distinct] = premises;
    let n = variable("$inverse_n", &nat_type());
    let i = variable("$inverse_i", &nat_type());
    let a = variable("$inverse_a", &a_type());
    let b = variable("$inverse_b", &a_type());
    let property = |index: &Value, value: &Value| {
        all(&[
            graph(e, f, index, value),
            imp(
                &equal(&[index.clone(), suc(&n)]),
                &exists(&b, &succ_witness(e, f, &n, value, &b)),
            ),
        ])
    };
    let q = lambda(&i, &lambda(&a, &property(&i, &a)));
    let assumptions = vec![equal(&[zero(), suc(&n)])];
    let assumed = w.assumption(&assumptions, 0)?;
    let reversed = w.symmetry(&assumed)?;
    let omission = w.lift(distinct, &assumptions)?;
    let omission = w.specialize(&omission, &n)?;
    let falsehood = w.mp(&omission, &reversed)?;
    let conditional = explosion(w, &falsehood, &exists(&b, &succ_witness(e, f, &n, e, &b)))?;
    let conditional = w.discharge(&conditional)?;
    let base = w.conjoin(&[graph_base.clone(), conditional])?;
    let base = fold(w, &base, &relation_at(&q, &zero(), e))?;
    let assumptions = vec![relation_at(&q, &i, &a), equal(&[suc(&i), suc(&n)])];
    let assumed = w.assumption(&assumptions, 0)?;
    let assumed = unfold(w, &assumed)?;
    let incoming = w.project(&assumed, 0)?;
    let equality = w.assumption(&assumptions, 1)?;
    let injectivity = w.lift(injectivity, &assumptions)?;
    let injectivity = w.specialize(&injectivity, &i)?;
    let injectivity = w.specialize(&injectivity, &n)?;
    let index = w.mp(&injectivity, &equality)?;
    let graph_index = argument_eq(w, &graph_function(e, f), &index)?;
    let graph_index = apply_eq(w, &graph_index, &a)?;
    let prior = w.equality_mp(&graph_index, &incoming)?;
    let function = w.reflexivity(f, &assumptions)?;
    let function = apply_eq(w, &function, &a)?;
    let image = w.congruence(&function, &index)?;
    let witness = w.conjoin(&[prior, image])?;
    let existence = exists_intro(
        w,
        &witness,
        &b,
        &succ_witness(e, f, &n, &next(f, &a, &i), &b),
        &a,
    )?;
    let conditional = w.discharge(&existence)?;
    let assumptions = vec![relation_at(&q, &i, &a)];
    let assumed = w.assumption(&assumptions, 0)?;
    let assumed = unfold(w, &assumed)?;
    let incoming = w.project(&assumed, 0)?;
    let step = w.lift(graph_step, &assumptions)?;
    let step = w.specialize(&step, &i)?;
    let step = w.specialize(&step, &a)?;
    let outgoing = w.mp(&step, &incoming)?;
    let paired = w.conjoin(&[outgoing, conditional])?;
    let paired = fold(w, &paired, &relation_at(&q, &suc(&i), &next(f, &a, &i)))?;
    let step = w.discharge(&paired)?;
    let step = w.generalize(&step, &a)?;
    let step = w.generalize(&step, &i)?;
    let closed = w.conjoin(&[base, step])?;
    let a = variable("a", &a_type());
    let assumptions = vec![graph(e, f, &suc(&n), &a)];
    let member = w.assumption(&assumptions, 0)?;
    let closed = w.lift(&closed, &assumptions)?;
    let result = graph_specialize(w, definition, &member, [e, f, &suc(&n), &a, &q], &closed)?;
    let conditional = w.project(&result, 1)?;
    let refl = w.reflexivity(&suc(&n), &assumptions)?;
    let result = w.mp(&conditional, &refl)?;
    let result = w.discharge(&result)?;
    let result = w.generalize(&result, &a)?;
    w.generalize(&result, &n)
}

pub(crate) fn induction_result<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    predicate: &Value,
    base: &Proof,
    step: &Proof,
) -> Result<Proof, E> {
    let closed = w.conjoin(&[base.clone(), step.clone()])?;
    let law = w.lift(induction, &base.assumptions)?;
    let law = w.specialize(&law, predicate)?;
    w.mp(&law, &closed)
}
fn totality<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    base: &Proof,
    step: &Proof,
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let n = variable("$total_n", &nat_type());
    let a = variable("$total_a", &a_type());
    let p = lambda(&n, &exists(&a, &graph(e, f, &n, &a)));
    let base = exists_intro(w, base, &a, &graph(e, f, &zero(), &a), e)?;
    let base = fold(w, &base, &predicate_at(&p, &zero()))?;
    let assumptions = vec![predicate_at(&p, &n)];
    let assumed = w.assumption(&assumptions, 0)?;
    let existence = unfold(w, &assumed)?;
    let chosen = w.select_exists(&existence, &a, &graph(e, f, &n, &a))?;
    let witness = select(&a, &graph(e, f, &n, &a));
    let step = w.lift(step, &assumptions)?;
    let step = w.specialize(&step, &n)?;
    let step = w.specialize(&step, &witness)?;
    let outgoing = w.mp(&step, &chosen)?;
    let result = exists_intro(
        w,
        &outgoing,
        &a,
        &graph(e, f, &suc(&n), &a),
        &next(f, &witness, &n),
    )?;
    let result = fold(w, &result, &predicate_at(&p, &suc(&n)))?;
    let step = w.discharge(&result)?;
    let step = w.generalize(&step, &n)?;
    let total = induction_result(w, induction, &p, &base, &step)?;
    let total = w.specialize(&total, &n)?;
    let total = unfold(w, &total)?;
    w.generalize(&total, &n)
}

fn single_valued<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    zero_inverse: &Proof,
    succ_inverse: &Proof,
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let n = variable("$single_n", &nat_type());
    let a = variable("$single_a", &a_type());
    let b = variable("$single_b", &a_type());
    let condition = |index: &Value| {
        forall(
            &a,
            &forall(
                &b,
                &imp(
                    &graph(e, f, index, &a),
                    &imp(&graph(e, f, index, &b), &equal(&[a.clone(), b.clone()])),
                ),
            ),
        )
    };
    let p = lambda(&n, &condition(&n));
    let assumptions = vec![graph(e, f, &zero(), &a), graph(e, f, &zero(), &b)];
    let left = w.assumption(&assumptions, 0)?;
    let right = w.assumption(&assumptions, 1)?;
    let law = w.lift(zero_inverse, &assumptions)?;
    let left_law = w.specialize(&law, &a)?;
    let left = w.mp(&left_law, &left)?;
    let right_law = w.specialize(&law, &b)?;
    let right = w.mp(&right_law, &right)?;
    let right = w.symmetry(&right)?;
    let result = w.transitivity(&left, &right)?;
    let result = w.discharge(&result)?;
    let result = w.discharge(&result)?;
    let result = w.generalize(&result, &b)?;
    let result = w.generalize(&result, &a)?;
    let base = fold(w, &result, &predicate_at(&p, &zero()))?;
    let assumptions = vec![
        predicate_at(&p, &n),
        graph(e, f, &suc(&n), &a),
        graph(e, f, &suc(&n), &b),
    ];
    let prior = w.assumption(&assumptions, 0)?;
    let prior = unfold(w, &prior)?;
    let left = w.assumption(&assumptions, 1)?;
    let right = w.assumption(&assumptions, 2)?;
    let law = w.lift(succ_inverse, &assumptions)?;
    let law = w.specialize(&law, &n)?;
    let left_law = w.specialize(&law, &a)?;
    let left_exists = w.mp(&left_law, &left)?;
    let right_law = w.specialize(&law, &b)?;
    let right_exists = w.mp(&right_law, &right)?;
    let u = variable("$single_u", &a_type());
    let v = variable("$single_v", &a_type());
    let left = w.select_exists(&left_exists, &u, &succ_witness(e, f, &n, &a, &u))?;
    let right = w.select_exists(&right_exists, &v, &succ_witness(e, f, &n, &b, &v))?;
    let selected_u = select(&u, &succ_witness(e, f, &n, &a, &u));
    let selected_v = select(&v, &succ_witness(e, f, &n, &b, &v));
    let gu = w.project(&left, 0)?;
    let gv = w.project(&right, 0)?;
    let equation_u = w.project(&left, 1)?;
    let equation_v = w.project(&right, 1)?;
    let prior = w.specialize(&prior, &selected_u)?;
    let prior = w.specialize(&prior, &selected_v)?;
    let prior = w.mp(&prior, &gu)?;
    let equation = w.mp(&prior, &gv)?;
    let mapped = argument_eq(w, f, &equation)?;
    let mapped = apply_eq(w, &mapped, &n)?;
    let result = w.transitivity(&equation_u, &mapped)?;
    let equation_v = w.symmetry(&equation_v)?;
    let result = w.transitivity(&result, &equation_v)?;
    let result = w.discharge(&result)?;
    let result = w.discharge(&result)?;
    let result = w.generalize(&result, &b)?;
    let result = w.generalize(&result, &a)?;
    let result = fold(w, &result, &predicate_at(&p, &suc(&n)))?;
    let step = w.discharge(&result)?;
    let step = w.generalize(&step, &n)?;
    let single = induction_result(w, induction, &p, &base, &step)?;
    let single = w.specialize(&single, &n)?;
    let single = unfold(w, &single)?;
    w.generalize(&single, &n)
}

fn graph_proofs<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    injectivity: &Proof,
    distinct: &Proof,
    e: &Value,
    f: &Value,
) -> Result<GraphProofs, E> {
    let definition = define(w, GRAPH_DEF_CID, &graph_body(), &graph_type())?;
    let (base, step) = graph_rules(w, &definition, e, f)?;
    let zero_inversion = zero_inversion(w, &definition, distinct, e, f)?;
    let succ_inversion =
        succ_inversion(w, &definition, [&base, &step, injectivity, distinct], e, f)?;
    let total = totality(w, induction, &base, &step, e, f)?;
    let single = single_valued(w, induction, &zero_inversion, &succ_inversion, e, f)?;
    Ok(GraphProofs {
        step,
        zero_inversion,
        total,
        single,
    })
}

fn existence<E>(
    w: &mut Writer<'_, '_, E>,
    g: &GraphProofs,
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let n = variable("$candidate_n", &nat_type());
    let a = variable("$candidate_a", &a_type());
    let selected = select(&a, &graph(e, f, &n, &a));
    let candidate = lambda(&n, &selected);
    let total = w.specialize(&g.total, &n)?;
    let member = w.select_exists(&total, &a, &graph(e, f, &n, &a))?;
    let beta = w.beta(&function_at(&candidate, &n), &[])?;
    let equation = argument_eq(
        w,
        &application(
            &graph_function(e, f),
            &n,
            &function_type(&a_type(), &bool_type()),
        ),
        &beta,
    )?;
    let equation = w.symmetry(&equation)?;
    let member = w.equality_mp(&equation, &member)?;
    let membership = w.generalize(&member, &n)?;
    let at_zero = w.specialize(&membership, &zero())?;
    let law = w.specialize(&g.zero_inversion, &function_at(&candidate, &zero()))?;
    let zero_law = w.mp(&law, &at_zero)?;
    let at_n = w.specialize(&membership, &n)?;
    let step = w.specialize(&g.step, &n)?;
    let step = w.specialize(&step, &function_at(&candidate, &n))?;
    let outgoing = w.mp(&step, &at_n)?;
    let at_suc = w.specialize(&membership, &suc(&n))?;
    let single = w.specialize(&g.single, &suc(&n))?;
    let single = w.specialize(&single, &function_at(&candidate, &suc(&n)))?;
    let single = w.specialize(&single, &next(f, &function_at(&candidate, &n), &n))?;
    let single = w.mp(&single, &at_suc)?;
    let step_law = w.mp(&single, &outgoing)?;
    let step_law = w.generalize(&step_law, &n)?;
    let laws = w.conjoin(&[zero_law, step_law])?;
    let h = variable("h", &result_function_type());
    exists_intro(w, &laws, &h, &self::laws(e, f, &h), &candidate)
}

fn uniqueness<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let h = variable("h", &result_function_type());
    let k = variable("k", &result_function_type());
    let n = variable("$unique_n", &nat_type());
    let assumptions = vec![laws(e, f, &h), laws(e, f, &k)];
    let hlaw = w.assumption(&assumptions, 0)?;
    let klaw = w.assumption(&assumptions, 1)?;
    let hzero = w.project(&hlaw, 0)?;
    let kzero = w.project(&klaw, 0)?;
    let kzero = w.symmetry(&kzero)?;
    let base = w.transitivity(&hzero, &kzero)?;
    let p = lambda(&n, &equal(&[function_at(&h, &n), function_at(&k, &n)]));
    let base = fold(w, &base, &predicate_at(&p, &zero()))?;
    let mut nested = assumptions.clone();
    nested.push(predicate_at(&p, &n));
    let prior = w.assumption(&nested, 2)?;
    let prior = unfold(w, &prior)?;
    let hlaw = w.lift(&hlaw, &nested)?;
    let klaw = w.lift(&klaw, &nested)?;
    let hstep = w.project(&hlaw, 1)?;
    let hstep = w.specialize(&hstep, &n)?;
    let kstep = w.project(&klaw, 1)?;
    let kstep = w.specialize(&kstep, &n)?;
    let mapped = argument_eq(w, f, &prior)?;
    let mapped = apply_eq(w, &mapped, &n)?;
    let result = w.transitivity(&hstep, &mapped)?;
    let kstep = w.symmetry(&kstep)?;
    let result = w.transitivity(&result, &kstep)?;
    let result = fold(w, &result, &predicate_at(&p, &suc(&n)))?;
    let step = w.discharge(&result)?;
    let step = w.generalize(&step, &n)?;
    let universal = induction_result(w, induction, &p, &base, &step)?;
    let pointwise = w.specialize(&universal, &n)?;
    let pointwise = unfold(w, &pointwise)?;
    let cid = w.hol.submit(
        &json!({"$type":"vc.cov.proof#funExt","premise":{"$link":pointwise.cid},"var":n}),
    )?;
    let result = w.wrap(cid, equal(&[h.clone(), k.clone()]), &assumptions);
    let result = w.discharge(&result)?;
    let result = w.discharge(&result)?;
    let result = w.generalize(&result, &k)?;
    w.generalize(&result, &h)
}

fn recursor_equation<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    e: &Value,
    f: &Value,
) -> Result<Proof, E> {
    let applied = apply_eq(w, definition, e)?;
    let applied = apply_eq(w, &applied, f)?;
    let beta = head_beta(w, &applied.term["args"][1], &[])?;
    w.transitivity(&applied, &beta)
}
fn installed_equations<E>(
    w: &mut Writer<'_, '_, E>,
    existence: &Proof,
    e: &Value,
    f: &Value,
) -> Result<(Proof, Proof), E> {
    let h = variable("h", &result_function_type());
    let chosen = w.select_exists(existence, &h, &laws(e, f, &h))?;
    let definition = define(w, NATREC_DEF_CID, &recursor_body(), &recursor_type())?;
    let function = recursor_equation(w, &definition, e, f)?;
    let zero_eq = apply_eq(w, &function, &zero())?;
    let zero_law = w.project(&chosen, 0)?;
    let zero_law = w.transitivity(&zero_eq, &zero_law)?;
    let n = variable("n", &nat_type());
    let step_law = w.project(&chosen, 1)?;
    let step_law = w.specialize(&step_law, &n)?;
    let left = apply_eq(w, &function, &suc(&n))?;
    let result = w.transitivity(&left, &step_law)?;
    let prior = apply_eq(w, &function, &n)?;
    let mapped = argument_eq(w, f, &prior)?;
    let mapped = apply_eq(w, &mapped, &n)?;
    let mapped = w.symmetry(&mapped)?;
    let result = w.transitivity(&result, &mapped)?;
    let result = w.generalize(&result, &n)?;
    Ok((zero_law, result))
}

/// Derive full generic recursion existence, uniqueness, and installed equations.
/// The receiving host must authenticate the fixed basis and freshly replay every
/// returned certificate; callback strings have no theorem authority themselves.
pub fn run_recursion_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let base = super::foundation(&mut w)?;
    let (injectivity, distinct) = super::constructors(&mut w, &base)?;
    let induction = super::induction(&mut w, &base)?;
    let proofs = derive_recursion(&mut w, &induction, &injectivity, &distinct)?;
    Ok(proofs
        .ordered()
        .into_iter()
        .zip(expected_theorems())
        .map(|(proof, (name, _))| NamedProof {
            name,
            proof: proof.cid,
        })
        .collect())
}

/// Internal proof handles for subsequent untrusted arithmetic writers.
/// They are bookkeeping records; the host still checks every referenced CID.
#[derive(Clone)]
pub(super) struct RecursionProofs {
    pub existence: Proof,
    pub unique: Proof,
    pub zero: Proof,
    pub succ: Proof,
}
impl RecursionProofs {
    pub(super) fn ordered(self) -> [Proof; 4] {
        [self.existence, self.unique, self.zero, self.succ]
    }
}
/// Share one already-derived Nat foundation across recursion and arithmetic.
pub(super) fn derive_recursion<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    injectivity: &Proof,
    distinct: &Proof,
) -> Result<RecursionProofs, E> {
    let e = variable("e", &a_type());
    let f = variable("f", &step_type());
    let g = graph_proofs(w, induction, injectivity, distinct, &e, &f)?;
    let existence = existence(w, &g, &e, &f)?;
    let uniqueness = uniqueness(w, induction, &e, &f)?;
    let (zero_law, succ_law) = installed_equations(w, &existence, &e, &f)?;
    let mut proofs = Vec::new();
    for proof in [existence, uniqueness, zero_law, succ_law] {
        let proof = w.generalize(&proof, &f)?;
        let proof = w.generalize(&proof, &e)?;
        proofs.push(proof);
    }
    let [existence, unique, zero, succ]: [Proof; 4] = proofs
        .try_into()
        .unwrap_or_else(|_| unreachable!("four recursion laws"));
    Ok(RecursionProofs {
        existence,
        unique,
        zero,
        succ,
    })
}

#[cfg(test)]
mod pins {
    #[test]
    fn definitions_match_their_full_canonical_cids() {
        for (expected, value) in super::definition_values()
            .into_iter()
            .chain(super::type_values())
            .chain(super::term_values())
        {
            let value = crate::canonical_syntax(&value);
            let value = covalence_lib_dasl::Value::from_json(&value.to_string()).unwrap();
            let actual = value.cid().unwrap();
            assert_eq!(actual.codec(), expected.codec());
            assert_eq!(actual.hash(), expected.hash());
            assert_eq!(actual.digest(), expected.digest());
            assert_eq!(actual, expected);
        }
        assert_ne!(super::NATREC_DEF_CID, super::NATREC_TYPE_CID);
        assert_ne!(super::NATREC_DEF_CID, super::NATREC_TM_CID);
        assert_ne!(super::NATREC_TM_CID, super::NATREC_BOOL_TM_CID);
        assert_ne!(super::NATREC_BOOL_TM_CID, super::NATREC_NAT_TM_CID);
    }
}
