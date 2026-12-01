//! Generic iteration over the Ind-derived Nat, defined through its recursor.
//!
//! `iter : Nat -> (A -> A) -> A -> A` takes the count, endomap and initial
//! value. Its recursor step receives the accumulator before the ignored index.
//! Every law below is emitted as ordinary HOL certificates, including fusion
//! with its explicit commuting-square hypothesis across independent `A`/`B`.

use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use serde_json::{Value, json};

use super::proof::{Proof, Writer};
use super::recursion::{
    RecursionProofs, apply_eq, argument_eq, fold, head_beta, induction_result, unfold,
};
use super::{nat_type, predicate_at, suc, zero};
use crate::typedef::{application, lambda};
use crate::{Hol, NamedProof, equal, forall, function_type, imp, type_variable, variable};

/// Ordinary closed iterator scheme, with the explicit result type parameter `A`.
pub const ITER_DEF_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\xee\x2e\x2d\x15\x6f\x75\x30\x4d\x14\x79\xaf\x61\x41\x47\x24\xb7\xbc\x65\x66\xb5\xa5\x2b\x5b\xcc\xb4\xe4\x41\xc6\xbe\xc8\x18\x99");
/// Generic `A`-instance constant term, a different domain from its definition.
pub const ITER_TM_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\x0a\xf3\xeb\xca\x31\xd4\xb4\x07\x03\x2d\x2b\x8c\x97\x6e\x89\xfb\x74\x30\x21\x16\x5b\x61\xde\xa5\x65\x6b\xfa\x4b\x87\xd7\x1f\x5f");
/// Explicit Boolean-result iterator constant term.
pub const ITER_BOOL_TM_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\x60\xfc\x75\x66\xca\x69\x04\xca\x17\x04\x9c\x9c\xbe\xb5\x7d\x60\xaa\x0d\x12\xf6\x30\x41\xce\x1b\xd9\x88\x8f\x31\x3c\x50\xe3\xd7");
/// Explicit new-Nat-result iterator constant term.
pub const ITER_NAT_TM_CID: Cid<Bdasl> = Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\xd8\x9d\x67\x8a\x7e\x6d\x02\x3c\xf7\x37\x3a\xf1\xb0\x04\xd3\x37\xdd\xb4\x50\x71\x6a\xe1\x06\x05\x75\x42\xd5\xda\x8d\x26\x99\x73");

