//! Arithmetic by the derived polymorphic iterator and ordinary Nat induction.
//!
//! Each exported operator is a closed definition over the NEW nominal Nat.
//! Equations, commutativity/associativity and conversions are certificate
//! procedures; no packed literal or legacy arithmetic semantics is invoked.

use super::iter::{self, IteratorProofs};
use super::proof::{Proof, Writer};
use super::recursion::{self, RecursionProofs, apply_eq, argument_eq, fold, head_beta, unfold};
use super::{nat_type, predicate_at, suc, zero};
use crate::typedef::{application, lambda};
use crate::{Hol, NamedProof, equal, forall, function_type, variable};
use covalence_lib_cid::{Bdasl, Cid};
use serde_json::{Value, json};

pub mod special;
fn unary_type() -> Value {
    function_type(&nat_type(), &nat_type())
}
fn binary_type() -> Value {
    function_type(&nat_type(), &unary_type())
}
fn constant(cid: Cid<Bdasl>, ty: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":cid.to_string()},"tys":[],"ty":ty})
}
fn binary(operator: &Value, left: &Value, right: &Value) -> Value {
    application(
        &application(operator, left, &unary_type()),
        right,
        &nat_type(),
    )
}
/// Installed addition constant, recursively iterating successor on the right.
pub fn addition() -> Value {
    constant(special::ADD_DEF_CID, &binary_type())
}
/// Installed multiplication constant, recursively adding the left argument.
pub fn multiplication() -> Value {
    constant(special::MUL_DEF_CID, &binary_type())
}
/// Installed exponentiation constant; its recursion base is successor of zero.
pub fn exponentiation() -> Value {
    constant(special::EXP_DEF_CID, &binary_type())
}
/// Installed predecessor constant, with predecessor of zero equal to zero.
pub fn predecessor() -> Value {
    constant(special::PRED_DEF_CID, &unary_type())
}
/// Installed saturating subtraction constant, recursively taking predecessors.
pub fn subtraction() -> Value {
    constant(special::SUB_DEF_CID, &binary_type())
}
/// Addition of two values of the new Nat.
pub fn add(m: &Value, n: &Value) -> Value {
    binary(&addition(), m, n)
}
/// Multiplication of two values of the new Nat.
pub fn mul(m: &Value, n: &Value) -> Value {
    binary(&multiplication(), m, n)
}
/// Exponentiation of two values of the new Nat.
pub fn exp(m: &Value, n: &Value) -> Value {
    binary(&exponentiation(), m, n)
}
/// Saturating predecessor of a value of the new Nat.
pub fn pred(n: &Value) -> Value {
    application(&predecessor(), n, &nat_type())
}
/// Saturating subtraction of two values of the new Nat.
pub fn sub(m: &Value, n: &Value) -> Value {
    binary(&subtraction(), m, n)
}
/// A unary constructor numeral: no byte interpretation is assumed.
pub fn numeral(n: usize) -> Value {
    (0..n).fold(zero(), |value, _| suc(&value))
}

fn pred_step() -> Value {
    let r = variable("r", &nat_type());
    let k = variable("k", &nat_type());
    lambda(&r, &lambda(&k, &k))
}

/// Canonical closed addition RHS.
pub fn add_body() -> Value {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    lambda(
        &m,
        &lambda(
            &n,
            &iter::iterate_for(&nat_type(), &n, &super::successor(), &m),
        ),
    )
}
/// Canonical closed multiplication RHS.
pub fn mul_body() -> Value {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    lambda(
        &m,
        &lambda(
            &n,
            &iter::iterate_for(
                &nat_type(),
                &n,
                &application(&addition(), &m, &unary_type()),
                &zero(),
            ),
        ),
    )
}
/// Canonical closed exponentiation RHS, giving `0^0=1`.
pub fn exp_body() -> Value {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    lambda(
        &m,
        &lambda(
            &n,
            &iter::iterate_for(
                &nat_type(),
                &n,
                &application(&multiplication(), &m, &unary_type()),
                &numeral(1),
            ),
        ),
    )
}
/// Canonical closed saturating predecessor RHS.
pub fn pred_body() -> Value {
    let n = variable("n", &nat_type());
    lambda(
        &n,
        &recursion::recurse_for(&nat_type(), &zero(), &pred_step(), &n),
    )
}
/// Canonical closed saturating subtraction RHS.
pub fn sub_body() -> Value {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    lambda(
        &m,
        &lambda(&n, &iter::iterate_for(&nat_type(), &n, &predecessor(), &m)),
    )
}
/// Explicit authenticated operator definition blocks for fresh replay bundles.
pub fn definition_values() -> Vec<(Cid<Bdasl>, Value)> {
    [
        (special::ADD_DEF_CID, add_body()),
        (special::MUL_DEF_CID, mul_body()),
        (special::EXP_DEF_CID, exp_body()),
        (special::PRED_DEF_CID, pred_body()),
        (special::SUB_DEF_CID, sub_body()),
    ]
    .into_iter()
    .map(|(cid, body)| {
        (
            cid,
            crate::canonical_syntax(
                &json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body}),
            ),
        )
    })
    .collect()
}
/// Explicit monomorphic term identities, distinct from conservative definitions.
pub fn term_values() -> Vec<(Cid<Bdasl>, Value)> {
    vec![
        (special::ADD_TM_CID, addition()),
        (special::MUL_TM_CID, multiplication()),
        (special::EXP_TM_CID, exponentiation()),
        (special::PRED_TM_CID, predecessor()),
        (special::SUB_TM_CID, subtraction()),
    ]
}

