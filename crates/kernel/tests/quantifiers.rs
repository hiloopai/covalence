mod support;

use covalence_kernel::{Cid, Error, Tm, TmKind, Ty, Value, Var};
use std::collections::BTreeMap;

fn object<const N: usize>(tag: &str, fields: [(&str, Value); N]) -> Value {
    let mut map = BTreeMap::from([("$type".into(), Value::String(tag.into()))]);
    map.extend(fields.into_iter().map(|(key, value)| (key.into(), value)));
    Value::Map(map)
}
fn link(cid: Cid) -> Value {
    Value::Link(cid.cast().unwrap())
}
fn id(kernel: &mut support::Session, term: &Tm) -> Cid {
    kernel
        .submit(object("vc.cov.proof#id", [("term", term.value())]))
        .unwrap()
        .proof
}
fn eliminate(premise: Cid, arg: &Tm) -> Value {
    object(
        "vc.cov.proof#forallElim",
        [("premise", link(premise)), ("arg", arg.value())],
    )
}
fn conclusion(kernel: &support::Session, value: &Value) -> Tm {
    let Value::Map(fields) = value else { panic!() };
    kernel.term(&fields["rhs"]).unwrap()
}

#[test]
fn nested_named_binders_instantiate_and_replay_with_exact_assumptions() {
    let mut kernel = support::session();
    let x = Var::new("x", Ty::nat()).unwrap();
    let p = Var::new("p", Ty::bool()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let law = Tm::forall(
        x.clone(),
        Tm::forall(
            p.clone(),
            Tm::forall(
                y.clone(),
                Tm::all(vec![Tm::eq(vec![x.term(), y.term()]).unwrap(), p.term()]).unwrap(),
            )
            .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let lhs = Tm::all(vec![Tm::bool(true), law.clone()]).unwrap();
    let assumed = id(&mut kernel, &lhs);
    let projected = kernel
        .submit(object(
            "vc.cov.proof#allElim",
            [("premise", link(assumed)), ("index", Value::Integer(1))],
        ))
        .unwrap();
    let one = kernel
        .submit(eliminate(projected.proof, &Tm::nat(3u8)))
        .unwrap();
    let two = kernel
        .submit(eliminate(one.proof, &Tm::bool(false)))
        .unwrap();
    let final_proof = kernel.submit(eliminate(two.proof, &Tm::nat(4u8))).unwrap();
    assert_eq!(
        conclusion(&kernel, &final_proof.judgment),
        Tm::all(vec![
            Tm::eq(vec![Tm::nat(3u8), Tm::nat(4u8)]).unwrap(),
            Tm::bool(false)
        ])
        .unwrap()
    );
    let Value::Map(fields) = &final_proof.judgment else {
        panic!()
    };
    assert_eq!(&fields["lhs"], &lhs.value());
    let mut fresh = support::session();
    for (cid, bytes) in kernel.blocks() {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert_eq!(fresh.replay(&final_proof.proof).unwrap(), final_proof);
    let mut missing = support::session();
    for (cid, bytes) in kernel.blocks().filter(|(cid, _)| *cid != projected.proof) {
        missing.insert_block(cid, bytes).unwrap();
    }
    assert!(matches!(
        missing.replay(&final_proof.proof),
        Err(Error::Missing { .. })
    ));
}

#[test]
fn elimination_renames_a_binder_instead_of_capturing_a_free_argument() {
    let mut kernel = support::session();
    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let law = Tm::forall(
        x.clone(),
        Tm::forall(y.clone(), Tm::eq(vec![x.term(), y.term()]).unwrap()).unwrap(),
    )
    .unwrap();
    let premise = id(&mut kernel, &law);
    let result = kernel.submit(eliminate(premise, &y.term())).unwrap();
    let rhs = conclusion(&kernel, &result.judgment);
    let TmKind::Forall { var, body } = rhs.kind() else {
        panic!()
    };
    assert_ne!(var, &y);
    assert_eq!(
        rhs.free_vars(),
        std::collections::BTreeSet::from([y.clone()])
    );
    assert_eq!(body, &Tm::eq(vec![y.term(), var.term()]).unwrap());
    let z = Var::new("z", Ty::nat()).unwrap();
    assert_eq!(
        rhs,
        Tm::forall(z.clone(), Tm::eq(vec![y.term(), z.term()]).unwrap()).unwrap()
    );
}

#[test]
fn alpha_equivalence_respects_shadowing_and_free_typed_variable_identity() {
    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let a = Tm::forall(
        x.clone(),
        Tm::forall(x.clone(), Tm::eq(vec![x.term(), x.term()]).unwrap()).unwrap(),
    )
    .unwrap();
    let b = Tm::forall(
        x.clone(),
        Tm::forall(y.clone(), Tm::eq(vec![y.term(), y.term()]).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(a, b);
    let c = Tm::forall(
        x.clone(),
        Tm::forall(y.clone(), Tm::eq(vec![x.term(), y.term()]).unwrap()).unwrap(),
    )
    .unwrap();
    assert_ne!(a, c);
    assert_ne!(x.term(), Var::new("x", Ty::bool()).unwrap().term());
}

#[test]
fn malformed_named_syntax_wrong_types_and_untrusted_claims_cannot_issue_theorems() {
    let mut kernel = support::session();
    let x = Var::new("x", Ty::nat()).unwrap();
    let law = Tm::forall(x.clone(), Tm::eq(vec![x.term(), x.term()]).unwrap()).unwrap();
    let premise = id(&mut kernel, &law);
    assert!(kernel.submit(eliminate(premise, &Tm::bool(true))).is_err());
    let claim = kernel
        .intern(object(
            "vc.cov.judgment",
            [("lhs", Tm::truth().value()), ("rhs", law.value())],
        ))
        .unwrap();
    assert!(kernel.submit(eliminate(claim, &Tm::nat(3u8))).is_err());
    assert_eq!(kernel.checked_len(), 1);
    for malformed in [
        r#"{"$type":"vc.cov.tm#var","index":0,"ty":{"$type":"vc.cov.ty#nat"}}"#,
        r#"{"$type":"vc.cov.tm#var","name":"","ty":{"$type":"vc.cov.ty#nat"}}"#,
        r#"{"$type":"vc.cov.tm#forall","var":{"$type":"vc.cov.tm#natLit","value":{"$bytes":""}},"body":{"$type":"vc.cov.tm#boolLit","value":true}}"#,
        r#"{"$type":"vc.cov.tm#eq","args":[]}"#,
    ] {
        assert!(kernel.term(&Value::from_json(malformed).unwrap()).is_err());
    }
}

#[test]
fn universal_introduction_checks_assumption_freshness() {
    let mut kernel = support::session();
    let p = Var::new("p", Ty::bool()).unwrap();
    let assumed = id(&mut kernel, &p.term());
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#forallIntro",
                [("premise", link(assumed)), ("var", p.term().value())]
            ))
            .is_err()
    );
    let reflexive = kernel
        .submit(object("vc.cov.proof#eqRefl", [("term", p.term().value())]))
        .unwrap();
    let quantified = kernel
        .submit(object(
            "vc.cov.proof#forallIntro",
            [
                ("premise", link(reflexive.proof)),
                ("var", p.term().value()),
            ],
        ))
        .unwrap();
    assert!(matches!(
        conclusion(&kernel, &quantified.judgment).kind(),
        TmKind::Forall { .. }
    ));
}
