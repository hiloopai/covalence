#[path = "../examples/support/typedef_migration.rs"]
mod migration;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, KernelSession, Sequent, Tm, TmKind, Ty, TypeOp, Value, Var};
use serde_json::json;

fn exact_laws(session: &KernelSession, result: &migration::Migration, argument: Ty) -> [Tm; 2] {
    let parameter = Ty::variable("A").unwrap();
    let op = TypeOp::new(result.descriptor, 1).unwrap();
    let generic = Ty::application(op.clone(), vec![parameter.clone()]).unwrap();
    let ty = Ty::application(op, vec![argument.clone()]).unwrap();
    let role = |role: &str, domain: Ty, codomain: Ty| {
        let declaration = Tm::scheme_declaration(
            &format!("typedef:{}:{role}", result.descriptor),
            &["A".into()],
            &Ty::function(domain, codomain),
        )
        .unwrap();
        Tm::scheme(
            session.cas().as_ref(),
            declaration.cid().unwrap().into(),
            vec![argument.clone()],
        )
        .unwrap()
    };
    let abs = role("abs", parameter.clone(), generic.clone());
    let rep = role("rep", generic, parameter);
    let predicate = Tm::scheme(
        session.cas().as_ref(),
        result.scheme,
        vec![argument.clone()],
    )
    .unwrap();
    let x = Var::new("x", ty).unwrap();
    let y = Var::new("y", argument).unwrap();
    [
        Tm::forall(
            x.clone(),
            Tm::eq(vec![
                Tm::app(abs.clone(), Tm::app(rep.clone(), x.term()).unwrap()).unwrap(),
                x.term(),
            ])
            .unwrap(),
        )
        .unwrap(),
        Tm::forall(
            y.clone(),
            Tm::eq(vec![
                Tm::app(predicate, y.term()).unwrap(),
                Tm::eq(vec![
                    Tm::app(rep, Tm::app(abs, y.term()).unwrap()).unwrap(),
                    y.term(),
                ])
                .unwrap(),
            ])
            .unwrap(),
        )
        .unwrap(),
    ]
}
use std::sync::Arc;

#[test]
fn a_legacy_defined_predicate_migrates_by_checked_equality_to_a_uniform_typedef() {
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(store.clone());
    let result = migration::prove(&mut session).unwrap();
    // The same body has separate legacy and explicit-scheme definition bytes.
    assert_ne!(result.legacy, result.scheme);
    let legacy_bytes = session.block(&result.legacy).unwrap();
    let legacy = Value::decode(&legacy_bytes).unwrap();
    let scheme = Value::decode(&session.block(&result.scheme).unwrap()).unwrap();
    let legacy: serde_json::Value = serde_json::from_str(&legacy.to_json().unwrap()).unwrap();
    let scheme: serde_json::Value = serde_json::from_str(&scheme.to_json().unwrap()).unwrap();
    assert_eq!(legacy["$type"], "vc.cov.def#term");
    assert_eq!(scheme["$type"], "vc.cov.def#schemeTerm");
    assert_eq!(scheme["params"], json!(["A"]));
    assert_eq!(scheme["body"], legacy["body"]);
    assert!(
        session
            .new_basic_type_definition("LegacyCopy", &result.legacy_nonempty)
            .is_err()
    );
    assert_eq!(session.block(&result.legacy).unwrap(), legacy_bytes);

    let descriptor = Value::decode(&session.block(&result.descriptor).unwrap()).unwrap();
    let descriptor: serde_json::Value =
        serde_json::from_str(&descriptor.to_json().unwrap()).unwrap();
    assert_eq!(descriptor["params"], json!(["A"]));
    assert_eq!(
        descriptor["predicate"]["def"]["$link"],
        result.scheme.to_string()
    );
    assert_eq!(descriptor["predicate"]["tys"][0]["name"], "A");
    assert_ne!(
        descriptor["predicate"]["def"]["$link"],
        result.legacy.to_string()
    );

    let facts = store.facts();
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut missing_legacy = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut missing_scheme = KernelSession::new(Arc::new(MemoryCas::default()));
    for fact in facts {
        let cid: Cid = Value::decode(fact.bytes()).unwrap().cid().unwrap().into();
        fresh.insert_block(cid, fact.bytes().clone()).unwrap();
        if cid != result.legacy {
            missing_legacy
                .insert_block(cid, fact.bytes().clone())
                .unwrap();
        }
        if cid != result.scheme {
            missing_scheme
                .insert_block(cid, fact.bytes().clone())
                .unwrap();
        }
    }
    let generic_expected = exact_laws(&session, &result, Ty::variable("A").unwrap());
    let nat_expected = exact_laws(&session, &result, Ty::nat());
    for ((proof, instantiated), expected) in [
        (&result.laws.abs_rep, false),
        (&result.laws.rep_abs, false),
        (&result.nat_laws.abs_rep, true),
        (&result.nat_laws.rep_abs, true),
    ]
    .into_iter()
    .zip(generic_expected.into_iter().chain(nat_expected))
    {
        let cid = proof.parse().unwrap();
        let exact = session.theorem(&cid).unwrap();
        assert_eq!(fresh.theorem(&cid).unwrap().seq(), exact.seq());
        assert_eq!(
            exact.seq(),
            &Sequent {
                lhs: Tm::truth(),
                rhs: expected
            }
        );
        let TmKind::Forall { var, .. } = exact.seq().rhs.kind() else {
            panic!("typedef law must be universally quantified")
        };
        if instantiated {
            assert!(
                !var.ty()
                    .value()
                    .to_json()
                    .unwrap()
                    .contains("vc.cov.ty#var")
            );
            if proof == &result.nat_laws.rep_abs {
                assert_eq!(var.ty(), &Ty::nat());
            }
        }
        assert!(missing_legacy.theorem(&cid).is_err());
        assert!(missing_scheme.theorem(&cid).is_err());
    }
}
