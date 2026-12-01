//! Constructor equations and separation derived through the graph typedef.

use super::*;
use crate::nat_foundation::recursion::{apply_eq, argument_eq, head_beta};
use crate::nat_foundation::{nat_type, recursion, suc, zero};
use crate::{boolean, not};

fn graph(element: &Value, relation: &Value, index: &Value, candidate: &Value) -> Value {
    graph_at(element, relation, index, candidate)
}

/// Generic constructor contracts over the actual parameterized derived List.
pub fn constructor_theorems() -> Vec<(String, Value)> {
    let a = generic_element();
    let x = variable("x", &a);
    let y = variable("y", &a);
    let v = variable("a", &a);
    let r = variable("r", &source_type(&a));
    let s = variable("s", &source_type(&a));
    let n = variable("n", &nat_type());
    let xs = variable("xs", &list_type(&a));
    let ys = variable("ys", &list_type(&a));
    let quantify = |variables: &[Value], mut body| {
        for variable in variables.iter().rev() {
            body = forall(variable, &body);
        }
        body
    };
    vec![
        (
            "list_raw_empty_at".into(),
            quantify(
                &[n.clone(), v.clone()],
                equal(&[graph(&a, &raw_empty(&a), &n, &v), boolean(false)]),
            ),
        ),
        (
            "list_raw_cons_zero".into(),
            quantify(
                &[x.clone(), r.clone(), v.clone()],
                equal(&[
                    graph(&a, &raw_prepend(&a, &x, &r), &zero(), &v),
                    equal(&[v.clone(), x.clone()]),
                ]),
            ),
        ),
        (
            "list_raw_cons_succ".into(),
            quantify(
                &[x.clone(), r.clone(), n.clone(), v.clone()],
                equal(&[
                    graph(&a, &raw_prepend(&a, &x, &r), &suc(&n), &v),
                    graph(&a, &r, &n, &v),
                ]),
            ),
        ),
        (
            "list_raw_cons_injective".into(),
            quantify(
                &[x.clone(), r.clone(), y.clone(), s.clone()],
                imp(
                    &equal(&[raw_prepend(&a, &x, &r), raw_prepend(&a, &y, &s)]),
                    &all(&[
                        equal(&[x.clone(), y.clone()]),
                        equal(&[r.clone(), s.clone()]),
                    ]),
                ),
            ),
        ),
        (
            "list_raw_cons_not_empty".into(),
            quantify(
                &[x.clone(), r.clone()],
                not(&equal(&[raw_prepend(&a, &x, &r), raw_empty(&a)])),
            ),
        ),
        (
            "list_rep_empty_equation".into(),
            equal(&[rep(&a, &empty(&a)), raw_empty(&a)]),
        ),
        (
            "list_rep_cons_equation".into(),
            quantify(
                &[x.clone(), xs.clone()],
                equal(&[
                    rep(&a, &cons(&a, &x, &xs)),
                    raw_prepend(&a, &x, &rep(&a, &xs)),
                ]),
            ),
        ),
        (
            "list_cons_injective".into(),
            quantify(
                &[x.clone(), xs.clone(), y.clone(), ys.clone()],
                equal(&[
                    equal(&[cons(&a, &x, &xs), cons(&a, &y, &ys)]),
                    all(&[
                        equal(&[x.clone(), y.clone()]),
                        equal(&[xs.clone(), ys.clone()]),
                    ]),
                ]),
            ),
        ),
        (
            "list_cons_not_empty".into(),
            quantify(
                &[x.clone(), xs.clone()],
                not(&equal(&[cons(&a, &x, &xs), empty(&a)])),
            ),
        ),
    ]
}

fn instantiate_bool<E>(w: &mut Writer<'_, '_, E>, proof: &Proof) -> Result<Proof, E> {
    fn instantiate(value: &Value) -> Value {
        if value["$type"] == "vc.cov.ty#var" && value["name"] == "A" {
            return bool_type();
        }
        match value {
            Value::Array(values) => Value::Array(values.iter().map(instantiate).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), instantiate(v)))
                    .collect(),
            ),
            _ => value.clone(),
        }
    }
    let cid = w.hol.submit(&json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":proof.cid},"types":{"A":bool_type()}}))?;
    Ok(w.wrap(cid, instantiate(&proof.term), &[]))
}