fn universal(vars: &[Value], body: Value) -> Value {
    vars.iter().rev().fold(body, |body, var| forall(var, &body))
}
/// Exact universal statements use installed constants, never inline operators.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    let k = variable("k", &nat_type());
    let law = |name: &str, vars: &[Value], left: Value, right: Value| {
        (name.into(), universal(vars, equal(&[left, right])))
    };
    vec![
        law(
            "add_zero_right",
            std::slice::from_ref(&m),
            add(&m, &zero()),
            m.clone(),
        ),
        law(
            "add_succ_right",
            &[m.clone(), n.clone()],
            add(&m, &suc(&n)),
            suc(&add(&m, &n)),
        ),
        law(
            "add_zero_left",
            std::slice::from_ref(&n),
            add(&zero(), &n),
            n.clone(),
        ),
        law(
            "add_succ_left",
            &[m.clone(), n.clone()],
            add(&suc(&m), &n),
            suc(&add(&m, &n)),
        ),
        law(
            "add_comm",
            &[m.clone(), n.clone()],
            add(&m, &n),
            add(&n, &m),
        ),
        law(
            "add_assoc",
            &[m.clone(), n.clone(), k.clone()],
            add(&add(&m, &n), &k),
            add(&m, &add(&n, &k)),
        ),
        law(
            "mul_zero_right",
            std::slice::from_ref(&m),
            mul(&m, &zero()),
            zero(),
        ),
        law(
            "mul_succ_right",
            &[m.clone(), n.clone()],
            mul(&m, &suc(&n)),
            add(&mul(&m, &n), &m),
        ),
        law(
            "mul_zero_left",
            std::slice::from_ref(&n),
            mul(&zero(), &n),
            zero(),
        ),
        law(
            "mul_succ_left",
            &[m.clone(), n.clone()],
            mul(&suc(&m), &n),
            add(&mul(&m, &n), &n),
        ),
        law(
            "mul_comm",
            &[m.clone(), n.clone()],
            mul(&m, &n),
            mul(&n, &m),
        ),
        law(
            "mul_one_right",
            std::slice::from_ref(&m),
            mul(&m, &numeral(1)),
            m.clone(),
        ),
        law(
            "mul_one_left",
            std::slice::from_ref(&n),
            mul(&numeral(1), &n),
            n.clone(),
        ),
        law(
            "mul_distrib_right",
            &[m.clone(), n.clone(), k.clone()],
            mul(&m, &add(&n, &k)),
            add(&mul(&m, &n), &mul(&m, &k)),
        ),
        law(
            "mul_distrib_left",
            &[m.clone(), n.clone(), k.clone()],
            mul(&add(&m, &n), &k),
            add(&mul(&m, &k), &mul(&n, &k)),
        ),
        law(
            "mul_assoc",
            &[m.clone(), n.clone(), k.clone()],
            mul(&mul(&m, &n), &k),
            mul(&m, &mul(&n, &k)),
        ),
        law(
            "exp_zero",
            std::slice::from_ref(&m),
            exp(&m, &zero()),
            numeral(1),
        ),
        law(
            "exp_succ",
            &[m.clone(), n.clone()],
            exp(&m, &suc(&n)),
            mul(&m, &exp(&m, &n)),
        ),
        law("pred_zero", &[], pred(&zero()), zero()),
        law(
            "pred_succ",
            std::slice::from_ref(&n),
            pred(&suc(&n)),
            n.clone(),
        ),
        law(
            "sub_zero_right",
            std::slice::from_ref(&m),
            sub(&m, &zero()),
            m.clone(),
        ),
        law(
            "sub_succ_right",
            &[m.clone(), n.clone()],
            sub(&m, &suc(&n)),
            pred(&sub(&m, &n)),
        ),
        law(
            "sub_zero_left",
            std::slice::from_ref(&n),
            sub(&zero(), &n),
            zero(),
        ),
        ("iter_add".into(), {
            let a = crate::type_variable("A");
            let f = variable("f", &function_type(&a, &a));
            let x = variable("x", &a);
            universal(
                &[m.clone(), n.clone(), f.clone(), x.clone()],
                equal(&[
                    iter::iterate_for(&a, &add(&m, &n), &f, &x),
                    iter::iterate_for(&a, &m, &f, &iter::iterate_for(&a, &n, &f, &x)),
                ]),
            )
        }),
        ("iter_mul".into(), {
            let a = crate::type_variable("A");
            let f = variable("f", &function_type(&a, &a));
            let x = variable("x", &a);
            let repeated = iter::iteration_function_for(&a, &n, &f);
            universal(
                &[m.clone(), n.clone(), f.clone(), x.clone()],
                equal(&[
                    iter::iterate_for(&a, &mul(&m, &n), &f, &x),
                    iter::iterate_for(&a, &m, &repeated, &x),
                ]),
            )
        }),
        law(
            "add_two_three",
            &[],
            add(&numeral(2), &numeral(3)),
            numeral(5),
        ),
        law(
            "mul_two_three",
            &[],
            mul(&numeral(2), &numeral(3)),
            numeral(6),
        ),
        ("iter_add_fun".into(), {
            let a = crate::type_variable("A");
            let f = variable("f", &function_type(&a, &a));
            let x = variable("x", &a);
            universal(
                &[m.clone(), n.clone(), f.clone()],
                equal(&[
                    iter::iteration_function_for(&a, &add(&m, &n), &f),
                    lambda(
                        &x,
                        &iter::iterate_for(&a, &m, &f, &iter::iterate_for(&a, &n, &f, &x)),
                    ),
                ]),
            )
        }),
        ("iter_mul_fun".into(), {
            let a = crate::type_variable("A");
            let f = variable("f", &function_type(&a, &a));
            let repeated = iter::iteration_function_for(&a, &n, &f);
            universal(
                &[m.clone(), n.clone(), f.clone()],
                equal(&[
                    iter::iteration_function_for(&a, &mul(&m, &n), &f),
                    iter::iteration_function_for(&a, &m, &repeated),
                ]),
            )
        }),
    ]
}

