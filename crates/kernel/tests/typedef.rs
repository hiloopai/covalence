mod support;

use std::{collections::BTreeMap, sync::Arc};

use covalence_kernel::{Cid, KernelLimits, KernelSession, Receipt, Tm, TmKind, Ty, Value, Var};
use covalence_lib_data::Symbol;
use serde_json::json;

fn syntax(term: &Tm) -> serde_json::Value {
    serde_json::from_str(&term.value().to_json().unwrap()).unwrap()
}

fn submit(session: &mut KernelSession, value: serde_json::Value) -> Receipt {
    session.submit_json(&value.to_string()).unwrap()
}

fn predicate(ty: Ty) -> Tm {
    Tm::lambda(Var::new("r", ty).unwrap(), Tm::bool(true))
}

fn nonempty(session: &mut KernelSession, predicate: &Tm, witness: &Tm) -> Receipt {
    let body = submit(session, json!({"$type":"vc.cov.proof#truth"}));
    application_witness(session, predicate, witness, &body)
}

fn application_witness(
    session: &mut KernelSession,
    predicate: &Tm,
    witness: &Tm,
    body: &Receipt,
) -> Receipt {
    let term = Tm::app(predicate.clone(), witness.clone()).unwrap();
    let beta = submit(
        session,
        json!({"$type":"vc.cov.proof#beta", "term":syntax(&term)}),
    );
    let reversed = submit(
        session,
        json!({"$type":"vc.cov.proof#eqSymm", "premise":{"$link":beta.proof.to_string()}}),
    );
    submit(
        session,
        json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":reversed.proof.to_string()}, "premise":{"$link":body.proof.to_string()}}),
    )
}

fn law(role: &str, name: &str, premise: Cid) -> Value {
    Value::from_json(&json!({"$type":format!("vc.cov.proof#typedef{role}"), "name":name, "premise":{"$link":premise.to_string()}}).to_string()).unwrap()
}

#[test]
fn critical_free_witness_parameters_and_exact_laws_replay_from_only_certificates() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let b = Ty::variable("B").unwrap();
    let c = Ty::variable("C").unwrap();
    let d = Ty::variable("D").unwrap();
    let representation = Ty::function(a, b);
    let z = Var::new("z", c).unwrap();
    let reflexivity = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&z.term())}),
    );
    let body = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#forallIntro", "var":syntax(&z.term()), "premise":{"$link":reflexivity.proof.to_string()}}),
    );
    let predicate = Tm::lambda(
        Var::new("r", representation.clone()).unwrap(),
        Tm::forall(z.clone(), Tm::eq(vec![z.term(), z.term()]).unwrap()).unwrap(),
    );
    let e = Var::new("e", d).unwrap();
    let f = Var::new("f", representation).unwrap();
    let witness = Tm::app(Tm::lambda(e.clone(), f.term()), e.term()).unwrap();
    let checked = application_witness(&mut source, &predicate, &witness, &body);
    assert_eq!(
        source
            .theorem(&checked.proof)
            .unwrap()
            .seq()
            .rhs
            .free_vars()
            .len(),
        2
    );
    let definition = source
        .new_basic_type_definition("Critical", &checked.proof)
        .unwrap();
    assert_eq!(
        definition
            .parameters
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>(),
        ["A", "B", "C"]
    );
    assert_eq!(definition.operator.arity(), 3);
    let descriptor = covalence_tcb_kernel::read(source.cas().as_ref(), definition.cid)
        .unwrap()
        .1;
    let Value::Map(fields) = descriptor else {
        panic!("expected descriptor")
    };
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["$type", "name", "params", "predicate"]
    );
    let abs_rep = source
        .submit(law("AbsRep", "Critical", checked.proof))
        .unwrap();
    let rep_abs = source
        .submit(law("RepAbs", "Critical", checked.proof))
        .unwrap();
    assert_eq!(abs_rep.judgment, definition.abs_rep.seq().value());
    assert_eq!(rep_abs.judgment, definition.rep_abs.seq().value());
    assert!(definition.abs_rep.seq().rhs.free_vars().is_empty());
    assert!(definition.rep_abs.seq().rhs.free_vars().is_empty());

    // Generated descriptor/declarations can be reconstructed by checked replay.
    let mut fresh = support::session();
    for (cid, bytes) in source.blocks() {
        let value = Value::decode(bytes.as_ref()).unwrap();
        if matches!(&value, Value::Map(fields) if matches!(fields.get("$type"), Some(Value::String(tag)) if tag.starts_with("vc.cov.proof#")))
        {
            fresh.insert_block(cid, bytes).unwrap();
        }
    }
    assert_eq!(fresh.replay(&abs_rep.proof).unwrap(), abs_rep);
    assert_eq!(fresh.replay(&rep_abs.proof).unwrap(), rep_abs);
    assert_eq!(
        fresh
            .new_basic_type_definition("Critical", &checked.proof)
            .unwrap()
            .cid,
        definition.cid
    );
}