fn extensionality<E>(w: &mut Writer<'_, '_, E>, proof: &Proof, var: &Value) -> Result<Proof, E> {
    let cid = w
        .hol
        .submit(&json!({"$type":"vc.cov.proof#funExt","premise":{"$link":proof.cid},"var":var}))?;
    Ok(w.wrap(
        cid,
        equal(&[
            proof.term["args"][0]["fn"].clone(),
            proof.term["args"][1]["fn"].clone(),
        ]),
        &proof.assumptions,
    ))
}

fn applied_definition<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    arguments: &[Value],
    assumptions: &[Value],
) -> Result<Proof, E> {
    let mut equation = w.lift(definition, assumptions)?;
    for argument in arguments {
        equation = apply_eq(w, &equation, argument)?;
    }
    let beta = head_beta(w, &equation.term["args"][1], assumptions)?;
    w.transitivity(&equation, &beta)
}

fn empty_at<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    n: &Value,
    a: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    applied_definition(w, &base.raw_empty_def, &[n.clone(), a.clone()], assumptions)
}

#[expect(
    clippy::too_many_arguments,
    reason = "keep the proof premises and term parameters explicit"
)]
fn cons_at<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    recursion: &Proof,
    x: &Value,
    r: &Value,
    n: &Value,
    a: &Value,
    successor: bool,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let index = if successor { suc(n) } else { zero() };
    let definition = applied_definition(
        w,
        &base.raw_cons_def,
        &[x.clone(), r.clone(), index, a.clone()],
        assumptions,
    )?;
    let term = &definition.term["args"][1];
    let base_term = &term["fn"]["fn"]["arg"];
    let step_term = &term["fn"]["arg"];
    let law = w.lift(recursion, assumptions)?;
    let law = w.specialize(&law, base_term)?;
    let mut law = w.specialize(&law, step_term)?;
    if successor {
        law = w.specialize(&law, n)?;
        let beta = head_beta(w, &law.term["args"][1], assumptions)?;
        law = w.transitivity(&law, &beta)?;
    }
    w.transitivity(&definition, &law)
}

fn rep_empty<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let a = generic_element();
    let definition = w.lift(&base.empty_def, assumptions)?;
    let mapped = argument_eq(w, &representation(&a), &definition)?;
    let membership = w.lift(&base.empty_member, assumptions)?;
    let fixed = representation_fix(w, base, &membership, &raw_empty(&a))?;
    w.transitivity(&mapped, &fixed)
}
fn rep_cons<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    x: &Value,
    xs: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let a = generic_element();
    let definition = cons_equation(w, base, x, xs, assumptions)?;
    let mapped = argument_eq(w, &representation(&a), &definition)?;
    let membership = w.lift(&base.membership, assumptions)?;
    let membership = w.specialize(&membership, xs)?;
    let closure = w.lift(&base.closure, assumptions)?;
    let closure = w.specialize(&closure, x)?;
    let closure = w.specialize(&closure, &rep(&a, xs))?;
    let membership = w.mp(&closure, &membership)?;
    let fixed = representation_fix(w, base, &membership, &raw_prepend(&a, x, &rep(&a, xs)))?;
    w.transitivity(&mapped, &fixed)
}