fn binary_left_eq<E>(
    w: &mut Writer<'_, '_, E>,
    operator: &Value,
    proof: &Proof,
    right: &Value,
) -> Result<Proof, E> {
    let applied = argument_eq(w, operator, proof)?;
    apply_eq(w, &applied, right)
}
fn binary_right_eq<E>(
    w: &mut Writer<'_, '_, E>,
    operator: &Value,
    left: &Value,
    proof: &Proof,
) -> Result<Proof, E> {
    let function = application(operator, left, &unary_type());
    argument_eq(w, &function, proof)
}

fn spec<E>(
    w: &mut Writer<'_, '_, E>,
    proof: &Proof,
    args: &[Value],
    assumptions: &[Value],
) -> Result<Proof, E> {
    let mut proof = w.lift(proof, assumptions)?;
    for arg in args {
        proof = w.specialize(&proof, arg)?;
    }
    Ok(proof)
}
fn generalize<E>(w: &mut Writer<'_, '_, E>, proof: &Proof, vars: &[Value]) -> Result<Proof, E> {
    let mut proof = proof.clone();
    for var in vars.iter().rev() {
        proof = w.generalize(&proof, var)?;
    }
    Ok(proof)
}
fn induction_result<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    predicate: &Value,
    base: &Proof,
    step: &Proof,
    index: &Value,
) -> Result<Proof, E> {
    let base = fold(w, base, &predicate_at(predicate, &zero()))?;
    let step = fold(w, step, &predicate_at(predicate, &suc(index)))?;
    let step = w.discharge(&step)?;
    let step = w.generalize(&step, index)?;
    let closure = w.conjoin(&[base, step])?;
    let principle = w.lift(induction, &closure.assumptions)?;
    let principle = w.specialize(&principle, predicate)?;
    let all = w.mp(&principle, &closure)?;
    let at_index = w.specialize(&all, index)?;
    let result = unfold(w, &at_index)?;
    w.generalize(&result, index)
}
fn instantiate_nat<E>(w: &mut Writer<'_, '_, E>, proof: &Proof) -> Result<Proof, E> {
    fn replace(value: &Value) -> Value {
        if value["$type"] == "vc.cov.ty#var" && value["name"] == "A" {
            return nat_type();
        }
        match value {
            Value::Array(xs) => Value::Array(xs.iter().map(replace).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), replace(v)))
                    .collect(),
            ),
            _ => value.clone(),
        }
    }
    let cid=w.hol.submit(&json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":proof.cid},"types":{"A":nat_type()}}))?;
    Ok(w.wrap(cid, replace(&proof.term), &[]))
}
struct Equations {
    add_zero: Proof,
    add_succ: Proof,
    mul_zero: Proof,
    mul_succ: Proof,
    exp_zero: Proof,
    exp_succ: Proof,
    pred_zero: Proof,
    pred_succ: Proof,
    sub_zero: Proof,
    sub_succ: Proof,
}
fn operator_equation<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    args: &[Value],
) -> Result<Proof, E> {
    let mut equation = definition.clone();
    for arg in args {
        equation = apply_eq(w, &equation, arg)?;
    }
    let normalized = head_beta(w, &equation.term["args"][1], &equation.assumptions)?;
    w.transitivity(&equation, &normalized)
}
fn predecessor_equations<E>(
    w: &mut Writer<'_, '_, E>,
    zero_law: &Proof,
    succ_law: &Proof,
) -> Result<(Proof, Proof), E> {
    let definition = super::definition(w, &predecessor(), &pred_body())?;
    let at_zero = operator_equation(w, &definition, &[zero()])?;
    let zero_law = spec(w, zero_law, &[zero(), pred_step()], &[])?;
    let zero_eq = w.transitivity(&at_zero, &zero_law)?;
    let n = variable("n", &nat_type());
    let at_succ = operator_equation(w, &definition, &[suc(&n)])?;
    let succ_law = spec(w, succ_law, &[zero(), pred_step(), n.clone()], &[])?;
    let succ_eq = w.transitivity(&at_succ, &succ_law)?;
    let reduced = head_beta(w, &succ_eq.term["args"][1], &[])?;
    let succ_eq = w.transitivity(&succ_eq, &reduced)?;
    Ok((zero_eq, w.generalize(&succ_eq, &n)?))
}

struct IteratedOperator {
    operator: Value,
    body: Value,
    function: Value,
    base: Value,
}