#[test]
fn witnesses_and_proof_histories_change_certificates_but_preserve_nominal_law_identity() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let predicate = predicate(a.clone());
    let first = nonempty(
        &mut source,
        &predicate,
        &Var::new("first", a.clone()).unwrap().term(),
    );
    let second = nonempty(
        &mut source,
        &predicate,
        &Var::new("second", a).unwrap().term(),
    );
    let first_conclusion = source.theorem(&first.proof).unwrap().seq().rhs.clone();
    let reflexivity = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&first_conclusion)}),
    );
    let alternate = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":reflexivity.proof.to_string()}, "premise":{"$link":first.proof.to_string()}}),
    );
    let definitions = [first.proof, second.proof, alternate.proof]
        .map(|proof| source.new_basic_type_definition("Copy", &proof).unwrap());
    for definition in &definitions[1..] {
        assert_eq!(definition.cid, definitions[0].cid);
        assert_eq!(definition.abs.value(), definitions[0].abs.value());
        assert_eq!(definition.rep.value(), definitions[0].rep.value());
        assert_eq!(
            definition.abs_rep.seq().value(),
            definitions[0].abs_rep.seq().value()
        );
        assert_eq!(
            definition.rep_abs.seq().value(),
            definitions[0].rep_abs.seq().value()
        );
    }
    let first_law = source.submit(law("AbsRep", "Copy", first.proof)).unwrap();
    let second_law = source.submit(law("AbsRep", "Copy", second.proof)).unwrap();
    assert_ne!(first_law.proof, second_law.proof);
    assert_eq!(first_law.judgment, second_law.judgment);
    assert_ne!(
        source
            .new_basic_type_definition("OtherCopy", &first.proof)
            .unwrap()
            .cid,
        definitions[0].cid
    );
    assert_ne!(
        definitions[0].abs.constant_cid(),
        definitions[0].rep.constant_cid()
    );
}

#[test]
fn free_predicate_and_assumption_bearing_or_false_witnesses_never_issue_laws() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let r = Var::new("r", a.clone()).unwrap();
    let w = Var::new("w", a).unwrap().term();
    let free = Var::new("free", Ty::bool()).unwrap().term();
    let free_equality = Tm::eq(vec![free.clone(), free.clone()]).unwrap();
    let reflexivity = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&free)}),
    );
    let open_predicate = Tm::lambda(r.clone(), free_equality);
    let open = application_witness(&mut source, &open_predicate, &w, &reflexivity);
    assert!(
        source
            .submit(law("AbsRep", "OpenPredicate", open.proof))
            .is_err()
    );
    assert!(
        source
            .new_basic_type_definition("OpenPredicate", &open.proof)
            .is_err()
    );

    let closed = nonempty(&mut source, &Tm::lambda(r.clone(), Tm::bool(true)), &w);
    let assumed = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#weaken", "premise":{"$link":closed.proof.to_string()}, "assumption":syntax(&free)}),
    );
    assert!(
        source
            .submit(law("RepAbs", "Assumed", assumed.proof))
            .is_err()
    );
    let false_application = Tm::app(Tm::lambda(r, Tm::bool(false)), w).unwrap();
    let false_assumption = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#id", "term":syntax(&false_application)}),
    );
    assert!(
        source
            .submit(law("AbsRep", "False", false_assumption.proof))
            .is_err()
    );
    let truth = submit(&mut source, json!({"$type":"vc.cov.proof#truth"}));
    assert!(
        source
            .submit(law("AbsRep", "NotAnApplication", truth.proof))
            .is_err()
    );
    assert!(source.submit(law("AbsRep", "", closed.proof)).is_err());
}

