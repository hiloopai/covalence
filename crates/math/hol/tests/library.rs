use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, Error, KernelSession, Sequent, Tm, Ty, Value, Var};
use covalence_math_hol::{Hol, all, bool_type, equal, imp, not, or, run_library, variable};

fn term(session: &KernelSession, value: &serde_json::Value) -> Tm {
    session
        .term(&Value::from_json(&value.to_string()).unwrap())
        .unwrap()
}

fn equation(left: Tm, right: Tm) -> Tm {
    Tm::eq(vec![left, right]).unwrap()
}

#[test]
fn shared_library_proves_exact_sequents_and_replays_every_result_in_a_fresh_store() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut blocks = vec![];
    let proofs = run_library(|certificate| {
        let receipt = session.submit_json(certificate)?;
        blocks.push((receipt.proof, session.block(&receipt.proof)?));
        Ok::<_, Error>(receipt.proof.to_string())
    })
    .unwrap();
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes).unwrap();
    }

    let p_json = variable("p", &bool_type());
    let q_json = variable("q", &bool_type());
    let p = term(&fresh, &p_json);
    let q = term(&fresh, &q_json);
    let a = Ty::variable("A").unwrap();
    let x = Var::new("x", a.clone()).unwrap();
    let y = Var::new("y", a.clone()).unwrap();
    let z = Var::new("z", a.clone()).unwrap();
    let f = Var::new("f", Ty::function(a.clone(), a.clone()))
        .unwrap()
        .term();
    let g = Var::new("g", Ty::function(a.clone(), a)).unwrap().term();
    let xy = equation(x.term(), y.term());
    let universal = Tm::forall(x.clone(), equation(x.term(), x.term())).unwrap();
    let functions = equation(f.clone(), g.clone());
    let implication = term(&fresh, &imp(&p_json, &q_json));
    let modus_context = Tm::all(vec![p.clone(), implication]).unwrap();
    let n = Var::new("n", Ty::nat()).unwrap();
    let selected = Tm::select(n.clone(), equation(n.term(), n.term())).unwrap();
    let abstraction = Tm::lambda(x.clone(), x.term());
    let xn = Var::new("x", Ty::nat()).unwrap().term();
    let truth = Tm::truth();
    let expected = BTreeMap::from([
        (
            "identity",
            Sequent {
                lhs: p.clone(),
                rhs: p.clone(),
            },
        ),
        (
            "conjunction_swap",
            Sequent {
                lhs: Tm::all(vec![p.clone(), q.clone()]).unwrap(),
                rhs: Tm::all(vec![q.clone(), p.clone()]).unwrap(),
            },
        ),
        (
            "equality_symmetry",
            Sequent {
                lhs: xy.clone(),
                rhs: equation(y.term(), x.term()),
            },
        ),
        (
            "equality_transitivity",
            Sequent {
                lhs: Tm::all(vec![xy, equation(y.term(), z.term())]).unwrap(),
                rhs: equation(x.term(), z.term()),
            },
        ),
        (
            "implication_introduction",
            Sequent {
                lhs: truth.clone(),
                rhs: term(&fresh, &imp(&p_json, &p_json)),
            },
        ),
        (
            "forall_specialization",
            Sequent {
                lhs: universal.clone(),
                rhs: equation(y.term(), y.term()),
            },
        ),
        (
            "forall_generalization",
            Sequent {
                lhs: truth.clone(),
                rhs: universal,
            },
        ),
        (
            "lambda_congruence",
            Sequent {
                lhs: truth.clone(),
                rhs: equation(abstraction.clone(), abstraction),
            },
        ),
        (
            "type_instantiation",
            Sequent {
                lhs: truth.clone(),
                rhs: equation(xn.clone(), xn),
            },
        ),
        (
            "application_congruence",
            Sequent {
                lhs: functions.clone(),
                rhs: equation(Tm::app(f, x.term()).unwrap(), Tm::app(g, x.term()).unwrap()),
            },
        ),
        (
            "functional_extensionality",
            Sequent {
                lhs: functions.clone(),
                rhs: functions,
            },
        ),
        (
            "choice_witness",
            Sequent {
                lhs: truth.clone(),
                rhs: equation(selected.clone(), selected),
            },
        ),
        (
            "implication_elimination",
            Sequent {
                lhs: modus_context.clone(),
                rhs: q.clone(),
            },
        ),
        (
            "modus_ponens",
            Sequent {
                lhs: modus_context,
                rhs: q,
            },
        ),
        (
            "double_negation",
            Sequent {
                lhs: truth.clone(),
                rhs: term(&fresh, &equal(&[not(&not(&p_json)), p_json.clone()])),
            },
        ),
        (
            "de_morgan",
            Sequent {
                lhs: truth.clone(),
                rhs: term(
                    &fresh,
                    &equal(&[
                        not(&all(&[p_json.clone(), q_json.clone()])),
                        or(&not(&p_json), &not(&q_json)),
                    ]),
                ),
            },
        ),
        (
            "excluded_middle",
            Sequent {
                lhs: truth,
                rhs: term(&fresh, &or(&p_json, &not(&p_json))),
            },
        ),
    ]);
    assert_eq!(proofs.len(), expected.len());
    let mut names = BTreeMap::new();
    for proof in proofs {
        let cid: Cid = proof.proof.parse().unwrap();
        assert!(names.insert(proof.name.clone(), cid).is_none());
        let theorem = fresh.theorem(&cid).unwrap();
        assert_eq!(
            theorem.seq(),
            expected.get(proof.name.as_str()).unwrap(),
            "{}",
            proof.name
        );
        assert_eq!(theorem.seq(), session.theorem(&cid).unwrap().seq());
    }
}

#[test]
fn propositional_procedure_cannot_prove_a_false_formula_or_hide_a_free_variable() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let p = variable("p", &bool_type());
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    };
    let mut hol = Hol::new(&mut callback);
    assert!(hol.propositional(&p, std::slice::from_ref(&p)).is_err());
    assert!(
        hol.propositional(&equal(&[p.clone(), p.clone()]), &[])
            .is_err()
    );
    assert!(
        hol.propositional(
            &equal(&[p.clone(), p.clone()]),
            &[variable("other", &bool_type())]
        )
        .is_err()
    );
}

#[test]
fn a_false_inference_callback_is_never_silently_replaced_with_a_result() {
    let mut submissions = 0;
    let failed = run_library(|_| {
        submissions += 1;
        Err::<String, _>("host refused certificate")
    });
    assert_eq!(failed.unwrap_err(), "host refused certificate");
    assert_eq!(submissions, 1);
}