fn iterator_equations<E>(
    w: &mut Writer<'_, '_, E>,
    zero_law: &Proof,
    succ_law: &Proof,
    iteration: &IteratedOperator,
    left: &Value,
    commutation: Option<&Proof>,
) -> Result<(Proof, Proof), E> {
    let operator = &iteration.operator;
    let function = &iteration.function;
    let base = &iteration.base;
    let definition = super::definition(w, operator, &iteration.body)?;
    let n = variable("n", &nat_type());
    let at_zero = operator_equation(w, &definition, &[left.clone(), zero()])?;
    let zero_eq = spec(w, zero_law, &[function.clone(), base.clone()], &[])?;
    let zero_eq = w.transitivity(&at_zero, &zero_eq)?;
    let at_succ = operator_equation(w, &definition, &[left.clone(), suc(&n)])?;
    let succ_eq = spec(
        w,
        succ_law,
        &[n.clone(), function.clone(), base.clone()],
        &[],
    )?;
    let succ_eq = w.transitivity(&at_succ, &succ_eq)?;
    let at_n = operator_equation(w, &definition, &[left.clone(), n.clone()])?;
    let reversed = w.symmetry(&at_n)?;
    let mapped = argument_eq(w, function, &reversed)?;
    let succ_eq = w.transitivity(&succ_eq, &mapped)?;
    let succ_eq = if let Some(commutation) = commutation {
        let swapped = spec(
            w,
            commutation,
            &[left.clone(), binary(operator, left, &n)],
            &[],
        )?;
        w.transitivity(&succ_eq, &swapped)?
    } else {
        succ_eq
    };
    Ok((
        w.generalize(&zero_eq, left)?,
        generalize(w, &succ_eq, &[left.clone(), n])?,
    ))
}
fn equations<E>(
    w: &mut Writer<'_, '_, E>,
    rec: &RecursionProofs,
    iterator: &IteratorProofs,
    induction: &Proof,
) -> Result<(Equations, AdditionProofs), E> {
    let iz = instantiate_nat(w, &iterator.zero)?;
    let is = instantiate_nat(w, &iterator.succ)?;
    let rz = instantiate_nat(w, &rec.zero)?;
    let rs = instantiate_nat(w, &rec.succ)?;
    let m = variable("m", &nat_type());
    let (add_zero, add_succ) = iterator_equations(
        w,
        &iz,
        &is,
        &IteratedOperator {
            operator: addition(),
            body: add_body(),
            function: super::successor(),
            base: m.clone(),
        },
        &m,
        None,
    )?;
    let adds = addition_proofs(w, induction, &add_zero, &add_succ)?;
    let (mul_zero, mul_succ) = iterator_equations(
        w,
        &iz,
        &is,
        &IteratedOperator {
            operator: multiplication(),
            body: mul_body(),
            function: application(&addition(), &m, &unary_type()),
            base: zero(),
        },
        &m,
        Some(&adds.comm),
    )?;
    let (exp_zero, exp_succ) = iterator_equations(
        w,
        &iz,
        &is,
        &IteratedOperator {
            operator: exponentiation(),
            body: exp_body(),
            function: application(&multiplication(), &m, &unary_type()),
            base: numeral(1),
        },
        &m,
        None,
    )?;
    let (pred_zero, pred_succ) = predecessor_equations(w, &rz, &rs)?;
    let (sub_zero, sub_succ) = iterator_equations(
        w,
        &iz,
        &is,
        &IteratedOperator {
            operator: subtraction(),
            body: sub_body(),
            function: predecessor(),
            base: m.clone(),
        },
        &m,
        None,
    )?;
    Ok((
        Equations {
            add_zero,
            add_succ,
            mul_zero,
            mul_succ,
            exp_zero,
            exp_succ,
            pred_zero,
            pred_succ,
            sub_zero,
            sub_succ,
        },
        adds,
    ))
}

struct AdditionProofs {
    zero_left: Proof,
    succ_left: Proof,
    comm: Proof,
    assoc: Proof,
}
fn addition_proofs<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    add_zero: &Proof,
    add_succ: &Proof,
) -> Result<AdditionProofs, E> {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    let k = variable("k", &nat_type());
    let p = lambda(&n, &equal(&[add(&zero(), &n), n.clone()]));
    let base = spec(w, add_zero, &[zero()], &[])?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let step = spec(w, add_succ, &[zero(), n.clone()], &assumptions)?;
    let mapped = argument_eq(w, &super::successor(), &hypothesis)?;
    let step = w.transitivity(&step, &mapped)?;
    let zero_left = induction_result(w, induction, &p, &base, &step, &n)?;
    let p = lambda(&n, &equal(&[add(&suc(&m), &n), suc(&add(&m, &n))]));
    let left = spec(w, add_zero, &[suc(&m)], &[])?;
    let right = spec(w, add_zero, std::slice::from_ref(&m), &[])?;
    let right = argument_eq(w, &super::successor(), &right)?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, add_succ, &[suc(&m), n.clone()], &assumptions)?;
    let mapped = argument_eq(w, &super::successor(), &hypothesis)?;
    let left = w.transitivity(&left, &mapped)?;
    let right = spec(w, add_succ, &[m.clone(), n.clone()], &assumptions)?;
    let right = argument_eq(w, &super::successor(), &right)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let succ_left = induction_result(w, induction, &p, &base, &step, &n)?;
    let succ_left = w.generalize(&succ_left, &m)?;
    let p = lambda(&n, &equal(&[add(&m, &n), add(&n, &m)]));
    let left = spec(w, add_zero, std::slice::from_ref(&m), &[])?;
    let right = spec(w, &zero_left, std::slice::from_ref(&m), &[])?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, add_succ, &[m.clone(), n.clone()], &assumptions)?;
    let mapped = argument_eq(w, &super::successor(), &hypothesis)?;
    let left = w.transitivity(&left, &mapped)?;
    let right = spec(w, &succ_left, &[n.clone(), m.clone()], &assumptions)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let comm = induction_result(w, induction, &p, &base, &step, &n)?;
    let comm = w.generalize(&comm, &m)?;
    let p = lambda(&k, &equal(&[add(&add(&m, &n), &k), add(&m, &add(&n, &k))]));
    let left = spec(w, add_zero, &[add(&m, &n)], &[])?;
    let right = spec(w, add_zero, std::slice::from_ref(&n), &[])?;
    let right = binary_right_eq(w, &addition(), &m, &right)?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &k)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, add_succ, &[add(&m, &n), k.clone()], &assumptions)?;
    let mapped = argument_eq(w, &super::successor(), &hypothesis)?;
    let left = w.transitivity(&left, &mapped)?;
    let right = spec(w, add_succ, &[n.clone(), k.clone()], &assumptions)?;
    let right = binary_right_eq(w, &addition(), &m, &right)?;
    let next = spec(w, add_succ, &[m.clone(), add(&n, &k)], &assumptions)?;
    let right = w.transitivity(&right, &next)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let assoc = induction_result(w, induction, &p, &base, &step, &k)?;
    let assoc = generalize(w, &assoc, &[m.clone(), n.clone()])?;
    Ok(AdditionProofs {
        zero_left,
        succ_left,
        comm,
        assoc,
    })
}