#[test]
fn raw_descriptors_judgments_and_duplicate_claim_fields_do_not_replace_nonemptiness() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let checked = nonempty(
        &mut source,
        &predicate(a.clone()),
        &Var::new("w", a).unwrap().term(),
    );
    let definition = source
        .new_basic_type_definition("Copy", &checked.proof)
        .unwrap();
    assert!(source.replay(&definition.cid).is_err());
    let statement = source.intern(checked.judgment).unwrap();
    assert!(source.submit(law("AbsRep", "Copy", statement)).is_err());
    let mut duplicate = law("AbsRep", "Copy", checked.proof);
    let Value::Map(fields) = &mut duplicate else {
        panic!()
    };
    fields.insert("params".into(), Value::List(vec![]));
    assert!(source.submit(duplicate).is_err());
    let forged = source
        .intern(Value::from_json(r#"{"$type":"vc.cov.proof#assert","rhs":true}"#).unwrap())
        .unwrap();
    assert!(source.submit(law("RepAbs", "Copy", forged)).is_err());
}

#[test]
fn required_nonemptiness_dependencies_and_execution_budgets_are_enforced() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let checked = nonempty(
        &mut source,
        &predicate(a.clone()),
        &Var::new("w", a).unwrap().term(),
    );
    let definition = source
        .new_basic_type_definition("Copy", &checked.proof)
        .unwrap();
    let certificate = source.submit(law("AbsRep", "Copy", checked.proof)).unwrap();
    let mut missing = support::session();
    for (cid, bytes) in source.blocks().filter(|(cid, _)| *cid != checked.proof) {
        missing.insert_block(cid, bytes).unwrap();
    }
    assert!(missing.replay(&certificate.proof).is_err());
    // Importing all descriptor data cannot fill in the absent proof dependency.
    assert!(missing.term(&definition.abs.value()).is_ok());
    let store = Arc::new(support::TrackedCas::default());
    let mut bounded = KernelSession::with_limits(
        store,
        KernelLimits {
            max_proof_nodes: 1,
            ..KernelLimits::default()
        },
    );
    for (cid, bytes) in source.blocks() {
        bounded.insert_block(cid, bytes).unwrap();
    }
    assert!(bounded.replay(&certificate.proof).is_err());
    assert_eq!(bounded.checked_len(), 0);
}

#[test]
fn constructor_and_scheme_arity_and_duplicated_type_annotations_are_checked() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let checked = nonempty(
        &mut source,
        &predicate(a.clone()),
        &Var::new("w", a).unwrap().term(),
    );
    let definition = source
        .new_basic_type_definition("Copy", &checked.proof)
        .unwrap();
    let opaque = Ty::application(definition.operator.clone(), vec![]).unwrap();
    assert_ne!(opaque, definition.ty);
    assert!(
        Tm::app(
            definition.rep.clone(),
            Var::new("wrong_instance", opaque).unwrap().term()
        )
        .is_err()
    );
    assert!(
        Tm::scheme(
            source.cas().as_ref(),
            definition.abs.constant_cid().unwrap(),
            vec![]
        )
        .is_err()
    );
    let mut wrong = definition.abs.value();
    let Value::Map(fields) = &mut wrong else {
        panic!()
    };
    fields.insert("ty".into(), Ty::bool().value());
    assert!(source.term(&wrong).is_err());
    assert!(Tm::app(definition.abs, Tm::bool(false)).is_err());
}

