//! Explicit closed definition bodies with readable binder spellings.
//!
//! Callers supply already identified dependency symbols. These builders do not
//! hash, install, check or prove anything; canonical RHS tests pin their bytes.

use serde_json::{Value, json};

use crate::{
    Nat, application, binary, bool_literal, bool_type, if_then_else, lambda, literal, nat_type,
    recursor, successor, typed_binary, typed_variable, variable,
};

/// `λa b. natrec a (λi r. succ r) b`.
#[must_use]
pub fn add() -> Value {
    let (a, b, i, r) = (variable("a"), variable("b"), variable("i"), variable("r"));
    lambda(
        &a,
        lambda(&b, recursor(&a, lambda(&i, lambda(&r, successor(&r))), &b)),
    )
}

/// `λa b. natrec 0 (λi r. add a r) b`.
#[must_use]
pub fn mul(add: &Value) -> Value {
    let (a, b, i, r) = (variable("a"), variable("b"), variable("i"), variable("r"));
    lambda(
        &a,
        lambda(
            &b,
            recursor(
                &literal(&Nat::ZERO),
                lambda(&i, lambda(&r, binary(add, &a, &r))),
                &b,
            ),
        ),
    )
}

/// `λa b. natrec 1 (λi r. mul a r) b`; hence `exp 0 0 = 1`.
#[must_use]
pub fn exp(mul: &Value) -> Value {
    let (a, b, i, r) = (variable("a"), variable("b"), variable("i"), variable("r"));
    lambda(
        &a,
        lambda(
            &b,
            recursor(
                &literal(&Nat::from(1_u8)),
                lambda(&i, lambda(&r, binary(mul, &a, &r))),
                &b,
            ),
        ),
    )
}

/// `λn. natrec 0 (λi r. i) n`.
#[must_use]
pub fn pred() -> Value {
    let (n, i, r) = (variable("n"), variable("i"), variable("r"));
    lambda(
        &n,
        recursor(&literal(&Nat::ZERO), lambda(&i, lambda(&r, i.clone())), &n),
    )
}

/// `λa b. natrec a (λi r. pred r) b`; saturation follows from `pred 0 = 0`.
#[must_use]
pub fn sub(pred: &Value) -> Value {
    let (a, b, i, r) = (variable("a"), variable("b"), variable("i"), variable("r"));
    lambda(
        &a,
        lambda(
            &b,
            recursor(
                &a,
                lambda(&i, lambda(&r, application(pred, &r, nat_type()))),
                &b,
            ),
        ),
    )
}

/// `λn. natrec true (λi r. false) n`, with Bool-valued recursion.
#[must_use]
pub fn zero() -> Value {
    let n = variable("n");
    let i = variable("i");
    let r = typed_variable("r", bool_type());
    lambda(
        &n,
        recursor(
            &bool_literal(true),
            lambda(&i, lambda(&r, bool_literal(false))),
            &n,
        ),
    )
}

/// `λp q. all[p,q]`, matching the ordered conjunction used in HOL rules.
#[must_use]
pub fn and() -> Value {
    let p = typed_variable("p", bool_type());
    let q = typed_variable("q", bool_type());
    lambda(
        &p,
        lambda(&q, json!({"$type":"vc.cov.tm#all","args":[p,q]})),
    )
}

/// `λp q. eq[all[p,q],p]`, the HOL equality definition of implication.
#[must_use]
pub fn imp() -> Value {
    let p = typed_variable("p", bool_type());
    let q = typed_variable("q", bool_type());
    lambda(
        &p,
        lambda(
            &q,
            json!({"$type":"vc.cov.tm#eq","args":[{"$type":"vc.cov.tm#all","args":[p,q]},p]}),
        ),
    )
}

/// `λp. imp p false`.
#[must_use]
pub fn not(imp: &Value) -> Value {
    let p = typed_variable("p", bool_type());
    lambda(
        &p,
        typed_binary(imp, &p, &bool_literal(false), bool_type(), bool_type()),
    )
}

/// `λp q. not (and (not p) (not q))`.
#[must_use]
pub fn or(and: &Value, not: &Value) -> Value {
    let p = typed_variable("p", bool_type());
    let q = typed_variable("q", bool_type());
    let not_p = application(not, &p, bool_type());
    let not_q = application(not, &q, bool_type());
    let both = typed_binary(and, &not_p, &not_q, bool_type(), bool_type());
    lambda(&p, lambda(&q, application(not, &both, bool_type())))
}

/// `λp x y. if p then x else y`; explicitly monomorphic in `ty`.
#[must_use]
pub fn conditional(ty: Value) -> Value {
    let p = typed_variable("p", bool_type());
    let x = typed_variable("x", ty.clone());
    let y = typed_variable("y", ty);
    lambda(&p, lambda(&x, lambda(&y, if_then_else(&p, &x, &y))))
}

/// Bounded quotient search, returning zero for a zero divisor.
///
/// `λa b. if zero? b then 0 else natrec 0
///   (λi q. if zero? (sub (mul b (succ q)) a) then succ q else q) a`.
#[must_use]
pub fn div(mul: &Value, sub: &Value, zero: &Value) -> Value {
    let (a, b, i, q) = (variable("a"), variable("b"), variable("i"), variable("q"));
    let next = successor(&q);
    let product = binary(mul, &b, &next);
    let difference = binary(sub, &product, &a);
    let le = application(zero, &difference, bool_type());
    let step = if_then_else(&le, &next, &q);
    let search = recursor(&literal(&Nat::ZERO), lambda(&i, lambda(&q, step)), &a);
    let divisor_zero = application(zero, &b, bool_type());
    lambda(
        &a,
        lambda(
            &b,
            if_then_else(&divisor_zero, &literal(&Nat::ZERO), &search),
        ),
    )
}