fn a_type() -> Value {
    type_variable("A")
}
fn endomap(result: &Value) -> Value {
    function_type(result, result)
}
/// The iterator's authenticated complete type at an explicit result type.
pub fn iterator_type_for(result: &Value) -> Value {
    function_type(
        &nat_type(),
        &function_type(&endomap(result), &endomap(result)),
    )
}
/// Explicit type instance of the same polymorphic iterator definition.
pub fn iterator_for(result: &Value) -> Value {
    json!({"$type":"vc.cov.tm#const","def":{"$link":ITER_DEF_CID.to_string()},"tys":[result],"ty":iterator_type_for(result)})
}
/// Generic `A`-instance iterator constant term.
pub fn iterator() -> Value {
    iterator_for(&a_type())
}
/// Partially apply a typed iterator to count and endomap.
pub fn iteration_function_for(result: &Value, n: &Value, f: &Value) -> Value {
    application(
        &application(
            &iterator_for(result),
            n,
            &function_type(&endomap(result), &endomap(result)),
        ),
        f,
        &endomap(result),
    )
}
/// Iterate at an explicit result type, in count, endomap, initial-value order.
pub fn iterate_for(result: &Value, n: &Value, f: &Value, x: &Value) -> Value {
    application(&iteration_function_for(result, n, f), x, result)
}
/// Generic iteration with result type `A`.
pub fn iterate(n: &Value, f: &Value, x: &Value) -> Value {
    iterate_for(&a_type(), n, f, x)
}
fn apply(function: &Value, arg: &Value, result: &Value) -> Value {
    application(function, arg, result)
}
fn step(f: &Value) -> Value {
    let acc = variable("$iter_acc", &a_type());
    let ignored = variable("$iter_ignored", &nat_type());
    lambda(&acc, &lambda(&ignored, &apply(f, &acc, &a_type())))
}
/// Closed iterator RHS; the index is explicitly ignored by its recursor step.
pub fn iterator_body() -> Value {
    let n = variable("$iter_count", &nat_type());
    let f = variable("$iter_map", &endomap(&a_type()));
    let x = variable("$iter_initial", &a_type());
    lambda(
        &n,
        &lambda(
            &f,
            &lambda(&x, &super::recursion::recurse(&x, &step(&f), &n)),
        ),
    )
}
/// Exact conservative definition dependency, including its type parameter.
pub fn definition_values() -> Vec<(Cid<Bdasl>, Value)> {
    vec![(
        ITER_DEF_CID,
        json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":iterator_body()}),
    )]
}
/// Typed term identities are distinct from the one shared generic definition.
pub fn term_values() -> Vec<(Cid<Bdasl>, Value)> {
    vec![
        (ITER_TM_CID, iterator()),
        (ITER_BOOL_TM_CID, iterator_for(&crate::bool_type())),
        (ITER_NAT_TM_CID, iterator_for(&nat_type())),
    ]
}
fn identity() -> Value {
    let a = variable("$iter_identity", &a_type());
    lambda(&a, &a)
}
fn commuting(h: &Value, f: &Value, g: &Value) -> Value {
    let a = variable("$fusion_input", &a_type());
    let b = type_variable("B");
    forall(
        &a,
        &equal(&[
            apply(h, &apply(f, &a, &a_type()), &b),
            apply(g, &apply(h, &a, &b), &b),
        ]),
    )
}
/// Universal generic laws, with installed definition/type/constructor CIDs.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let n = variable("n", &nat_type());
    let f = variable("f", &endomap(&a_type()));
    let x = variable("x", &a_type());
    let b = type_variable("B");
    let h = variable("h", &function_type(&a_type(), &b));
    let g = variable("g", &endomap(&b));
    vec![
        (
            "iter_zero".into(),
            forall(
                &f,
                &forall(&x, &equal(&[iterate(&zero(), &f, &x), x.clone()])),
            ),
        ),
        (
            "iter_succ".into(),
            forall(
                &n,
                &forall(
                    &f,
                    &forall(
                        &x,
                        &equal(&[
                            iterate(&suc(&n), &f, &x),
                            apply(&f, &iterate(&n, &f, &x), &a_type()),
                        ]),
                    ),
                ),
            ),
        ),
        (
            "iter_one".into(),
            forall(
                &f,
                &forall(
                    &x,
                    &equal(&[iterate(&suc(&zero()), &f, &x), apply(&f, &x, &a_type())]),
                ),
            ),
        ),
        (
            "iter_identity".into(),
            forall(
                &n,
                &forall(&x, &equal(&[iterate(&n, &identity(), &x), x.clone()])),
            ),
        ),
        (
            "iter_fixed_point".into(),
            forall(
                &n,
                &forall(
                    &f,
                    &forall(
                        &x,
                        &imp(
                            &equal(&[apply(&f, &x, &a_type()), x.clone()]),
                            &equal(&[iterate(&n, &f, &x), x.clone()]),
                        ),
                    ),
                ),
            ),
        ),
        (
            "iter_fusion".into(),
            forall(
                &h,
                &forall(
                    &f,
                    &forall(
                        &g,
                        &imp(
                            &commuting(&h, &f, &g),
                            &forall(
                                &n,
                                &forall(
                                    &x,
                                    &equal(&[
                                        apply(&h, &iterate(&n, &f, &x), &b),
                                        iterate_for(&b, &n, &g, &apply(&h, &x, &b)),
                                    ]),
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        ),
    ]
}

// Expected fixture type substitution. All schematic term binder names here are
// distinct across A/B; the actual typeInst certificate supplies capture checks.
fn type_syntax(value: &Value, replacements: &Value) -> Value {
    if value["$type"] == "vc.cov.ty#var"
        && let Some(name) = value["name"].as_str()
        && let Some(replacement) = replacements.get(name)
    {
        return replacement.clone();
    }
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| type_syntax(item, replacements))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), type_syntax(value, replacements)))
                .collect(),
        ),
        _ => value.clone(),
    }
}
pub(super) fn instantiate<E>(
    w: &mut Writer<'_, '_, E>,
    proof: &Proof,
    types: &Value,
) -> Result<Proof, E> {
    let cid = w.hol.submit(
        &json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":proof.cid},"types":types}),
    )?;
    Ok(w.wrap(
        cid,
        type_syntax(&proof.term, types),
        &proof
            .assumptions
            .iter()
            .map(|term| type_syntax(term, types))
            .collect::<Vec<_>>(),
    ))
}
fn definition<E>(w: &mut Writer<'_, '_, E>) -> Result<Proof, E> {
    let body = iterator_body();
    let cid = w
        .hol
        .submit(&json!({"$type":"vc.cov.proof#defIntro","params":["A"],"body":body}))?;
    Ok(w.wrap(cid, equal(&[iterator(), body]), &[]))
}
fn unfolded<E>(
    w: &mut Writer<'_, '_, E>,
    definition: &Proof,
    n: &Value,
    f: &Value,
    x: &Value,
) -> Result<Proof, E> {
    let mut equation = definition.clone();
    for arg in [n, f, x] {
        equation = apply_eq(w, &equation, arg)?;
    }
    let beta = head_beta(w, &equation.term["args"][1], &equation.assumptions)?;
    w.transitivity(&equation, &beta)
}
fn basic_equations<E>(
    w: &mut Writer<'_, '_, E>,
    recursion: &RecursionProofs,
) -> Result<(Proof, Proof), E> {
    let definition = definition(w)?;
    let n = variable("n", &nat_type());
    let f = variable("f", &endomap(&a_type()));
    let x = variable("x", &a_type());
    let rzero = w.specialize(&recursion.zero, &x)?;
    let rzero = w.specialize(&rzero, &step(&f))?;
    let zero_expansion = unfolded(w, &definition, &zero(), &f, &x)?;
    let zero_law = w.transitivity(&zero_expansion, &rzero)?;
    let zero_law = w.generalize(&zero_law, &x)?;
    let zero_law = w.generalize(&zero_law, &f)?;
    let rsucc = w.specialize(&recursion.succ, &x)?;
    let rsucc = w.specialize(&rsucc, &step(&f))?;
    let rsucc = w.specialize(&rsucc, &n)?;
    let beta = head_beta(w, &rsucc.term["args"][1], &[])?;
    let rsucc = w.transitivity(&rsucc, &beta)?;
    let expansion = unfolded(w, &definition, &suc(&n), &f, &x)?;
    let equation = w.transitivity(&expansion, &rsucc)?;
    let prior = unfolded(w, &definition, &n, &f, &x)?;
    let mapped = argument_eq(w, &f, &prior)?;
    let mapped = w.symmetry(&mapped)?;
    let equation = w.transitivity(&equation, &mapped)?;
    let equation = w.generalize(&equation, &x)?;
    let equation = w.generalize(&equation, &f)?;
    let equation = w.generalize(&equation, &n)?;
    Ok((zero_law, equation))
}
fn one<E>(w: &mut Writer<'_, '_, E>, zero_law: &Proof, succ_law: &Proof) -> Result<Proof, E> {
    let f = variable("f", &endomap(&a_type()));
    let x = variable("x", &a_type());
    let succ_law = w.specialize(succ_law, &zero())?;
    let succ_law = w.specialize(&succ_law, &f)?;
    let succ_law = w.specialize(&succ_law, &x)?;
    let zero_law = w.specialize(zero_law, &f)?;
    let zero_law = w.specialize(&zero_law, &x)?;
    let mapped = argument_eq(w, &f, &zero_law)?;
    let equation = w.transitivity(&succ_law, &mapped)?;
    let equation = w.generalize(&equation, &x)?;
    w.generalize(&equation, &f)
}
fn fixed_point<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    zero_law: &Proof,
    succ_law: &Proof,
) -> Result<Proof, E> {
    let n = variable("n", &nat_type());
    let f = variable("f", &endomap(&a_type()));
    let x = variable("x", &a_type());
    let p = lambda(&n, &equal(&[iterate(&n, &f, &x), x.clone()]));
    let assumptions = vec![equal(&[apply(&f, &x, &a_type()), x.clone()])];
    let zero_law = w.lift(zero_law, &assumptions)?;
    let zero_law = w.specialize(&zero_law, &f)?;
    let zero_law = w.specialize(&zero_law, &x)?;
    let base = fold(w, &zero_law, &predicate_at(&p, &zero()))?;
    let mut nested = assumptions.clone();
    nested.push(predicate_at(&p, &n));
    let prior = w.assumption(&nested, 1)?;
    let prior = unfold(w, &prior)?;
    let succ_law = w.lift(succ_law, &nested)?;
    let succ_law = w.specialize(&succ_law, &n)?;
    let succ_law = w.specialize(&succ_law, &f)?;
    let succ_law = w.specialize(&succ_law, &x)?;
    let mapped = argument_eq(w, &f, &prior)?;
    let equation = w.transitivity(&succ_law, &mapped)?;
    let fixed = w.assumption(&nested, 0)?;
    let equation = w.transitivity(&equation, &fixed)?;
    let equation = fold(w, &equation, &predicate_at(&p, &suc(&n)))?;
    let step = w.discharge(&equation)?;
    let step = w.generalize(&step, &n)?;
    let universal = induction_result(w, induction, &p, &base, &step)?;
    let equation = w.specialize(&universal, &n)?;
    let equation = unfold(w, &equation)?;
    let equation = w.discharge(&equation)?;
    let equation = w.generalize(&equation, &x)?;
    let equation = w.generalize(&equation, &f)?;
    w.generalize(&equation, &n)
}
fn identity_law<E>(w: &mut Writer<'_, '_, E>, fixed: &Proof) -> Result<Proof, E> {
    let n = variable("n", &nat_type());
    let x = variable("x", &a_type());
    let law = w.specialize(fixed, &n)?;
    let law = w.specialize(&law, &identity())?;
    let law = w.specialize(&law, &x)?;
    let beta = w.beta(&apply(&identity(), &x, &a_type()), &[])?;
    let equation = w.mp(&law, &beta)?;
    let equation = w.generalize(&equation, &x)?;
    w.generalize(&equation, &n)
}
fn fusion<E>(
    w: &mut Writer<'_, '_, E>,
    induction: &Proof,
    zero_law: &Proof,
    succ_law: &Proof,
) -> Result<Proof, E> {
    let b = type_variable("B");
    let n = variable("n", &nat_type());
    let x = variable("x", &a_type());
    let h = variable("h", &function_type(&a_type(), &b));
    let f = variable("f", &endomap(&a_type()));
    let g = variable("g", &endomap(&b));
    let assumptions = vec![commuting(&h, &f, &g)];
    let p = lambda(
        &n,
        &equal(&[
            apply(&h, &iterate(&n, &f, &x), &b),
            iterate_for(&b, &n, &g, &apply(&h, &x, &b)),
        ]),
    );
    let bzero = instantiate(w, zero_law, &json!({"A":b}))?;
    let bsucc = instantiate(w, succ_law, &json!({"A":b}))?;
    let azero = w.lift(zero_law, &assumptions)?;
    let azero = w.specialize(&azero, &f)?;
    let azero = w.specialize(&azero, &x)?;
    let left = argument_eq(w, &h, &azero)?;
    let right = w.lift(&bzero, &assumptions)?;
    let right = w.specialize(&right, &g)?;
    let right = w.specialize(&right, &apply(&h, &x, &b))?;
    let right = w.symmetry(&right)?;
    let equation = w.transitivity(&left, &right)?;
    let base = fold(w, &equation, &predicate_at(&p, &zero()))?;
    let mut nested = assumptions.clone();
    nested.push(predicate_at(&p, &n));
    let prior = w.assumption(&nested, 1)?;
    let prior = unfold(w, &prior)?;
    let astep = w.lift(succ_law, &nested)?;
    let astep = w.specialize(&astep, &n)?;
    let astep = w.specialize(&astep, &f)?;
    let astep = w.specialize(&astep, &x)?;
    let left = argument_eq(w, &h, &astep)?;
    let square = w.assumption(&nested, 0)?;
    let square = w.specialize(&square, &iterate(&n, &f, &x))?;
    let equation = w.transitivity(&left, &square)?;
    let mapped = argument_eq(w, &g, &prior)?;
    let equation = w.transitivity(&equation, &mapped)?;
    let right = w.lift(&bsucc, &nested)?;
    let right = w.specialize(&right, &n)?;
    let right = w.specialize(&right, &g)?;
    let right = w.specialize(&right, &apply(&h, &x, &b))?;
    let right = w.symmetry(&right)?;
    let equation = w.transitivity(&equation, &right)?;
    let equation = fold(w, &equation, &predicate_at(&p, &suc(&n)))?;
    let step = w.discharge(&equation)?;
    let step = w.generalize(&step, &n)?;
    let universal = induction_result(w, induction, &p, &base, &step)?;
    let equation = w.specialize(&universal, &n)?;
    let equation = unfold(w, &equation)?;
    let equation = w.generalize(&equation, &x)?;
    let equation = w.generalize(&equation, &n)?;
    let equation = w.discharge(&equation)?;
    let equation = w.generalize(&equation, &g)?;
    let equation = w.generalize(&equation, &f)?;
    w.generalize(&equation, &h)
}

