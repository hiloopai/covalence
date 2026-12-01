//! Proof metadata must follow the actual capture-avoiding HOL inferences.
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Value as KernelValue};
use serde_json::{Value, json};

use super::{Writer, context, substitute, type_of};
use crate::typedef::{application, lambda};
use crate::{Hol, all, bool_type, boolean, equal, forall, imp, type_variable, variable};

fn value(syntax: &Value) -> KernelValue {
    KernelValue::from_json(&syntax.to_string()).unwrap()
}

fn checked_beta(body: &Value, target: &Value, argument: &Value, expected: &Value) {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    let assumptions = vec![variable("$context_atom", &bool_type())];
    let term = application(&lambda(target, body), argument, &type_of(body));
    let proof = {
        let mut infer = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        };
        let mut hol = Hol::new(&mut infer);
        let mut writer = Writer { hol: &mut hol };
        writer.beta(&term, &assumptions).unwrap()
    };
    let receipt = session.replay(&proof.cid.parse().unwrap()).unwrap();
    let lhs = session.term(&value(&context(&assumptions))).unwrap();
    let expected = session
        .term(&value(&equal(&[term, expected.clone()])))
        .unwrap();
    assert_eq!(
        receipt.judgment,
        Sequent {
            lhs: lhs.clone(),
            rhs: expected
        }
        .value()
    );
    let metadata = session.term(&value(&proof.term)).unwrap();
    assert_eq!(receipt.judgment, Sequent { lhs, rhs: metadata }.value());
}

#[test]
fn beta_metadata_preserves_shadowing_and_avoids_capture_for_all_three_binders() {
    let x = variable("x", &bool_type());
    let y = variable("y", &bool_type());
    let renamed = variable("y'", &bool_type());
    for binder in ["vc.cov.tm#lambda", "vc.cov.tm#forall", "vc.cov.tm#select"] {
        let shadowed = json!({"$type":binder,"var":x,"body":equal(&[x.clone(), x.clone()])});
        assert_eq!(substitute(&shadowed, &x, &y), shadowed);
        checked_beta(&shadowed, &x, &y, &shadowed);

        let capture = json!({"$type":binder,"var":y,"body":equal(&[x.clone(), y.clone()])});
        let expected =
            json!({"$type":binder,"var":renamed,"body":equal(&[y.clone(), renamed.clone()])});
        checked_beta(&capture, &x, &y, &expected);
        let result = substitute(&capture, &x, &y);
        assert_eq!(result["var"], renamed);
        assert_ne!(
            result,
            json!({"$type":binder,"var":y,"body":equal(&[y.clone(), y.clone()])})
        );
    }
}

#[test]
fn beta_metadata_preserves_typed_identity_and_chooses_fresh_names_across_nested_binders() {
    let x = variable("x", &bool_type());
    let x_at_a = variable("x", &type_variable("A"));
    let y = variable("y", &bool_type());
    let y_at_a = variable("y", &type_variable("A"));
    let typed_body = lambda(
        &y_at_a,
        &all(&[x.clone(), equal(&[x_at_a.clone(), x_at_a])]),
    );
    let typed_expected = lambda(
        &y_at_a,
        &all(&[
            y.clone(),
            equal(&[
                variable("x", &type_variable("A")),
                variable("x", &type_variable("A")),
            ]),
        ]),
    );
    checked_beta(&typed_body, &x, &y, &typed_expected);
    assert_eq!(substitute(&typed_body, &x, &y)["var"], y_at_a);

    let y_prime = variable("y'", &bool_type());
    let y_double_prime = variable("y''", &bool_type());
    let y_fresh = variable("y'''", &bool_type());
    let nested = json!({"$type":"vc.cov.tm#select","var":y_double_prime,
        "body":equal(&[x.clone(), y_double_prime.clone()])});
    let body = lambda(&y, &all(&[x.clone(), y.clone(), y_prime.clone(), nested]));
    let nested_expected = json!({"$type":"vc.cov.tm#select","var":y_double_prime,
        "body":equal(&[y.clone(), y_double_prime])});
    let expected = lambda(
        &y_fresh,
        &all(&[y.clone(), y_fresh.clone(), y_prime, nested_expected]),
    );
    checked_beta(&body, &x, &y, &expected);
    assert_eq!(substitute(&body, &x, &y)["var"], y_fresh);
}

#[test]
fn tautology_metadata_keeps_free_names_from_earlier_binding_arguments() {
    let p = variable("p", &bool_type());
    let q = variable("q", &bool_type());
    let r = variable("r", &bool_type());
    let template = imp(&all(&[p.clone(), q.clone()]), &p);
    let quantified = forall(&q, &equal(&[q.clone(), q.clone()]));
    for arguments in [
        [q.clone(), p.clone()],
        [all(&[q.clone(), r]), p.clone()],
        [quantified, p.clone()],
    ] {
        let expected = imp(&all(&arguments), &arguments[0]);
        let assumptions = vec![boolean(true)];
        let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
        let proof = {
            let mut infer = |certificate: &str| {
                session
                    .submit_json(certificate)
                    .map(|receipt| receipt.proof.to_string())
            };
            let mut hol = Hol::new(&mut infer);
            let mut writer = Writer { hol: &mut hol };
            writer
                .tautology(
                    &template,
                    &[
                        (p.clone(), arguments[0].clone()),
                        (q.clone(), arguments[1].clone()),
                    ],
                    &assumptions,
                )
                .unwrap()
        };
        let receipt = session.replay(&proof.cid.parse().unwrap()).unwrap();
        let lhs = session.term(&value(&context(&assumptions))).unwrap();
        let rhs = session.term(&value(&expected)).unwrap();
        assert_eq!(
            receipt.judgment,
            Sequent {
                lhs: lhs.clone(),
                rhs
            }
            .value()
        );
        let rhs = session.term(&value(&proof.term)).unwrap();
        assert_eq!(receipt.judgment, Sequent { lhs, rhs }.value());
    }
}

#[test]
fn writer_generalization_obeys_actual_context_freshness() {
    let p = variable("p", &bool_type());
    let q = variable("q", &bool_type());
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    let proof = {
        let mut infer = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        };
        let mut hol = Hol::new(&mut infer);
        let mut writer = Writer { hol: &mut hol };
        let reflexive = writer.reflexivity(&q, std::slice::from_ref(&p)).unwrap();
        assert!(writer.generalize(&reflexive, &p).is_err());
        writer.generalize(&reflexive, &q).unwrap()
    };
    let receipt = session.replay(&proof.cid.parse().unwrap()).unwrap();
    let lhs = session.term(&value(&context(&[p]))).unwrap();
    let rhs = session
        .term(&value(&forall(&q, &equal(&[q.clone(), q.clone()]))))
        .unwrap();
    assert_eq!(receipt.judgment, Sequent { lhs, rhs }.value());
}