fn raw_injective<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    zero_law: &Proof,
    succ_law: &Proof,
) -> Result<Proof, E> {
    let a = generic_element();
    let x = variable("x", &a);
    let y = variable("y", &a);
    let r = variable("r", &source_type(&a));
    let s = variable("s", &source_type(&a));
    let n = variable("n", &nat_type());
    let candidate = variable("a", &a);
    let assumptions = vec![equal(&[raw_prepend(&a, &x, &r), raw_prepend(&a, &y, &s)])];
    let assumed = w.assumption(&assumptions, 0)?;
    let at_zero = apply_eq(w, &assumed, &zero())?;
    let at_zero = apply_eq(w, &at_zero, &x)?;
    let left = cons_at(w, base, zero_law, &x, &r, &n, &x, false, &assumptions)?;
    let left = w.symmetry(&left)?;
    let right = cons_at(w, base, zero_law, &y, &s, &n, &x, false, &assumptions)?;
    let heads = w.transitivity(&left, &at_zero)?;
    let heads = w.transitivity(&heads, &right)?;
    let refl = w.reflexivity(&x, &assumptions)?;
    let heads = w.equality_mp(&heads, &refl)?;
    let at_succ = apply_eq(w, &assumed, &suc(&n))?;
    let at_succ = apply_eq(w, &at_succ, &candidate)?;
    let left = cons_at(
        w,
        base,
        succ_law,
        &x,
        &r,
        &n,
        &candidate,
        true,
        &assumptions,
    )?;
    let left = w.symmetry(&left)?;
    let right = cons_at(
        w,
        base,
        succ_law,
        &y,
        &s,
        &n,
        &candidate,
        true,
        &assumptions,
    )?;
    let tails = w.transitivity(&left, &at_succ)?;
    let tails = w.transitivity(&tails, &right)?;
    let tails = extensionality(w, &tails, &candidate)?;
    let tails = extensionality(w, &tails, &n)?;
    let conjunction = w.conjoin(&[heads, tails])?;
    let mut proof = w.discharge(&conjunction)?;
    for var in [&s, &y, &r, &x] {
        proof = w.generalize(&proof, var)?;
    }
    Ok(proof)
}
fn raw_distinct<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    zero_law: &Proof,
) -> Result<Proof, E> {
    let a = generic_element();
    let x = variable("x", &a);
    let r = variable("r", &source_type(&a));
    let assumptions = vec![equal(&[raw_prepend(&a, &x, &r), raw_empty(&a)])];
    let assumed = w.assumption(&assumptions, 0)?;
    let at_zero = apply_eq(w, &assumed, &zero())?;
    let at_zero = apply_eq(w, &at_zero, &x)?;
    let left = cons_at(w, base, zero_law, &x, &r, &zero(), &x, false, &assumptions)?;
    let left = w.symmetry(&left)?;
    let right = empty_at(w, base, &zero(), &x, &assumptions)?;
    let equation = w.transitivity(&left, &at_zero)?;
    let equation = w.transitivity(&equation, &right)?;
    let refl = w.reflexivity(&x, &assumptions)?;
    let contradiction = w.equality_mp(&equation, &refl)?;
    let proof = w.discharge(&contradiction)?;
    let proof = w.generalize(&proof, &r)?;
    w.generalize(&proof, &x)
}

fn derived_injective<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    raw: &Proof,
) -> Result<Proof, E> {
    let a = generic_element();
    let x = variable("x", &a);
    let y = variable("y", &a);
    let xs = variable("xs", &list_type(&a));
    let ys = variable("ys", &list_type(&a));
    let p = equal(&[cons(&a, &x, &xs), cons(&a, &y, &ys)]);
    let q = all(&[
        equal(&[x.clone(), y.clone()]),
        equal(&[xs.clone(), ys.clone()]),
    ]);
    let assumptions = vec![p.clone()];
    let assumed = w.assumption(&assumptions, 0)?;
    let mapped = argument_eq(w, &representation(&a), &assumed)?;
    let left = rep_cons(w, base, &x, &xs, &assumptions)?;
    let left = w.symmetry(&left)?;
    let right = rep_cons(w, base, &y, &ys, &assumptions)?;
    let equation = w.transitivity(&left, &mapped)?;
    let equation = w.transitivity(&equation, &right)?;
    let raw = w.lift(raw, &assumptions)?;
    let mut raw = raw;
    for arg in [&x, &rep(&a, &xs), &y, &rep(&a, &ys)] {
        raw = w.specialize(&raw, arg)?;
    }
    let parts = w.mp(&raw, &equation)?;
    let heads = w.project(&parts, 0)?;
    let tails = w.project(&parts, 1)?;
    let tails = argument_eq(w, &abstraction(&a), &tails)?;
    let left = w.lift(&base.abs_rep, &assumptions)?;
    let left = w.specialize(&left, &xs)?;
    let left = w.symmetry(&left)?;
    let right = w.lift(&base.abs_rep, &assumptions)?;
    let right = w.specialize(&right, &ys)?;
    let tails = w.transitivity(&left, &tails)?;
    let tails = w.transitivity(&tails, &right)?;
    let parts = w.conjoin(&[heads, tails])?;
    let forward = w.discharge(&parts)?;
    let assumptions = vec![q.clone()];
    let parts = w.assumption(&assumptions, 0)?;
    let heads = w.project(&parts, 0)?;
    let tails = w.project(&parts, 1)?;
    let constructor = w.reflexivity(&constructor(&a), &assumptions)?;
    let equation = w.congruence(&constructor, &heads)?;
    let equation = w.congruence(&equation, &tails)?;
    let backward = w.discharge(&equation)?;
    let pv = variable("$inject_p", &bool_type());
    let qv = variable("$inject_q", &bool_type());
    let equivalence = w.tautology(
        &imp(
            &imp(&pv, &qv),
            &imp(&imp(&qv, &pv), &equal(&[pv.clone(), qv.clone()])),
        ),
        &[(pv, p), (qv, q)],
        &[],
    )?;
    let equivalence = w.mp(&equivalence, &forward)?;
    let mut proof = w.mp(&equivalence, &backward)?;
    for var in [&ys, &y, &xs, &x] {
        proof = w.generalize(&proof, var)?;
    }
    Ok(proof)
}
fn derived_distinct<E>(
    w: &mut Writer<'_, '_, E>,
    base: &FoundationProofs,
    raw: &Proof,
) -> Result<Proof, E> {
    let a = generic_element();
    let x = variable("x", &a);
    let xs = variable("xs", &list_type(&a));
    let assumptions = vec![equal(&[cons(&a, &x, &xs), empty(&a)])];
    let assumed = w.assumption(&assumptions, 0)?;
    let mapped = argument_eq(w, &representation(&a), &assumed)?;
    let left = rep_cons(w, base, &x, &xs, &assumptions)?;
    let left = w.symmetry(&left)?;
    let right = rep_empty(w, base, &assumptions)?;
    let equation = w.transitivity(&left, &mapped)?;
    let equation = w.transitivity(&equation, &right)?;
    let raw = w.lift(raw, &assumptions)?;
    let raw = w.specialize(&raw, &x)?;
    let raw = w.specialize(&raw, &rep(&a, &xs))?;
    let contradiction = w.mp(&raw, &equation)?;
    let proof = w.discharge(&contradiction)?;
    let proof = w.generalize(&proof, &xs)?;
    w.generalize(&proof, &x)
}