#[test]
fn merged_binder_types_remain_distinct_under_checked_and_fresh_type_instantiation() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let b = Ty::variable("B").unwrap();
    let outer = Var::new("x", b).unwrap();
    let inner = Var::new("x", a.clone()).unwrap();
    let refl = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&outer.term())}),
    );
    let inner_proof = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#forallIntro", "var":syntax(&inner.term()), "premise":{"$link":refl.proof.to_string()}}),
    );
    let body = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#forallIntro", "var":syntax(&outer.term()), "premise":{"$link":inner_proof.proof.to_string()}}),
    );
    let p = Tm::lambda(
        Var::new("r", a.clone()).unwrap(),
        Tm::forall(
            outer,
            Tm::forall(
                inner,
                source.theorem(&refl.proof).unwrap().seq().rhs.clone(),
            )
            .unwrap(),
        )
        .unwrap(),
    );
    let checked = application_witness(&mut source, &p, &Var::new("w", a).unwrap().term(), &body);
    let definition = source
        .new_basic_type_definition("CaptureCopy", &checked.proof)
        .unwrap();
    let generic = source
        .submit(law("RepAbs", "CaptureCopy", checked.proof))
        .unwrap();
    let merged = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#typeInst", "premise":{"$link":generic.proof.to_string()}, "types":{"A":{"$type":"vc.cov.ty#nat"}, "B":{"$type":"vc.cov.ty#nat"}}}),
    );
    let types = BTreeMap::from([("A".into(), Ty::nat()), ("B".into(), Ty::nat())]);
    assert_eq!(
        merged.judgment,
        definition
            .rep_abs
            .instantiate_types(&types)
            .unwrap()
            .seq()
            .value()
    );
    let expected = p.instantiate_types(&types).unwrap();
    let TmKind::Lambda { body, .. } = expected.kind() else {
        panic!()
    };
    let TmKind::Forall { var: first, body } = body.kind() else {
        panic!()
    };
    let TmKind::Forall { var: second, body } = body.kind() else {
        panic!()
    };
    assert_ne!(first, second);
    assert_eq!(body, &Tm::eq(vec![first.term(), first.term()]).unwrap());
    let mut fresh = support::session();
    for (cid, bytes) in source.blocks() {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert_eq!(fresh.replay(&merged.proof).unwrap(), merged);
}

