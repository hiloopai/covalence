//! Peano cases derived from the checked induction law of the new Nat.

use super::proof::{Proof, Writer};
use super::recursion::{exists_intro, fold, induction_result, unfold};
use super::{exists, nat_type, predicate_at, suc, zero};
use crate::typedef::lambda;
use crate::{Hol, NamedProof, bool_type, equal, forall, imp, or, variable};
use serde_json::Value;

fn cases(n: &Value) -> Value {
    let predecessor = variable("$case_predecessor", &nat_type());
    or(
        &equal(&[n.clone(), zero()]),
        &exists(&predecessor, &equal(&[n.clone(), suc(&predecessor)])),
    )
}
/// Every new natural is zero or the successor of a new natural.
pub fn expected_theorems() -> Vec<(String, Value)> {
    let n = variable("n", &nat_type());
    vec![("nat_cases".into(), forall(&n, &cases(&n)))]
}
/// Share an already checked induction law with the common library stream.
pub(super) fn derive_cases<E>(w: &mut Writer<'_, '_, E>, induction: &Proof) -> Result<Proof, E> {
    let n = variable("n", &nat_type());
    let predecessor = variable("$case_predecessor", &nat_type());
    let predicate = lambda(&n, &cases(&n));
    let p = variable("$case_p", &bool_type());
    let q = variable("$case_q", &bool_type());
    let equality = equal(&[zero(), zero()]);
    let remaining = exists(&predecessor, &equal(&[zero(), suc(&predecessor)]));
    let refl = w.reflexivity(&zero(), &[])?;
    let injection = w.tautology(
        &imp(&p, &or(&p, &q)),
        &[(p.clone(), equality), (q.clone(), remaining)],
        &[],
    )?;
    let base = w.mp(&injection, &refl)?;
    let base = fold(w, &base, &predicate_at(&predicate, &zero()))?;
    let assumptions = vec![predicate_at(&predicate, &n)];
    let equality = equal(&[suc(&n), zero()]);
    let successor = equal(&[suc(&n), suc(&predecessor)]);
    let refl = w.reflexivity(&suc(&n), &assumptions)?;
    let existence = exists_intro(w, &refl, &predecessor, &successor, &n)?;
    let injection = w.tautology(
        &imp(&q, &or(&p, &q)),
        &[(p, equality), (q, exists(&predecessor, &successor))],
        &assumptions,
    )?;
    let step = w.mp(&injection, &existence)?;
    let step = fold(w, &step, &predicate_at(&predicate, &suc(&n)))?;
    let step = w.discharge(&step)?;
    let step = w.generalize(&step, &n)?;
    let universal = induction_result(w, induction, &predicate, &base, &step)?;
    let law = w.specialize(&universal, &n)?;
    let law = unfold(w, &law)?;
    w.generalize(&law, &n)
}
/// Emit ordinary Peano case certificates through the shared serializable API.
pub fn run_cases_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let base = super::foundation(&mut w)?;
    let induction = super::induction(&mut w, &base)?;
    let proof = derive_cases(&mut w, &induction)?;
    Ok(vec![NamedProof {
        name: "nat_cases".into(),
        proof: proof.cid,
    }])
}
