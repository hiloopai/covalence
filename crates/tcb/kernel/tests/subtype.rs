use std::{collections::BTreeMap, sync::Mutex};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Codec, HashFn};
use covalence_lib_data::Bytes;
use covalence_tcb_kernel::{Cid, Thm, Tm, TmKind, Ty, Value, Var, define, define_subtype};

#[derive(Default)]
struct Store {
    blocks: Mutex<BTreeMap<Cid, Bytes>>,
    corrupt_reads: bool,
}

impl Get for Store {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Ok(self.blocks.lock().unwrap().get(cid).cloned().map(|bytes| {
            if self.corrupt_reads {
                Bytes::from_static(b"forged content")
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
        Ok(cid)
    }
}
impl AsyncPut for Store {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for Store {}

fn predicate(ty: Ty, value: bool) -> Tm {
    Tm::lambda(Var::new("n", ty).unwrap(), Tm::bool(value))
}

fn true_witness(predicate: &Tm, witness: &Tm, lhs: Option<&Tm>) -> Thm {
    Thm::beta(&Tm::app(predicate.clone(), witness.clone()).unwrap(), lhs)
        .unwrap()
        .symm()
        .unwrap()
        .eq_mp(&Thm::truth(lhs).unwrap())
        .unwrap()
}

#[test]
fn closed_nonemptiness_produces_the_two_exact_conservative_laws() {
    let store = Store::default();
    let predicate = predicate(Ty::nat(), true);
    let witness = Tm::nat(0u8);
    let proof = true_witness(&predicate, &witness, None);
    let definition = define_subtype(&store, &predicate, &witness, &proof).unwrap();
    assert_eq!(definition.ty, Ty::constant(definition.cid).unwrap());
    assert_eq!(
        definition.abs.ty(),
        &Ty::function(Ty::nat(), definition.ty.clone())
    );
    assert_eq!(
        definition.rep.ty(),
        &Ty::function(definition.ty.clone(), Ty::nat())
    );

    let x = Var::new("x", definition.ty.clone()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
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
            Tm::app(predicate, y.term()).unwrap(),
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
    assert!(Thm::delta(&definition.abs, None).is_err());
    assert!(Thm::delta(&definition.rep, None).is_err());
}

#[test]
fn false_and_assumption_bearing_witnesses_cannot_define_a_subtype() {
    let store = Store::default();
    let false_predicate = predicate(Ty::nat(), false);
    let witness = Tm::nat(0u8);
    let instance = Tm::app(false_predicate.clone(), witness.clone()).unwrap();
    let asserted = Thm::id(instance).unwrap();
    assert!(define_subtype(&store, &false_predicate, &witness, &asserted).is_err());
    assert!(
        define_subtype(
            &store,
            &false_predicate,
            &witness,
            &Thm::truth(None).unwrap()
        )
        .is_err()
    );
    let true_predicate = predicate(Ty::nat(), true);
    let assumed = true_witness(&true_predicate, &witness, Some(&Tm::bool(true)));
    assert!(define_subtype(&store, &true_predicate, &witness, &assumed).is_err());
    assert!(store.blocks.lock().unwrap().is_empty());
}

#[test]
fn witness_is_exact_closed_correctly_typed_and_monomorphic() {
    let store = Store::default();
    let predicate = predicate(Ty::nat(), true);
    let zero = Tm::nat(0u8);
    let zero_proof = true_witness(&predicate, &zero, None);
    assert!(define_subtype(&store, &predicate, &Tm::nat(1u8), &zero_proof).is_err());
    assert!(define_subtype(&store, &predicate, &Tm::bool(true), &zero_proof).is_err());
    let free = Var::new("z", Ty::nat()).unwrap().term();
    let open_witness_proof = true_witness(&predicate, &free, None);
    assert!(define_subtype(&store, &predicate, &free, &open_witness_proof).is_err());
    let free_function = Var::new("P", Ty::function(Ty::nat(), Ty::bool()))
        .unwrap()
        .term();
    assert!(define_subtype(&store, &free_function, &zero, &zero_proof).is_err());

    let alpha = Ty::variable("a").unwrap();
    let poly_predicate = super_predicate(alpha.clone(), true);
    let selected = Tm::select(Var::new("x", alpha).unwrap(), Tm::bool(true)).unwrap();
    let poly_proof = true_witness(&poly_predicate, &selected, None);
    assert!(define_subtype(&store, &poly_predicate, &selected, &poly_proof).is_err());
    assert!(store.blocks.lock().unwrap().is_empty());
}

// Avoid shadowing the predicate helper in the test's binding scope.
fn super_predicate(ty: Ty, value: bool) -> Tm {
    predicate(ty, value)
}

#[test]
fn descriptor_identity_is_acyclic_proof_independent_and_reloads_only_syntax() {
    let store = Store::default();
    let predicate = predicate(Ty::nat(), true);
    let witness = Tm::nat(7u8);
    let proof = true_witness(&predicate, &witness, None);
    let alternate = Thm::refl(&proof.seq().rhs, None)
        .unwrap()
        .eq_mp(&proof)
        .unwrap();
    let first = define_subtype(&store, &predicate, &witness, &proof).unwrap();
    let second = define_subtype(&store, &predicate, &witness, &alternate).unwrap();
    assert_eq!(first.cid, second.cid);
    assert_eq!(first.abs_rep, second.abs_rep);
    assert_eq!(first.rep_abs, second.rep_abs);
    let (_, descriptor) = covalence_tcb_kernel::read(&store, first.cid).unwrap();
    let Value::Map(fields) = descriptor else {
        panic!()
    };
    assert_eq!(fields["$type"], Value::String("vc.cov.def#subtype".into()));
    assert_eq!(fields["source"], Ty::nat().value());
    assert_eq!(fields["predicate"], predicate.value());
    assert_eq!(fields["witness"], witness.value());
    assert_eq!(fields.len(), 4);

    let fresh = Store {
        blocks: Mutex::new(store.blocks.lock().unwrap().clone()),
        corrupt_reads: false,
    };
    let abs = Tm::decode(&fresh, &first.abs.value()).unwrap();
    let rep = Tm::decode(&fresh, &first.rep.value()).unwrap();
    assert_eq!(abs, first.abs);
    assert_eq!(rep, first.rep);
    let reopened = define_subtype(&fresh, &predicate, &witness, &proof).unwrap();
    assert_eq!(reopened.abs_rep, first.abs_rep);
    assert_eq!(reopened.rep_abs, first.rep_abs);
    assert!(matches!(abs.kind(), TmKind::Const { body: None, .. }));
}

#[test]
fn hostile_cas_cannot_substitute_unauthenticated_abs_rep_declarations() {
    let store = Store {
        corrupt_reads: true,
        ..Store::default()
    };
    let predicate = predicate(Ty::bool(), true);
    let witness = Tm::bool(false);
    let proof = true_witness(&predicate, &witness, None);
    assert!(define_subtype(&store, &predicate, &witness, &proof).is_err());
}

#[test]
fn hidden_type_variables_cannot_change_a_fixed_subtypes_characteristic_law() {
    let store = Store::default();
    let alpha = Ty::variable("a").unwrap();
    let x = Var::new("x", alpha.clone()).unwrap();
    let n = Var::new("n", Ty::nat()).unwrap();
    let body = Tm::forall(x.clone(), Tm::bool(true)).unwrap();
    let schematic_predicate = Tm::lambda(n, body);
    let zero = Tm::nat(0u8);
    let universal = Thm::truth(None).unwrap().forall_intro(x.clone()).unwrap();
    let direct_proof = Thm::beta(
        &Tm::app(schematic_predicate.clone(), zero.clone()).unwrap(),
        None,
    )
    .unwrap()
    .symm()
    .unwrap()
    .eq_mp(&universal)
    .unwrap();
    assert_eq!(
        schematic_predicate.ty(),
        &Ty::function(Ty::nat(), Ty::bool())
    );
    assert!(define_subtype(&store, &schematic_predicate, &zero, &direct_proof).is_err());

    // The checked definition boundary prevents hiding that type parameter
    // inside a monomorphic-result constant in the first place.
    assert!(define(&store, &schematic_predicate).is_err());
    assert!(store.blocks.lock().unwrap().is_empty());

    // A witness can likewise have type Nat while carrying an internal type
    // variable. Closed term substitution establishes its predicate instance,
    // but does not make its full syntax monomorphic.
    let hidden_witness = Tm::app(
        Tm::lambda(x.clone(), zero),
        Tm::select(x, Tm::bool(true)).unwrap(),
    )
    .unwrap();
    let fixed_predicate = predicate(Ty::nat(), true);
    let direct_proof = true_witness(&fixed_predicate, &hidden_witness, None);
    assert!(define_subtype(&store, &fixed_predicate, &hidden_witness, &direct_proof).is_err());
    assert!(define(&store, &hidden_witness).is_err());
    assert!(store.blocks.lock().unwrap().is_empty());

    // A schematic constant is permitted when its type parameters occur in its
    // result type. Both creation and loading preserve that result type, while
    // its use still cannot supply a monomorphic subtype witness.
    let a = Var::new("a", alpha).unwrap();
    let identity = Tm::lambda(a.clone(), a.term());
    let defined = define(&store, &identity).unwrap();
    assert_eq!(defined.constant.ty(), identity.ty());
    let wrapper = define(&store, &defined.constant).unwrap();
    let selected = Tm::select(a.clone(), Tm::bool(true)).unwrap();
    let hidden_witness = Tm::app(
        Tm::lambda(a, Tm::nat(0u8)),
        Tm::app(wrapper.constant, selected).unwrap(),
    )
    .unwrap();
    let checked = true_witness(&fixed_predicate, &hidden_witness, None);
    assert!(define_subtype(&store, &fixed_predicate, &hidden_witness, &checked).is_err());
}
