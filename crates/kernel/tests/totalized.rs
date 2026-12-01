mod support;

use covalence_kernel::{KernelLimits, KernelSession, Sequent, Tm, Ty, Value, Var};
use covalence_lib_data::Symbol;
use covalence_math_hol::typedef::{application, lambda};
use covalence_math_hol::{Hol, all, bool_type, boolean, forall, imp, not, variable};
use serde_json::json;

fn syntax(value: &Value) -> serde_json::Value {
    serde_json::from_str(&value.to_json().unwrap()).unwrap()
}

fn empty_predicate(source: Ty) -> Tm {
    Tm::lambda(Var::new("p", source).unwrap(), Tm::bool(false))
}

#[test]
fn native_and_json_requests_need_no_proof_or_duplicate_type_fields() {
    let mut session = support::session();
    let predicate = empty_predicate(Ty::variable("A").unwrap());
    let request = json!({"$type":"vc.cov.request#totalSubtype",
        "name":"NativeEmpty", "predicate":syntax(&predicate.value())});
    let result = session.total_subtype_json(&request.to_string()).unwrap();
    assert_eq!(result.definition.parameters, vec![Symbol::from("A")]);
    assert_ne!(result.definition.predicate, predicate);
    assert_eq!(result.laws.len(), 11);
    let nonempty = covalence_math_hol::totalized_nonempty::syntax(
        &syntax(&predicate.value()),
        &syntax(&Ty::variable("A").unwrap().value()),
    );
    let exact_conclusion = application(
        &nonempty.totalized_predicate,
        &nonempty.witness,
        &bool_type(),
    );
    let exact_term = session
        .term(&Value::from_json(&exact_conclusion.to_string()).unwrap())
        .unwrap();
    assert_eq!(
        result.nonempty.judgment,
        Sequent {
            lhs: Tm::truth(),
            rhs: exact_term
        }
        .value()
    );
    assert_eq!(
        result.abs_rep.judgment,
        result.definition.abs_rep.seq().value()
    );
    assert_eq!(
        result.rep_abs.judgment,
        result.definition.rep_abs.seq().value()
    );
    let again = session.total_subtype("NativeEmpty", &predicate).unwrap();
    assert_eq!(again.definition.cid, result.definition.cid);
    assert_eq!(again.definition.abs, result.definition.abs);
    assert_eq!(again.definition.rep, result.definition.rep);
    assert_eq!(again.abs_rep, result.abs_rep);
    assert_eq!(again.rep_abs, result.rep_abs);
    let other = session
        .total_subtype("AnotherNominalEmpty", &predicate)
        .unwrap();
    assert_ne!(other.definition.cid, result.definition.cid);
    for extra in ["proof", "source", "params", "law"] {
        let mut forged = request.clone();
        forged[extra] = json!(result.nonempty.proof.to_string());
        assert!(session.total_subtype_json(&forged.to_string()).is_err());
    }
    // An invocation is not a certificate, even if its data describes a valid type.
    assert!(session.submit_json(&request.to_string()).is_err());
}

#[test]
fn open_predicates_bad_types_and_limits_never_return_type_laws() {
    for name in ["r", "x", "v", "free"] {
        let source = Ty::bool();
        let free = Var::new(name, source.clone()).unwrap();
        let binder = Var::new("bound", source.clone()).unwrap();
        let open = Tm::lambda(
            binder.clone(),
            Tm::eq(vec![binder.term(), free.term()]).unwrap(),
        );
        let mut session = support::session();
        assert!(session.total_subtype("Open", &open).is_err());
        assert_eq!(session.checked_len(), 0);
        let mut infer = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|r| r.proof.to_string())
        };
        assert!(
            Hol::new(&mut infer)
                .total_subtype("Open", &syntax(&open.value()), &bool_type())
                .is_err()
        );
    }
    let mut session = support::session();
    assert!(
        session
            .total_subtype("NotAFunction", &Tm::bool(false))
            .is_err()
    );
    let bad = Tm::lambda(Var::new("n", Ty::nat()).unwrap(), Tm::nat(0u64));
    assert!(session.total_subtype("NotBool", &bad).is_err());
    assert!(
        session
            .total_subtype("", &empty_predicate(Ty::bool()))
            .is_err()
    );
    let mut limited = KernelSession::with_limits(
        session.cas().clone(),
        KernelLimits {
            max_proof_nodes: 0,
            ..KernelLimits::default()
        },
    );
    assert!(
        limited
            .total_subtype("NoBudget", &empty_predicate(Ty::bool()))
            .is_err()
    );
    assert_eq!(limited.checked_len(), 0);
    assert!(
        limited
            .total_subtype_json(&" ".repeat(limited.limits().max_block_bytes + 1))
            .is_err()
    );
}