#[test]
fn a_proper_zero_subtype_has_a_guarded_representation_law_at_zero_arity() {
    let mut source = support::session();
    let n = Var::new("n", Ty::nat()).unwrap();
    let zero = Tm::nat(0u8);
    let p = Tm::lambda(n.clone(), Tm::eq(vec![n.term(), zero.clone()]).unwrap());
    let reflexivity = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&zero)}),
    );
    let checked = application_witness(&mut source, &p, &zero, &reflexivity);
    let definition = source
        .new_basic_type_definition("OnlyZero", &checked.proof)
        .unwrap();
    assert!(definition.parameters.is_empty());
    assert_eq!(definition.operator.arity(), 0);
    let guarded = source
        .submit(law("RepAbs", "OnlyZero", checked.proof))
        .unwrap();
    let one = Tm::nat(1u8);
    let instance = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#forallElim", "premise":{"$link":guarded.proof.to_string()}, "arg":syntax(&one)}),
    );
    let truth = submit(&mut source, json!({"$type":"vc.cov.proof#truth"}));
    // The guarded equivalence cannot be used with a truth proof to issue
    // the invalid claim that every source value is a member/fixed point.
    assert!(source.submit_json(&json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":instance.proof.to_string()}, "premise":{"$link":truth.proof.to_string()}}).to_string()).is_err());
    assert!(covalence_tcb_kernel::Thm::delta(&definition.abs, None).is_err());
    assert!(covalence_tcb_kernel::Thm::delta(&definition.rep, None).is_err());
}

#[test]
fn hidden_transitive_scheme_parameters_and_their_required_bytes_are_checked_on_replay() {
    let mut source = support::session();
    let z = Var::new("z", Ty::variable("Z").unwrap()).unwrap();
    let body = Tm::forall(z.clone(), Tm::eq(vec![z.term(), z.term()]).unwrap()).unwrap();
    let original = Tm::lambda(Var::new("r", Ty::nat()).unwrap(), body);
    let inner_cid = source
        .define(Tm::scheme_definition(&[Symbol::from("Z")], &original).unwrap())
        .unwrap();
    let inner = Tm::scheme(
        source.cas().as_ref(),
        inner_cid,
        vec![Ty::variable("C").unwrap()],
    )
    .unwrap();
    let wrapper_cid = source
        .define(Tm::scheme_definition(&[Symbol::from("C")], &inner).unwrap())
        .unwrap();
    let p = Tm::scheme(
        source.cas().as_ref(),
        wrapper_cid,
        vec![Ty::variable("Hidden").unwrap()],
    )
    .unwrap();
    let witness = Tm::nat(0u8);
    let argument = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&witness)}),
    );
    let outer_delta = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#defElim", "term":syntax(&p)}),
    );
    let outer_application = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#appCong", "function":{"$link":outer_delta.proof.to_string()}, "argument":{"$link":argument.proof.to_string()}}),
    );
    let instantiated_inner = Tm::scheme(
        source.cas().as_ref(),
        inner_cid,
        vec![Ty::variable("Hidden").unwrap()],
    )
    .unwrap();
    let inner_delta = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#defElim", "term":syntax(&instantiated_inner)}),
    );
    let inner_application = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#appCong", "function":{"$link":inner_delta.proof.to_string()}, "argument":{"$link":argument.proof.to_string()}}),
    );
    let changed = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqTrans", "left":{"$link":outer_application.proof.to_string()}, "right":{"$link":inner_application.proof.to_string()}}),
    );
    let lambda = original
        .instantiate_types(&BTreeMap::from([(
            "Z".into(),
            Ty::variable("Hidden").unwrap(),
        )]))
        .unwrap();
    let beta = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#beta", "term":syntax(&Tm::app(lambda, witness).unwrap())}),
    );
    let equation = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqTrans", "left":{"$link":changed.proof.to_string()}, "right":{"$link":beta.proof.to_string()}}),
    );
    let hidden = Var::new("z", Ty::variable("Hidden").unwrap()).unwrap();
    let reflexivity = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqRefl", "term":syntax(&hidden.term())}),
    );
    let universal = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#forallIntro", "var":syntax(&hidden.term()), "premise":{"$link":reflexivity.proof.to_string()}}),
    );
    let reversed = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqSymm", "premise":{"$link":equation.proof.to_string()}}),
    );
    let checked = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":reversed.proof.to_string()}, "premise":{"$link":universal.proof.to_string()}}),
    );
    let definition = source
        .new_basic_type_definition("HiddenBody", &checked.proof)
        .unwrap();
    assert_eq!(
        definition
            .parameters
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>(),
        ["Hidden"]
    );
    let law = source
        .submit(law("RepAbs", "HiddenBody", checked.proof))
        .unwrap();
    let merged = submit(
        &mut source,
        json!({"$type":"vc.cov.proof#typeInst", "premise":{"$link":law.proof.to_string()}, "types":{"Hidden":{"$type":"vc.cov.ty#nat"}}}),
    );
    let mut fresh = support::session();
    let mut missing = support::session();
    for (cid, bytes) in source.blocks() {
        fresh.insert_block(cid, bytes.clone()).unwrap();
        if cid != inner_cid {
            missing.insert_block(cid, bytes).unwrap();
        }
    }
    assert_eq!(fresh.replay(&merged.proof).unwrap(), merged);
    assert!(missing.replay(&law.proof).is_err());
    let malformed = Value::from_json(
        &json!({"$type":"vc.cov.def#schemeTerm", "params":[], "body":syntax(&original)})
            .to_string(),
    )
    .unwrap();
    let malformed_cid = source.intern(malformed).unwrap();
    assert!(Tm::scheme(source.cas().as_ref(), malformed_cid, vec![]).is_err());
}