/// Checked additive swap `((a+b)+c)=(a+c)+b`, assembled from commutativity
/// and associativity; this is convenient when proving multiplication.
fn add_swap<E>(
    w: &mut Writer<'_, '_, E>,
    add: &AdditionProofs,
    a: &Value,
    b: &Value,
    c: &Value,
    assumptions: &[Value],
) -> Result<Proof, E> {
    let first = spec(
        w,
        &add.assoc,
        &[a.clone(), b.clone(), c.clone()],
        assumptions,
    )?;
    let middle = spec(w, &add.comm, &[b.clone(), c.clone()], assumptions)?;
    let middle = binary_right_eq(w, &addition(), a, &middle)?;
    let first = w.transitivity(&first, &middle)?;
    let last = spec(
        w,
        &add.assoc,
        &[a.clone(), c.clone(), b.clone()],
        assumptions,
    )?;
    let last = w.symmetry(&last)?;
    w.transitivity(&first, &last)
}
struct MultiplicationProofs {
    zero_left: Proof,
    succ_left: Proof,
    comm: Proof,
    one_right: Proof,
    one_left: Proof,
    distrib_right: Proof,
    distrib_left: Proof,
    assoc: Proof,
}
fn multiplication_proofs<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    eq: &Equations,
    adds: &AdditionProofs,
) -> Result<MultiplicationProofs, E> {
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    let k = variable("k", &nat_type());
    let p = lambda(&n, &equal(&[mul(&zero(), &n), zero()]));
    let base = spec(w, &eq.mul_zero, &[zero()], &[])?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, &eq.mul_succ, &[zero(), n.clone()], &assumptions)?;
    let mapped = binary_left_eq(w, &addition(), &hypothesis, &zero())?;
    let left = w.transitivity(&left, &mapped)?;
    let tail = spec(w, &eq.add_zero, &[zero()], &assumptions)?;
    let step = w.transitivity(&left, &tail)?;
    let zero_left = induction_result(w, induction, &p, &base, &step, &n)?;
    let p = lambda(&n, &equal(&[mul(&suc(&m), &n), add(&mul(&m, &n), &n)]));
    let left = spec(w, &eq.mul_zero, &[suc(&m)], &[])?;
    let inner = spec(w, &eq.mul_zero, std::slice::from_ref(&m), &[])?;
    let right = binary_left_eq(w, &addition(), &inner, &zero())?;
    let last = spec(w, &eq.add_zero, &[zero()], &[])?;
    let right = w.transitivity(&right, &last)?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, &eq.mul_succ, &[suc(&m), n.clone()], &assumptions)?;
    let mapped = binary_left_eq(w, &addition(), &hypothesis, &suc(&m))?;
    let left = w.transitivity(&left, &mapped)?;
    let next = spec(
        w,
        &eq.add_succ,
        &[add(&mul(&m, &n), &n), m.clone()],
        &assumptions,
    )?;
    let left = w.transitivity(&left, &next)?;
    let swap = add_swap(w, adds, &mul(&m, &n), &n, &m, &assumptions)?;
    let swap = argument_eq(w, &super::successor(), &swap)?;
    let left = w.transitivity(&left, &swap)?;
    let right = spec(w, &eq.mul_succ, &[m.clone(), n.clone()], &assumptions)?;
    let right = binary_left_eq(w, &addition(), &right, &suc(&n))?;
    let next = spec(
        w,
        &eq.add_succ,
        &[add(&mul(&m, &n), &m), n.clone()],
        &assumptions,
    )?;
    let right = w.transitivity(&right, &next)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let succ_left = induction_result(w, induction, &p, &base, &step, &n)?;
    let succ_left = w.generalize(&succ_left, &m)?;
    let p = lambda(&n, &equal(&[mul(&m, &n), mul(&n, &m)]));
    let left = spec(w, &eq.mul_zero, std::slice::from_ref(&m), &[])?;
    let right = spec(w, &zero_left, std::slice::from_ref(&m), &[])?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, &eq.mul_succ, &[m.clone(), n.clone()], &assumptions)?;
    let mapped = binary_left_eq(w, &addition(), &hypothesis, &m)?;
    let left = w.transitivity(&left, &mapped)?;
    let right = spec(w, &succ_left, &[n.clone(), m.clone()], &assumptions)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let comm = induction_result(w, induction, &p, &base, &step, &n)?;
    let comm = w.generalize(&comm, &m)?;
    let first = spec(w, &eq.mul_succ, &[m.clone(), zero()], &[])?;
    let zero_product = spec(w, &eq.mul_zero, std::slice::from_ref(&m), &[])?;
    let zero_product = binary_left_eq(w, &addition(), &zero_product, &m)?;
    let first = w.transitivity(&first, &zero_product)?;
    let last = spec(w, &adds.zero_left, std::slice::from_ref(&m), &[])?;
    let one_right = w.transitivity(&first, &last)?;
    let one_right = w.generalize(&one_right, &m)?;
    let first = spec(w, &comm, &[numeral(1), n.clone()], &[])?;
    let last = spec(w, &one_right, std::slice::from_ref(&n), &[])?;
    let one_left = w.transitivity(&first, &last)?;
    let one_left = w.generalize(&one_left, &n)?;
    // Distribute over addition in the right operand by induction on its last summand.
    let p = lambda(
        &k,
        &equal(&[mul(&m, &add(&n, &k)), add(&mul(&m, &n), &mul(&m, &k))]),
    );
    let add_zero = spec(w, &eq.add_zero, std::slice::from_ref(&n), &[])?;
    let left = binary_right_eq(w, &multiplication(), &m, &add_zero)?;
    let mul_zero = spec(w, &eq.mul_zero, std::slice::from_ref(&m), &[])?;
    let right = binary_right_eq(w, &addition(), &mul(&m, &n), &mul_zero)?;
    let tail = spec(w, &eq.add_zero, &[mul(&m, &n)], &[])?;
    let right = w.transitivity(&right, &tail)?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &k)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let add_step = spec(w, &eq.add_succ, &[n.clone(), k.clone()], &assumptions)?;
    let left = binary_right_eq(w, &multiplication(), &m, &add_step)?;
    let next = spec(w, &eq.mul_succ, &[m.clone(), add(&n, &k)], &assumptions)?;
    let left = w.transitivity(&left, &next)?;
    let mapped = binary_left_eq(w, &addition(), &hypothesis, &m)?;
    let left = w.transitivity(&left, &mapped)?;
    let reassoc = spec(
        w,
        &adds.assoc,
        &[mul(&m, &n), mul(&m, &k), m.clone()],
        &assumptions,
    )?;
    let left = w.transitivity(&left, &reassoc)?;
    let inner = spec(w, &eq.mul_succ, &[m.clone(), k.clone()], &assumptions)?;
    let right = binary_right_eq(w, &addition(), &mul(&m, &n), &inner)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let distrib_right = induction_result(w, induction, &p, &base, &step, &k)?;
    let distrib_right = generalize(w, &distrib_right, &[m.clone(), n.clone()])?;
    let first = spec(w, &comm, &[add(&m, &n), k.clone()], &[])?;
    let next = spec(w, &distrib_right, &[k.clone(), m.clone(), n.clone()], &[])?;
    let first = w.transitivity(&first, &next)?;
    let inner = spec(w, &comm, &[k.clone(), m.clone()], &[])?;
    let mapped = binary_left_eq(w, &addition(), &inner, &mul(&k, &n))?;
    let first = w.transitivity(&first, &mapped)?;
    let inner = spec(w, &comm, &[k.clone(), n.clone()], &[])?;
    let mapped = binary_right_eq(w, &addition(), &mul(&m, &k), &inner)?;
    let distrib_left = w.transitivity(&first, &mapped)?;
    let distrib_left = generalize(w, &distrib_left, &[m.clone(), n.clone(), k.clone()])?;
    let p = lambda(&k, &equal(&[mul(&mul(&m, &n), &k), mul(&m, &mul(&n, &k))]));
    let left = spec(w, &eq.mul_zero, &[mul(&m, &n)], &[])?;
    let inner = spec(w, &eq.mul_zero, std::slice::from_ref(&n), &[])?;
    let right = binary_right_eq(w, &multiplication(), &m, &inner)?;
    let tail = spec(w, &eq.mul_zero, std::slice::from_ref(&m), &[])?;
    let right = w.transitivity(&right, &tail)?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &k)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let left = spec(w, &eq.mul_succ, &[mul(&m, &n), k.clone()], &assumptions)?;
    let mapped = binary_left_eq(w, &addition(), &hypothesis, &mul(&m, &n))?;
    let left = w.transitivity(&left, &mapped)?;
    let inner = spec(w, &eq.mul_succ, &[n.clone(), k.clone()], &assumptions)?;
    let right = binary_right_eq(w, &multiplication(), &m, &inner)?;
    let next = spec(
        w,
        &distrib_right,
        &[m.clone(), mul(&n, &k), n.clone()],
        &assumptions,
    )?;
    let right = w.transitivity(&right, &next)?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let assoc = induction_result(w, induction, &p, &base, &step, &k)?;
    let assoc = generalize(w, &assoc, &[m.clone(), n.clone()])?;
    Ok(MultiplicationProofs {
        zero_left,
        succ_left,
        comm,
        one_right,
        one_left,
        distrib_right,
        distrib_left,
        assoc,
    })
}

