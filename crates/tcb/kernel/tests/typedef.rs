use std::{collections::BTreeMap, sync::Mutex};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Codec, HashFn};
use covalence_lib_data::{Bytes, Symbol};
use covalence_tcb_kernel::{
    Cid, Thm, Tm, TmKind, Ty, TypeDefinition, Value, Var, define, define_subtype, intern,
    new_basic_type_definition, read,
};

#[derive(Default)]
struct Store {
    blocks: Mutex<BTreeMap<Cid, Bytes>>,
    corrupt_reads: bool,
    wrong_put_key: bool,
}

impl Get for Store {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Ok(self.blocks.lock().unwrap().get(cid).cloned().map(|bytes| {
            if self.corrupt_reads {
                Bytes::from_static(b"forged typedef declaration")
            } else {
                bytes
            }
        }))
    }
}
impl AsyncGet for Store {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}
impl Put for Store {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes).into();
        self.blocks.lock().unwrap().insert(cid, bytes);
        Ok(if self.wrong_put_key {
            Value::String("unrelated key".into()).cid().unwrap().into()
        } else {
            cid
        })
    }
}
impl AsyncPut for Store {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for Store {}

fn ty(name: &str) -> Ty {
    Ty::variable(name).unwrap()
}

fn true_predicate(source: Ty) -> Tm {
    Tm::lambda(Var::new("r", source).unwrap(), Tm::bool(true))
}

fn witness_from_body(predicate: &Tm, witness: &Tm, body: &Thm) -> Thm {
    Thm::beta(
        &Tm::app(predicate.clone(), witness.clone()).unwrap(),
        Some(&body.seq().lhs),
    )
    .unwrap()
    .symm()
    .unwrap()
    .eq_mp(body)
    .unwrap()
}

fn true_witness(predicate: &Tm, witness: &Tm) -> Thm {
    witness_from_body(predicate, witness, &Thm::truth(None).unwrap())
}

fn assert_exact_laws(definition: &TypeDefinition, source: Ty) {
    let x = Var::new("x", definition.ty.clone()).unwrap();
    let y = Var::new("y", source.clone()).unwrap();
    let abs_rep = Tm::forall(
        x.clone(),
        Tm::eq(vec![
            Tm::app(
                definition.abs.clone(),
                Tm::app(definition.rep.clone(), x.term()).unwrap(),
            )
            .unwrap(),
            x.term(),
        ])
        .unwrap(),
    )
    .unwrap();
    let representation_equation = Tm::eq(vec![
        Tm::app(
            definition.rep.clone(),
            Tm::app(definition.abs.clone(), y.term()).unwrap(),
        )
        .unwrap(),
        y.term(),
    ])
    .unwrap();
    let rep_abs = Tm::forall(
        y.clone(),
        Tm::eq(vec![
            Tm::app(definition.predicate.clone(), y.term()).unwrap(),
            representation_equation.clone(),
        ])
        .unwrap(),
    )
    .unwrap();
    assert_eq!(definition.abs_rep.seq().lhs, Tm::truth());
    assert_eq!(definition.abs_rep.seq().rhs, abs_rep);
    assert_eq!(definition.rep_abs.seq().lhs, Tm::truth());
    assert_eq!(definition.rep_abs.seq().rhs, rep_abs);
    assert_ne!(
        definition.rep_abs.seq().rhs,
        Tm::forall(y, representation_equation).unwrap()
    );
    assert_eq!(
        definition.abs.ty(),
        &Ty::function(source.clone(), definition.ty.clone())
    );
    assert_eq!(
        definition.rep.ty(),
        &Ty::function(definition.ty.clone(), source)
    );
    assert!(definition.abs_rep.seq().rhs.free_vars().is_empty());
    assert!(definition.rep_abs.seq().rhs.free_vars().is_empty());
}

#[test]
fn unary_copy_accepts_a_free_polymorphic_witness_and_proves_exact_laws() {
    let store = Store::default();
    let source = ty("A");
    let predicate = true_predicate(source.clone());
    let witness = Var::new("free", source.clone()).unwrap().term();
    let proof = true_witness(&predicate, &witness);
    assert!(!proof.seq().rhs.free_vars().is_empty());
    let definition = new_basic_type_definition(&store, "Copy", &proof).unwrap();
    assert_eq!(definition.parameters, vec![Symbol::from("A")]);
    assert_eq!(definition.operator.arity(), 1);
    assert_eq!(definition.operator.cid(), definition.cid);
    assert_exact_laws(&definition, source);
    assert!(Thm::delta(&definition.abs, None).is_err());
    assert!(Thm::delta(&definition.rep, None).is_err());
}

#[test]
fn arbitrary_function_representation_has_two_uniform_parameters() {
    let store = Store::default();
    let source = Ty::function(ty("A"), ty("B"));
    let predicate = true_predicate(source.clone());
    let witness = Var::new("f", source.clone()).unwrap().term();
    let definition =
        new_basic_type_definition(&store, "FunctionCopy", &true_witness(&predicate, &witness))
            .unwrap();
    assert_eq!(
        definition.parameters,
        vec![Symbol::from("A"), Symbol::from("B")]
    );
    assert_exact_laws(&definition, source);
    let merged = BTreeMap::from([
        ("A".into(), Ty::list(Ty::nat())),
        ("B".into(), Ty::list(Ty::nat())),
    ]);
    let abs = definition.abs.instantiate_types(&merged).unwrap();
    let rep = definition.rep.instantiate_types(&merged).unwrap();
    let output = definition.ty.instantiate(&merged);
    let source = Ty::function(Ty::list(Ty::nat()), Ty::list(Ty::nat()));
    assert_eq!(abs.ty(), &Ty::function(source.clone(), output.clone()));
    assert_eq!(rep.ty(), &Ty::function(output, source));
    assert_eq!(Tm::decode(&store, &abs.value()).unwrap(), abs);
    assert_eq!(Tm::decode(&store, &rep.value()).unwrap(), rep);
    assert!(definition.abs_rep.instantiate_types(&merged).is_ok());
    assert!(definition.rep_abs.instantiate_types(&merged).is_ok());
}

#[test]
fn hidden_predicate_parameter_is_included_but_witness_only_parameter_is_not() {
    let store = Store::default();
    let source = Ty::function(ty("A"), ty("B"));
    let z = Var::new("z", ty("C")).unwrap();
    let body = Thm::refl(&z.term(), None).unwrap().forall_intro(z).unwrap();
    let predicate = Tm::lambda(
        Var::new("r", source.clone()).unwrap(),
        body.seq().rhs.clone(),
    );
    let f = Var::new("f", source.clone()).unwrap().term();
    let e = Var::new("e", ty("D")).unwrap();
    let witness = Tm::app(Tm::lambda(e.clone(), f), e.term()).unwrap();
    let proof = witness_from_body(&predicate, &witness, &body);
    let definition = new_basic_type_definition(&store, "HiddenCopy", &proof).unwrap();
    assert_eq!(
        definition.parameters,
        ["A", "B", "C"].map(Symbol::from).to_vec()
    );
    assert_eq!(definition.operator.arity(), 3);
    assert_exact_laws(&definition, source);
    let (_, descriptor) = read(&store, definition.cid).unwrap();
    let Value::Map(fields) = descriptor else {
        panic!()
    };
    assert_eq!(fields.len(), 4);
    assert_eq!(fields["$type"], Value::String("vc.cov.def#typedef".into()));
    assert_eq!(fields["name"], Value::String("HiddenCopy".into()));
    assert_eq!(fields["predicate"], predicate.value());
    assert_eq!(
        fields["params"],
        Value::List(
            ["A", "B", "C"]
                .map(|name| Value::String(name.into()))
                .to_vec()
        )
    );
    for forbidden in ["source", "witness", "proof"] {
        assert!(!fields.contains_key(forbidden));
    }
    assert!(
        !definition
            .abs_rep
            .seq()
            .value()
            .to_json()
            .unwrap()
            .contains("\"D\"")
    );
    assert!(
        !definition
            .rep_abs
            .seq()
            .value()
            .to_json()
            .unwrap()
            .contains("\"D\"")
    );
}

#[test]
fn hidden_parameters_in_transitive_loaded_scheme_bodies_are_inferred() {
    let store = Store::default();
    let r = Var::new("r", Ty::nat()).unwrap();
    let z = Var::new("z", ty("Z")).unwrap();
    let body = Thm::refl(&z.term(), None).unwrap().forall_intro(z).unwrap();
    let predicate = Tm::lambda(r, body.seq().rhs.clone());
    let cid = intern(
        &store,
        &Tm::scheme_definition(&[Symbol::from("Z")], &predicate).unwrap(),
    )
    .unwrap();
    let inner = Tm::scheme(&store, cid, vec![ty("C")]).unwrap();
    let wrapper = intern(
        &store,
        &Tm::scheme_definition(&[Symbol::from("C")], &inner).unwrap(),
    )
    .unwrap();
    let predicate = Tm::scheme(&store, wrapper, vec![ty("Hidden")]).unwrap();
    let witness = Var::new("w", Ty::nat()).unwrap().term();
    let delta = Thm::delta(&predicate, None).unwrap();
    let TmKind::Eq(unfolded) = delta.seq().rhs.kind() else {
        panic!()
    };
    let delta2 = Thm::delta(&unfolded[1], None).unwrap();
    let TmKind::Eq(unfolded2) = delta2.seq().rhs.kind() else {
        panic!()
    };
    let z = Var::new("z", ty("Hidden")).unwrap();
    let body = Thm::refl(&z.term(), None).unwrap().forall_intro(z).unwrap();
    let proof = witness_from_body(&unfolded2[1], &witness, &body);
    let function_eq = delta.trans(&delta2).unwrap();
    let application_eq = function_eq
        .app_cong(&Thm::refl(&witness, None).unwrap())
        .unwrap();
    let proof = application_eq.symm().unwrap().eq_mp(&proof).unwrap();
    let definition = new_basic_type_definition(&store, "HiddenNat", &proof).unwrap();
    assert_eq!(definition.parameters, vec![Symbol::from("Hidden")]);
    assert_exact_laws(&definition, Ty::nat());
    let instance = definition
        .rep_abs
        .instantiate_types(&BTreeMap::from([("Hidden".into(), Ty::list(Ty::bool()))]))
        .unwrap();
    assert_eq!(
        Tm::decode(&store, &instance.seq().rhs.value()).unwrap(),
        instance.seq().rhs
    );
}

#[test]
fn witness_and_proof_history_never_change_nominal_or_judgment_identities() {
    let store = Store::default();
    let predicate = true_predicate(ty("A"));
    let x = Var::new("x", ty("A")).unwrap().term();
    let y = Var::new("arbitrary_other_name", ty("A")).unwrap().term();
    let first = new_basic_type_definition(&store, "Copy", &true_witness(&predicate, &x)).unwrap();
    let proof = true_witness(&predicate, &y);
    let proof = Thm::refl(&proof.seq().rhs, None)
        .unwrap()
        .eq_mp(&proof)
        .unwrap();
    let second = new_basic_type_definition(&store, "Copy", &proof).unwrap();
    assert_eq!(first.cid, second.cid);
    assert_eq!(first.ty, second.ty);
    assert_eq!(first.abs, second.abs);
    assert_eq!(first.rep, second.rep);
    assert_eq!(first.abs_rep, second.abs_rep);
    assert_eq!(first.rep_abs, second.rep_abs);
    assert_eq!(
        first.abs_rep.seq().value().cid().unwrap(),
        second.abs_rep.seq().value().cid().unwrap()
    );
    assert_eq!(
        first.rep_abs.seq().value().cid().unwrap(),
        second.rep_abs.seq().value().cid().unwrap()
    );
}

#[test]
fn nominal_and_role_names_are_separate_even_when_source_equals_result_shape() {
    let store = Store::default();
    let predicate = true_predicate(Ty::nat());
    let proof = true_witness(&predicate, &Tm::nat(0u8));
    let first = new_basic_type_definition(&store, "Copy", &proof).unwrap();
    let other = new_basic_type_definition(&store, "Copy:abs", &proof).unwrap();
    assert_ne!(first.cid, other.cid);
    assert_ne!(first.ty, other.ty);
    assert_ne!(first.abs, first.rep);
    assert_ne!(first.abs, other.abs);
    assert_ne!(first.rep, other.rep);
    assert_eq!(first.operator.arity(), 0);
    assert_exact_laws(&first, Ty::nat());
    assert!(new_basic_type_definition(&store, "", &proof).is_err());
    let TmKind::Scheme { cid, .. } = first.abs.kind() else {
        panic!()
    };
    let (_, Value::Map(declaration)) = read(&store, *cid).unwrap() else {
        panic!()
    };
    assert_eq!(
        declaration["name"],
        Value::String(format!("typedef:{}:abs", first.cid))
    );
    assert_eq!(declaration["params"], Value::List(vec![]));
}

#[test]
fn free_predicates_assumptions_and_non_application_claims_are_rejected() {
    let store = Store::default();
    let q = Var::new("q", Ty::bool()).unwrap().term();
    let body = Thm::refl(&q, None).unwrap();
    let predicate = Tm::lambda(Var::new("r", ty("A")).unwrap(), body.seq().rhs.clone());
    let witness = Var::new("x", ty("A")).unwrap().term();
    let proof = witness_from_body(&predicate, &witness, &body);
    assert!(new_basic_type_definition(&store, "FreePredicate", &proof).is_err());
    let predicate = true_predicate(Ty::nat());
    let proof = true_witness(&predicate, &Tm::nat(0u8));
    assert!(
        new_basic_type_definition(&store, "Assumed", &proof.weaken(&Tm::bool(true)).unwrap())
            .is_err()
    );
    assert!(new_basic_type_definition(&store, "Claim", &Thm::truth(None).unwrap()).is_err());
    let false_predicate = Tm::lambda(Var::new("r", Ty::nat()).unwrap(), Tm::bool(false));
    let false_instance = Tm::app(false_predicate, Tm::nat(0u8)).unwrap();
    assert!(new_basic_type_definition(&store, "False", &Thm::id(false_instance).unwrap()).is_err());
    assert!(store.blocks.lock().unwrap().is_empty());
}

#[test]
fn type_argument_merging_preserves_distinct_bound_variables_and_staged_instantiation() {
    let store = Store::default();
    let outer = Var::new("x", ty("A")).unwrap();
    let inner = Var::new("x", ty("B")).unwrap();
    let body = Thm::refl(&outer.term(), None)
        .unwrap()
        .forall_intro(inner)
        .unwrap()
        .forall_intro(outer)
        .unwrap();
    let predicate = Tm::lambda(Var::new("r", ty("A")).unwrap(), body.seq().rhs.clone());
    let witness = Var::new("w", ty("A")).unwrap().term();
    let definition = new_basic_type_definition(
        &store,
        "CaptureCopy",
        &witness_from_body(&predicate, &witness, &body),
    )
    .unwrap();
    let merged = BTreeMap::from([("A".into(), Ty::nat()), ("B".into(), Ty::nat())]);
    let direct = definition.rep_abs.instantiate_types(&merged).unwrap();
    let staged = definition
        .rep_abs
        .instantiate_types(&BTreeMap::from([
            ("A".into(), ty("X")),
            ("B".into(), ty("Y")),
        ]))
        .unwrap()
        .instantiate_types(&BTreeMap::from([
            ("X".into(), Ty::nat()),
            ("Y".into(), Ty::nat()),
        ]))
        .unwrap();
    assert_eq!(direct, staged);
    assert_eq!(direct.seq().value(), staged.seq().value());
    let TmKind::Forall { body: law, .. } = direct.seq().rhs.kind() else {
        panic!()
    };
    let TmKind::Eq(equations) = law.kind() else {
        panic!()
    };
    let TmKind::App(predicate, _) = equations[0].kind() else {
        panic!()
    };
    let TmKind::Lambda { body, .. } = predicate.kind() else {
        panic!()
    };
    let TmKind::Forall { var: outer, body } = body.kind() else {
        panic!()
    };
    let TmKind::Forall { var: inner, body } = body.kind() else {
        panic!()
    };
    assert_ne!(outer, inner);
    assert_eq!(body, &Tm::eq(vec![outer.term(), outer.term()]).unwrap());
    assert!(direct.seq().rhs.free_vars().is_empty());
    assert_eq!(
        Tm::decode(&store, &direct.seq().rhs.value())
            .unwrap()
            .value(),
        direct.seq().rhs.value()
    );
}

#[test]
fn fresh_cas_declarations_reload_syntax_without_recreating_the_laws() {
    let store = Store::default();
    let predicate = true_predicate(ty("A"));
    let witness = Var::new("w", ty("A")).unwrap().term();
    let definition =
        new_basic_type_definition(&store, "Copy", &true_witness(&predicate, &witness)).unwrap();
    let fresh = Store {
        blocks: Mutex::new(store.blocks.lock().unwrap().clone()),
        ..Store::default()
    };
    let abs = Tm::decode(&fresh, &definition.abs.value()).unwrap();
    let rep = Tm::decode(&fresh, &definition.rep.value()).unwrap();
    assert_eq!(abs, definition.abs);
    assert_eq!(rep, definition.rep);
    assert!(matches!(abs.kind(), TmKind::Scheme { body: None, .. }));
    assert!(Tm::constant(&fresh, definition.cid).is_err());
    assert!(Tm::scheme(&fresh, definition.cid, vec![Ty::nat()]).is_err());
    let TmKind::Scheme { cid, .. } = abs.kind() else {
        panic!()
    };
    assert!(Tm::scheme(&fresh, *cid, vec![]).is_err());
    assert!(Tm::scheme(&fresh, *cid, vec![Ty::nat(), Ty::bool()]).is_err());
    let opaque = Ty::application(definition.operator, vec![]).unwrap();
    assert_ne!(opaque, definition.ty);
    assert!(
        Tm::app(
            definition.rep,
            Var::new("wrong_instance", opaque).unwrap().term()
        )
        .is_err()
    );
}

#[test]
fn hostile_cas_cannot_substitute_foreign_definition_facts() {
    let predicate = true_predicate(Ty::nat());
    let proof = true_witness(&predicate, &Tm::nat(0u8));
    for store in [
        Store {
            corrupt_reads: true,
            ..Store::default()
        },
        Store {
            wrong_put_key: true,
            ..Store::default()
        },
    ] {
        assert!(new_basic_type_definition(&store, "Copy", &proof).is_err());
    }
}

#[test]
fn general_typedef_does_not_relax_the_old_strict_monomorphic_subtype_rule() {
    let store = Store::default();
    let predicate = true_predicate(ty("A"));
    let witness = Var::new("free", ty("A")).unwrap().term();
    let proof = true_witness(&predicate, &witness);
    assert!(define_subtype(&store, &predicate, &witness, &proof).is_err());
    assert!(new_basic_type_definition(&store, "Copy", &proof).is_ok());
    let predicate = true_predicate(Ty::nat());
    let witness = Var::new("free", Ty::nat()).unwrap().term();
    let proof = true_witness(&predicate, &witness);
    assert!(define_subtype(&store, &predicate, &witness, &proof).is_err());
    assert!(new_basic_type_definition(&store, "NatCopy", &proof).is_ok());
}

#[test]
fn fixed_polymorphic_predicates_are_rejected_before_writing_but_uniform_forms_work() {
    let store = Store::default();
    let predicate = true_predicate(ty("A"));
    let witness = Var::new("w", ty("A")).unwrap().term();
    let old_definition = define(&store, &predicate).unwrap();
    let inline_proof = true_witness(&predicate, &witness);
    let application_eq = old_definition
        .equation
        .app_cong(&Thm::refl(&witness, None).unwrap())
        .unwrap();
    let old_proof = application_eq.symm().unwrap().eq_mp(&inline_proof).unwrap();
    let before = store.blocks.lock().unwrap().len();
    assert!(new_basic_type_definition(&store, "OldFixed", &old_proof).is_err());
    assert_eq!(store.blocks.lock().unwrap().len(), before);

    let cid = intern(
        &store,
        &Tm::scheme_definition(&[Symbol::from("A")], &predicate).unwrap(),
    )
    .unwrap();
    let scheme = Tm::scheme(&store, cid, vec![ty("A")]).unwrap();
    let scheme_eq = Thm::delta(&scheme, None)
        .unwrap()
        .app_cong(&Thm::refl(&witness, None).unwrap())
        .unwrap();
    let scheme_proof = scheme_eq.symm().unwrap().eq_mp(&inline_proof).unwrap();
    for (name, proof) in [("Inline", inline_proof), ("Scheme", scheme_proof)] {
        let definition = new_basic_type_definition(&store, name, &proof).unwrap();
        let instance = BTreeMap::from([("A".into(), Ty::list(Ty::bool()))]);
        assert!(definition.abs_rep.instantiate_types(&instance).is_ok());
        assert!(definition.rep_abs.instantiate_types(&instance).is_ok());
    }
}

#[test]
fn compatibility_constants_are_checked_inside_all_predicate_term_children() {
    let store = Store::default();
    let a = Var::new("a", ty("A")).unwrap();
    let legacy = define(&store, &Tm::lambda(a.clone(), a.term()))
        .unwrap()
        .constant;
    let poly_type = legacy.ty().clone();
    let equality = Tm::eq(vec![legacy.clone(), legacy.clone()]).unwrap();
    let n = Var::new("n", Ty::nat()).unwrap();
    let accumulator = Var::new("acc", poly_type.clone()).unwrap();
    let unused = Var::new("unused", poly_type.clone()).unwrap();
    let hidden_natural = Tm::app(Tm::lambda(unused, Tm::nat(0u8)), legacy.clone()).unwrap();
    let scheme_cid = intern(
        &store,
        &Tm::scheme_definition(&[Symbol::from("A")], &legacy).unwrap(),
    )
    .unwrap();
    let cases = [
        Tm::scheme(&store, scheme_cid, vec![ty("A")]).unwrap(),
        Tm::lambda(n.clone(), legacy.clone()),
        Tm::forall(n.clone(), equality.clone()).unwrap(),
        Tm::select(Var::new("v", Ty::bool()).unwrap(), equality.clone()).unwrap(),
        Tm::app(legacy.clone(), Tm::select(a, Tm::bool(true)).unwrap()).unwrap(),
        Tm::all(vec![equality.clone()]).unwrap(),
        equality,
        Tm::list(poly_type.clone(), vec![legacy.clone()]).unwrap(),
        Tm::cons(legacy.clone(), Tm::list(poly_type.clone(), vec![]).unwrap()).unwrap(),
        Tm::packed_bytes(
            Tm::lambda(n.clone(), legacy.clone()),
            Bytes::from_static(b"\0"),
        )
        .unwrap(),
        Tm::natrec(
            legacy.clone(),
            Tm::lambda(n, Tm::lambda(accumulator.clone(), accumulator.term())),
            Tm::nat(0u8),
        )
        .unwrap(),
        Tm::if_then_else(Tm::bool(true), legacy.clone(), legacy).unwrap(),
        Tm::succ(hidden_natural).unwrap(),
    ];
    let before = store.blocks.lock().unwrap().len();
    for term in cases {
        let body = Thm::refl(&term, None).unwrap();
        let predicate = Tm::lambda(Var::new("r", Ty::nat()).unwrap(), body.seq().rhs.clone());
        let proof = witness_from_body(&predicate, &Tm::nat(0u8), &body);
        assert!(new_basic_type_definition(&store, "HiddenFixed", &proof).is_err());
        assert_eq!(store.blocks.lock().unwrap().len(), before);
    }
}

#[test]
fn a_proper_monomorphic_legacy_predicate_is_still_legal() {
    let store = Store::default();
    let r = Var::new("r", Ty::nat()).unwrap();
    let predicate = Tm::lambda(r.clone(), Tm::eq(vec![r.term(), Tm::nat(0u8)]).unwrap());
    let zero = Tm::nat(0u8);
    let body = Thm::refl(&zero, None).unwrap();
    let inline_proof = witness_from_body(&predicate, &zero, &body);
    let old_definition = define(&store, &predicate).unwrap();
    let application_eq = old_definition
        .equation
        .app_cong(&Thm::refl(&zero, None).unwrap())
        .unwrap();
    let proof = application_eq.symm().unwrap().eq_mp(&inline_proof).unwrap();
    let definition = new_basic_type_definition(&store, "ZeroCopy", &proof).unwrap();
    assert!(definition.parameters.is_empty());
    assert_eq!(definition.operator.arity(), 0);
    assert_exact_laws(&definition, Ty::nat());
}

#[test]
fn legacy_polymorphic_compatibility_symbols_in_the_witness_only_are_harmless() {
    let store = Store::default();
    let source = Ty::function(ty("A"), ty("B"));
    let z = Var::new("z", ty("C")).unwrap();
    let body = Thm::refl(&z.term(), None).unwrap().forall_intro(z).unwrap();
    let predicate = Tm::lambda(
        Var::new("r", source.clone()).unwrap(),
        body.seq().rhs.clone(),
    );
    let declaration = Value::Map(BTreeMap::from([
        ("$type".into(), Value::String("vc.cov.def#decl".into())),
        ("name".into(), Value::String("legacyWitnessD".into())),
        ("params".into(), Value::Integer(0)),
        ("ty".into(), ty("D").value()),
    ]));
    let cid = intern(&store, &declaration).unwrap();
    let legacy_d = Tm::constant(&store, cid).unwrap();
    let e = Var::new("e", ty("D")).unwrap();
    let f = Var::new("f", source.clone()).unwrap().term();
    let witness = Tm::app(Tm::lambda(e, f), legacy_d).unwrap();
    let proof = witness_from_body(&predicate, &witness, &body);
    let definition = new_basic_type_definition(&store, "WitnessFixedOnly", &proof).unwrap();
    assert_eq!(definition.parameters, ["A", "B", "C"].map(Symbol::from));
    assert_exact_laws(&definition, source);
    let merged = ["A", "B", "C"]
        .map(|parameter| (parameter.to_owned(), Ty::nat()))
        .into_iter()
        .collect();
    assert!(definition.abs_rep.instantiate_types(&merged).is_ok());
    assert!(definition.rep_abs.instantiate_types(&merged).is_ok());
}