/// Shared bookkeeping proof handles for arithmetic's composition laws.
#[derive(Clone)]
pub(super) struct IteratorProofs {
    pub zero: Proof,
    pub succ: Proof,
    pub one: Proof,
    pub identity: Proof,
    pub fixed_point: Proof,
    pub fusion: Proof,
}
impl IteratorProofs {
    pub(super) fn ordered(self) -> [Proof; 6] {
        [
            self.zero,
            self.succ,
            self.one,
            self.identity,
            self.fixed_point,
            self.fusion,
        ]
    }
}
/// Derive the iterator from one already checked generic recursion stream.
pub(super) fn derive_iterator<E>(
    w: &mut Writer<'_, '_, E>,
    recursion: &RecursionProofs,
    induction: &Proof,
) -> Result<IteratorProofs, E> {
    let (zero, succ) = basic_equations(w, recursion)?;
    let one = one(w, &zero, &succ)?;
    let fixed_point = fixed_point(w, induction, &zero, &succ)?;
    let identity = identity_law(w, &fixed_point)?;
    let fusion = fusion(w, induction, &zero, &succ)?;
    Ok(IteratorProofs {
        zero,
        succ,
        one,
        identity,
        fixed_point,
        fusion,
    })
}
/// Emit full generic iterator certificates; receiving hosts must freshly replay.
pub fn run_iterator_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let base = super::foundation(&mut w)?;
    let (injectivity, distinct) = super::constructors(&mut w, &base)?;
    let induction = super::induction(&mut w, &base)?;
    let recursion =
        super::recursion::derive_recursion(&mut w, &induction, &injectivity, &distinct)?;
    let proofs = derive_iterator(&mut w, &recursion, &induction)?;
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

#[cfg(test)]
mod pins {
    #[test]
    fn iterator_domains_match_their_full_canonical_cids() {
        for (expected, value) in super::definition_values()
            .into_iter()
            .chain(super::term_values())
        {
            let canonical = crate::canonical_syntax(&value);
            let value = covalence_lib_dasl::Value::from_json(&canonical.to_string()).unwrap();
            let actual = value.cid().unwrap();
            assert_eq!(actual.codec(), expected.codec());
            assert_eq!(actual.hash(), expected.hash());
            assert_eq!(actual.digest(), expected.digest());
            assert_eq!(actual, expected);
        }
        assert_ne!(super::ITER_DEF_CID, super::ITER_TM_CID);
        assert_ne!(super::ITER_TM_CID, super::ITER_BOOL_TM_CID);
        assert_ne!(super::ITER_BOOL_TM_CID, super::ITER_NAT_TM_CID);
    }
}