fn subtraction_zero_left<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    eq: &Equations,
) -> Result<Proof, E> {
    let n = variable("n", &nat_type());
    let p = lambda(&n, &equal(&[sub(&zero(), &n), zero()]));
    let base = spec(w, &eq.sub_zero, &[zero()], &[])?;
    let assumptions = vec![predicate_at(&p, &n)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let first = spec(w, &eq.sub_succ, &[zero(), n.clone()], &assumptions)?;
    let mapped = argument_eq(w, &predecessor(), &hypothesis)?;
    let first = w.transitivity(&first, &mapped)?;
    let last = w.lift(&eq.pred_zero, &assumptions)?;
    let step = w.transitivity(&first, &last)?;
    induction_result(w, induction, &p, &base, &step, &n)
}
/// The four ordinary universal arithmetic certificates needed by conversion.
/// These are bookkeeping claims; each callback still authenticates/replays them.
pub(super) struct ConversionLaws {
    pub add_zero_right: Proof,
    pub add_succ_right: Proof,
    pub mul_zero_right: Proof,
    pub mul_succ_right: Proof,
}
pub(super) fn convert_add<E>(
    w: &mut Writer<'_, '_, E>,
    zero_law: &Proof,
    succ_law: &Proof,
    m: usize,
    n: usize,
) -> Result<Proof, E> {
    if n == 0 {
        return spec(w, zero_law, &[numeral(m)], &[]);
    }
    let equation = spec(w, succ_law, &[numeral(m), numeral(n - 1)], &[])?;
    let smaller = convert_add(w, zero_law, succ_law, m, n - 1)?;
    let mapped = argument_eq(w, &super::successor(), &smaller)?;
    w.transitivity(&equation, &mapped)
}
pub(super) fn convert_mul<E>(
    w: &mut Writer<'_, '_, E>,
    laws: &ConversionLaws,
    m: usize,
    n: usize,
) -> Result<Proof, E> {
    if n == 0 {
        return spec(w, &laws.mul_zero_right, &[numeral(m)], &[]);
    }
    let equation = spec(w, &laws.mul_succ_right, &[numeral(m), numeral(n - 1)], &[])?;
    let smaller = convert_mul(w, laws, m, n - 1)?;
    let mapped = binary_left_eq(w, &addition(), &smaller, &numeral(m))?;
    let equation = w.transitivity(&equation, &mapped)?;
    let reduced = convert_add(
        w,
        &laws.add_zero_right,
        &laws.add_succ_right,
        m * (n - 1),
        m,
    )?;
    w.transitivity(&equation, &reduced)
}
/// Derive arithmetic after the fully generic recursion and induction proofs.
/// This internal entry point shares the same callback stream with root's index.
pub(super) fn derive_arithmetic<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    recursion: &RecursionProofs,
    iterator: &IteratorProofs,
) -> Result<Vec<Proof>, E> {
    let (eq, adds) = equations(w, recursion, iterator, induction)?;
    let muls = multiplication_proofs(w, induction, &eq, &adds)?;
    let sub_zero_left = subtraction_zero_left(w, induction, &eq)?;
    let (iter_add, iter_mul) = iteration_arithmetic(w, induction, iterator, &adds, &muls)?;
    let iter_add_fun = iteration_function_law(w, &iter_add, true)?;
    let iter_mul_fun = iteration_function_law(w, &iter_mul, false)?;
    let add_example = convert_add(w, &eq.add_zero, &eq.add_succ, 2, 3)?;
    let conversions = ConversionLaws {
        add_zero_right: eq.add_zero.clone(),
        add_succ_right: eq.add_succ.clone(),
        mul_zero_right: eq.mul_zero.clone(),
        mul_succ_right: eq.mul_succ.clone(),
    };
    let mul_example = convert_mul(w, &conversions, 2, 3)?;
    Ok(vec![
        eq.add_zero,
        eq.add_succ,
        adds.zero_left,
        adds.succ_left,
        adds.comm,
        adds.assoc,
        eq.mul_zero,
        eq.mul_succ,
        muls.zero_left,
        muls.succ_left,
        muls.comm,
        muls.one_right,
        muls.one_left,
        muls.distrib_right,
        muls.distrib_left,
        muls.assoc,
        eq.exp_zero,
        eq.exp_succ,
        eq.pred_zero,
        eq.pred_succ,
        eq.sub_zero,
        eq.sub_succ,
        sub_zero_left,
        iter_add,
        iter_mul,
        add_example,
        mul_example,
        iter_add_fun,
        iter_mul_fun,
    ])
}
/// Prove the universal arithmetic library and two constructor-numeral examples.
/// Every result is a claimed certificate address until authenticated fresh replay.
pub fn run_arithmetic_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let base = super::foundation(&mut w)?;
    let (injectivity, distinct) = super::constructors(&mut w, &base)?;
    let induction = super::induction(&mut w, &base)?;
    let recursion = recursion::derive_recursion(&mut w, &induction, &injectivity, &distinct)?;
    let iterator = iter::derive_iterator(&mut w, &recursion, &induction)?;
    let proofs = derive_arithmetic(&mut w, &induction, &recursion, &iterator)?;
    Ok(proofs
        .into_iter()
        .zip(expected_theorems())
        .map(|(proof, (name, _))| NamedProof {
            name,
            proof: proof.cid,
        })
        .collect())
}