/// Derive graph equations, constructor injectivity and distinctness. Every
/// dependency is produced through the same ordinary certificate callback.
pub fn run_list_constructor_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let nat = recursion::run_recursion_library(&mut infer)?;
    let statements = recursion::expected_theorems();
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let zero_law = w.wrap(nat[2].proof.clone(), statements[2].1.clone(), &[]);
    let succ_law = w.wrap(nat[3].proof.clone(), statements[3].1.clone(), &[]);
    let zero_law = instantiate_bool(&mut w, &zero_law)?;
    let succ_law = instantiate_bool(&mut w, &succ_law)?;
    let base = foundation(&mut w)?;
    let a = generic_element();
    let x = variable("x", &a);
    let r = variable("r", &source_type(&a));
    let n = variable("n", &nat_type());
    let v = variable("a", &a);
    let mut empty = empty_at(&mut w, &base, &n, &v, &[])?;
    for var in [&v, &n] {
        empty = w.generalize(&empty, var)?;
    }
    let mut at_zero = cons_at(&mut w, &base, &zero_law, &x, &r, &n, &v, false, &[])?;
    for var in [&v, &r, &x] {
        at_zero = w.generalize(&at_zero, var)?;
    }
    let mut at_succ = cons_at(&mut w, &base, &succ_law, &x, &r, &n, &v, true, &[])?;
    for var in [&v, &n, &r, &x] {
        at_succ = w.generalize(&at_succ, var)?;
    }
    let raw_injective = raw_injective(&mut w, &base, &zero_law, &succ_law)?;
    let raw_distinct = raw_distinct(&mut w, &base, &zero_law)?;
    let represented_empty = rep_empty(&mut w, &base, &[])?;
    let xs = variable("xs", &list_type(&a));
    let represented_cons = rep_cons(&mut w, &base, &x, &xs, &[])?;
    let represented_cons = w.generalize(&represented_cons, &xs)?;
    let represented_cons = w.generalize(&represented_cons, &x)?;
    let injective = derived_injective(&mut w, &base, &raw_injective)?;
    let distinct = derived_distinct(&mut w, &base, &raw_distinct)?;
    Ok([
        empty,
        at_zero,
        at_succ,
        raw_injective,
        raw_distinct,
        represented_empty,
        represented_cons,
        injective,
        distinct,
    ]
    .into_iter()
    .zip(constructor_theorems())
    .map(|(proof, (name, _))| NamedProof {
        name,
        proof: proof.cid,
    })
    .collect())
}