#[test]
fn empty_predicate_both_composites_are_checked_without_any_assumption() {
    let mut session = support::session();
    let source = Ty::variable("A").unwrap();
    let original = empty_predicate(source.clone());
    let result = session.total_subtype("ActuallyEmpty", &original).unwrap();
    let p = syntax(&original.value());
    let x = variable("x", &syntax(&source.value()));
    let px = application(&p, &x, &bool_type());
    let n = forall(&x, &not(&px));
    let h = not(&not(&n));
    let h_proof = {
        let mut infer = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|r| r.proof.to_string())
        };
        let mut hol = Hol::new(&mut infer);
        // Only this concrete false lambda is reduced. No arbitrary predicate
        // or quantified term is supplied to the evaluator as a truth oracle.
        let not_px = hol.propositional(&not(&px), &[]).unwrap();
        let universal = hol.forall_intro(&not_px, &x).unwrap();
        let atom = variable("atom", &bool_type());
        let double_negation = hol
            .boolean_tautology(&imp(&atom, &not(&not(&atom))), &[(atom.clone(), n.clone())])
            .unwrap();
        hol.implication_elim(&double_negation, &universal).unwrap()
    };
    for law in ["empty_source_identity", "empty_composite_identity"] {
        let receipt = &result.laws[law];
        let premise = receipt.proof.to_string();
        let theorem = session.theorem(&receipt.proof).unwrap();
        let conclusion = syntax(&theorem.seq().rhs.value());
        let proof = {
            let mut infer = |certificate: &str| {
                session
                    .submit_json(certificate)
                    .map(|r| r.proof.to_string())
            };
            let mut hol = Hol::new(&mut infer);
            let implication = hol
                .implication_intro(&all(&[]), &h, &conclusion, &premise)
                .unwrap();
            hol.implication_elim(&implication, &h_proof).unwrap()
        };
        let full = session.theorem(&proof.parse().unwrap()).unwrap();
        assert_eq!(full.seq().lhs, Tm::truth());
        assert_eq!(full.seq().rhs, theorem.seq().rhs);
    }
    assert_eq!(
        session
            .theorem(&result.laws["target_composite"].proof)
            .unwrap()
            .seq()
            .lhs,
        Tm::truth()
    );
}