fn iteration_type(result: &Value) -> Value {
    function_type(result, result)
}
fn iteration_function_law<E>(
    w: &mut Writer<'_, '_, E>,
    law: &Proof,
    addition: bool,
) -> Result<Proof, E> {
    let a = crate::type_variable("A");
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    let f = variable("f", &iteration_type(&a));
    let x = variable("x", &a);
    let pointwise = spec(w, law, &[m.clone(), n.clone(), f.clone(), x.clone()], &[])?;
    let (left, right, pointwise) = if addition {
        let left = iter::iteration_function_for(&a, &add(&m, &n), &f);
        let body = iter::iterate_for(&a, &m, &f, &iter::iterate_for(&a, &n, &f, &x));
        let right = lambda(&x, &body);
        let beta = w.beta(&application(&right, &x, &a), &[])?;
        let beta = w.symmetry(&beta)?;
        let pointwise = w.transitivity(&pointwise, &beta)?;
        (left, right, pointwise)
    } else {
        (
            iter::iteration_function_for(&a, &mul(&m, &n), &f),
            iter::iteration_function_for(&a, &m, &iter::iteration_function_for(&a, &n, &f)),
            pointwise,
        )
    };
    let cid = w.hol.submit(&json!({
        "$type":"vc.cov.proof#funExt", "premise":{"$link":pointwise.cid}, "var":x
    }))?;
    let result = w.wrap(cid, equal(&[left, right]), &[]);
    generalize(w, &result, &[m, n, f])
}
fn iter_count_eq<E>(
    w: &mut Writer<'_, '_, E>,
    result: &Value,
    count: &Proof,
    function: &Value,
    start: &Value,
) -> Result<Proof, E> {
    let applied = argument_eq(w, &iter::iterator_for(result), count)?;
    let applied = apply_eq(w, &applied, function)?;
    apply_eq(w, &applied, start)
}
fn iteration_arithmetic<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    iterator: &IteratorProofs,
    adds: &AdditionProofs,
    muls: &MultiplicationProofs,
) -> Result<(Proof, Proof), E> {
    let a = crate::type_variable("A");
    let m = variable("m", &nat_type());
    let n = variable("n", &nat_type());
    let f = variable("f", &iteration_type(&a));
    let x = variable("x", &a);
    let iterate = |count: &Value, start: &Value| iter::iterate_for(&a, count, &f, start);
    let p = lambda(
        &m,
        &equal(&[iterate(&add(&m, &n), &x), iterate(&m, &iterate(&n, &x))]),
    );
    let count = spec(w, &adds.zero_left, std::slice::from_ref(&n), &[])?;
    let left = iter_count_eq(w, &a, &count, &f, &x)?;
    let right = spec(w, &iterator.zero, &[f.clone(), iterate(&n, &x)], &[])?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &m)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let count = spec(w, &adds.succ_left, &[m.clone(), n.clone()], &assumptions)?;
    let left = iter_count_eq(w, &a, &count, &f, &x)?;
    let next = spec(
        w,
        &iterator.succ,
        &[add(&m, &n), f.clone(), x.clone()],
        &assumptions,
    )?;
    let left = w.transitivity(&left, &next)?;
    let mapped = argument_eq(w, &f, &hypothesis)?;
    let left = w.transitivity(&left, &mapped)?;
    let right = spec(
        w,
        &iterator.succ,
        &[m.clone(), f.clone(), iterate(&n, &x)],
        &assumptions,
    )?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let iter_add = induction_result(w, induction, &p, &base, &step, &m)?;
    let iter_add = spec(w, &iter_add, std::slice::from_ref(&m), &[])?;
    let iter_add = generalize(w, &iter_add, &[m.clone(), n.clone(), f.clone(), x.clone()])?;
    let repeated = iter::iteration_function_for(&a, &n, &f);
    let p = lambda(
        &m,
        &equal(&[
            iterate(&mul(&m, &n), &x),
            iter::iterate_for(&a, &m, &repeated, &x),
        ]),
    );
    let count = spec(w, &muls.zero_left, std::slice::from_ref(&n), &[])?;
    let left = iter_count_eq(w, &a, &count, &f, &x)?;
    let next = spec(w, &iterator.zero, &[f.clone(), x.clone()], &[])?;
    let left = w.transitivity(&left, &next)?;
    let right = spec(w, &iterator.zero, &[repeated.clone(), x.clone()], &[])?;
    let right = w.symmetry(&right)?;
    let base = w.transitivity(&left, &right)?;
    let assumptions = vec![predicate_at(&p, &m)];
    let hypothesis = w.assumption(&assumptions, 0)?;
    let hypothesis = unfold(w, &hypothesis)?;
    let count = spec(w, &muls.succ_left, &[m.clone(), n.clone()], &assumptions)?;
    let swapped = spec(w, &adds.comm, &[mul(&m, &n), n.clone()], &assumptions)?;
    let count = w.transitivity(&count, &swapped)?;
    let left = iter_count_eq(w, &a, &count, &f, &x)?;
    let next = spec(
        w,
        &iter_add,
        &[n.clone(), mul(&m, &n), f.clone(), x.clone()],
        &assumptions,
    )?;
    let left = w.transitivity(&left, &next)?;
    let mapped = argument_eq(w, &repeated, &hypothesis)?;
    let left = w.transitivity(&left, &mapped)?;
    let right = spec(
        w,
        &iterator.succ,
        &[m.clone(), repeated.clone(), x.clone()],
        &assumptions,
    )?;
    let right = w.symmetry(&right)?;
    let step = w.transitivity(&left, &right)?;
    let iter_mul = induction_result(w, induction, &p, &base, &step, &m)?;
    let iter_mul = spec(w, &iter_mul, std::slice::from_ref(&m), &[])?;
    let iter_mul = generalize(w, &iter_mul, &[m, n, f, x])?;
    Ok((iter_add, iter_mul))
}