#[test]
fn hidden_scheme_parameters_and_required_bodies_are_inferred_and_authenticated() {
    let mut session = support::session();
    let hidden = Ty::variable("Hidden").unwrap();
    let z = Var::new("z", hidden.clone()).unwrap();
    let body = Tm::lambda(
        Var::new("n", Ty::nat()).unwrap(),
        Tm::forall(z.clone(), Tm::eq(vec![z.term(), z.term()]).unwrap()).unwrap(),
    );
    let definition = session
        .intern(Tm::scheme_definition(&[Symbol::from("Hidden")], &body).unwrap())
        .unwrap();
    let inner = Tm::scheme(session.cas().as_ref(), definition, vec![hidden.clone()]).unwrap();
    let n = Var::new("n", Ty::nat()).unwrap();
    let outer_body = Tm::lambda(n.clone(), Tm::app(inner, n.term()).unwrap());
    let outer_definition = session
        .intern(Tm::scheme_definition(&[Symbol::from("Hidden")], &outer_body).unwrap())
        .unwrap();
    let predicate = Tm::scheme(session.cas().as_ref(), outer_definition, vec![hidden]).unwrap();
    let result = session
        .total_subtype("HiddenNatPredicate", &predicate)
        .unwrap();
    assert_eq!(result.definition.parameters, vec![Symbol::from("Hidden")]);
    assert_eq!(
        result.definition.abs.ty(),
        &Ty::function(Ty::nat(), result.definition.ty.clone())
    );
    let mut wrong = syntax(&predicate.value());
    wrong["tys"] = json!([]);
    assert!(
        session
            .term(&Value::from_json(&wrong.to_string()).unwrap())
            .is_err()
    );
    let blocks = session.blocks().collect::<Vec<_>>();
    let mut fresh = support::session();
    let mut missing = support::session();
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes.clone()).unwrap();
        if cid != definition {
            missing.insert_block(cid, bytes).unwrap();
        }
    }
    for receipt in std::iter::once(&result.nonempty)
        .chain(std::iter::once(&result.abs_rep))
        .chain(result.laws.values())
    {
        assert_eq!(
            fresh.replay(&receipt.proof).unwrap().judgment,
            receipt.judgment
        );
    }
    assert!(missing.replay(&result.abs_rep.proof).is_err());
    // A Tm obtained in another store is still redecoded and authenticated by
    // this receiving session. Its transitive constant body cannot be omitted.
    assert!(missing.total_subtype("ForeignMissing", &predicate).is_err());
    assert!(
        support::session()
            .total_subtype("ForeignNoBytes", &predicate)
            .is_err()
    );
    assert!(fresh.total_subtype("ForeignComplete", &predicate).is_ok());
    let bytes = session.block(&definition).unwrap();
    let mut corrupted = bytes.to_vec();
    corrupted[0] ^= 1;
    assert!(
        support::session()
            .insert_block(definition, corrupted)
            .is_err()
    );
}

#[test]
fn receipts_descriptors_and_missing_nonemptiness_cannot_promote_a_law() {
    let mut session = support::session();
    let result = session
        .total_subtype("ProofBoundary", &empty_predicate(Ty::bool()))
        .unwrap();
    let descriptor = result.definition.cid;
    let mut fresh = support::session();
    for (cid, bytes) in session.blocks() {
        if cid == descriptor || cid == result.abs_rep.proof {
            fresh.insert_block(cid, bytes).unwrap();
        }
    }
    assert!(fresh.replay(&descriptor).is_err());
    assert!(fresh.replay(&result.abs_rep.proof).is_err());
    assert_eq!(fresh.checked_len(), 0);
    let judgment = fresh.intern(result.abs_rep.judgment.clone()).unwrap();
    assert!(fresh.replay(&judgment).is_err());
    let fake = session.submit_json(&json!({"$type":"vc.cov.proof#typedefAbsRep", "name":"ProofBoundary", "premise":{"$link":descriptor.to_string()}}).to_string());
    assert!(fake.is_err());
    // Nonemptiness must remain a real proof dependency, independently of all
    // nominal/type/role data already present in a receiving store.
    let mut absent = support::session();
    for (cid, bytes) in session.blocks() {
        if cid != result.nonempty.proof {
            absent.insert_block(cid, bytes).unwrap();
        }
    }
    assert!(absent.replay(&result.rep_abs.proof).is_err());
}

#[test]
fn old_fixed_polymorphic_constants_are_not_relabelled_but_mono_predicates_work() {
    let mut session = support::session();
    let a = Ty::variable("A").unwrap();
    let body = Tm::lambda(Var::new("p", a).unwrap(), Tm::bool(true));
    let legacy = session.define(body.value()).unwrap();
    // A legacy definition still has its old identity and cannot acquire a
    // uniform polymorphic declaration through the totalized convenience API.
    let predicate = Tm::constant(session.cas().as_ref(), legacy).unwrap();
    assert!(session.total_subtype("LegacyPoly", &predicate).is_err());
    let mono_body = lambda(&variable("p", &bool_type()), &boolean(false));
    let mono = session.define_json(&mono_body.to_string()).unwrap();
    let mono_predicate = Tm::constant(session.cas().as_ref(), mono).unwrap();
    assert!(session.total_subtype("LegacyMono", &mono_predicate).is_ok());
}
