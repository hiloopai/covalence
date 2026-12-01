use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicUsize, Ordering},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Op, Put, ready};
use covalence_lib_data::{Bytes, Symbol};
use covalence_tcb_kernel::{
    Cid, DecodeLimits, Error, ListOp, Thm, Tm, TmKind, Ty, TypeOp, Value, Var,
};

#[derive(Default)]
struct Store(BTreeMap<Cid, Bytes>, AtomicUsize);
impl Store {
    fn add(&mut self, value: &Value) -> Cid {
        let cid = value.cid().unwrap().into();
        self.0.insert(cid, value.encode().unwrap().into());
        cid
    }
}
impl Get for Store {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        self.1.fetch_add(1, Ordering::Relaxed);
        Ok(self.0.get(cid).cloned())
    }
}
impl AsyncGet for Store {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}
impl Put for Store {
    fn put(&self, _: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        Err(Op::Put.unsupported())
    }
}
impl AsyncPut for Store {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for Store {}

fn object(tag: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let mut values = BTreeMap::from([("$type".into(), Value::String(tag.into()))]);
    values.extend(fields.into_iter().map(|(name, value)| (name.into(), value)));
    Value::Map(values)
}

#[test]
fn opaque_type_operators_preserve_mismatches_without_reading_descriptors() {
    let store = Store::default();
    let missing: Cid = Value::String("unavailable operator".into())
        .cid()
        .unwrap()
        .into();
    let op = TypeOp::new(missing, 2).unwrap();
    let application = Ty::application(op.clone(), vec![Ty::nat(), Ty::bool()]).unwrap();
    assert_eq!(
        Ty::decode(&store, &application.value()).unwrap(),
        application
    );
    let short = Ty::application(op.clone(), vec![Ty::nat()]).unwrap();
    let long = Ty::application(op, vec![Ty::nat(), Ty::bool(), Ty::nat()]).unwrap();
    for ty in [&short, &long] {
        assert_eq!(Ty::decode(&store, &ty.value()).unwrap(), *ty);
        assert_ne!(*ty, application);
    }
    let other_arity = Ty::application(TypeOp::new(missing, 1).unwrap(), vec![Ty::nat()]).unwrap();
    assert_ne!(application, other_arity);
    assert_ne!(short, other_arity);
    assert_ne!(short, long);
    assert!(TypeOp::new(missing, 1025).is_err());
    for arity in [-1, 1, 3] {
        let forged = object(
            "vc.cov.ty#app",
            [
                ("op", Value::Link(missing.try_into().unwrap())),
                ("arity", Value::Integer(arity)),
                (
                    "args",
                    Value::List(vec![Ty::nat().value(), Ty::bool().value()]),
                ),
            ],
        );
        if arity < 0 {
            assert!(Ty::decode(&store, &forged).is_err());
        } else {
            let opaque = Ty::decode(&store, &forged).unwrap();
            assert_eq!(opaque.value(), forged);
            assert_ne!(opaque, application);
        }
    }
    assert!(Tm::constant(&store, missing).is_err());
}

#[test]
fn invalid_typedef_predicates_do_not_affect_opaque_conditional_reasoning() {
    let mut store = Store::default();
    let malformed = store.add(&object(
        "vc.cov.def#typedef",
        [
            ("name", Value::String("Broken".into())),
            ("params", Value::List(vec![])),
            ("predicate", Value::Integer(7)),
        ],
    ));
    let ill_typed = store.add(&object(
        "vc.cov.def#typedef",
        [
            ("name", Value::String("NotBoolean".into())),
            ("params", Value::List(vec![])),
            (
                "predicate",
                Tm::lambda(Var::new("n", Ty::nat()).unwrap(), Tm::nat(0u8)).value(),
            ),
        ],
    ));
    let missing = Value::String("missing typedef".into())
        .cid()
        .unwrap()
        .into();
    for cid in [malformed, ill_typed, missing] {
        let a = Ty::variable("A").unwrap();
        let opaque = Ty::application(TypeOp::new(cid, 3).unwrap(), vec![a]).unwrap();
        let decoded = Ty::decode(&store, &opaque.value()).unwrap();
        assert_eq!(decoded, opaque);
        let x = Var::new("x", opaque.clone()).unwrap();
        let t = Var::new("t", opaque).unwrap();
        let p = Var::new("P", Ty::function(t.ty().clone(), Ty::bool())).unwrap();
        let assumption = Tm::forall(x.clone(), Tm::app(p.term(), x.term()).unwrap()).unwrap();
        let checked = Thm::id(assumption.clone())
            .unwrap()
            .forall_elim(&t.term())
            .unwrap();
        assert_eq!(checked.seq().lhs, assumption);
        assert_eq!(checked.seq().rhs, Tm::app(p.term(), t.term()).unwrap());
        assert_ne!(checked.seq().lhs, Tm::truth());
        let instantiated = checked
            .instantiate_types(&BTreeMap::from([("A".into(), Ty::bool())]))
            .unwrap();
        assert_ne!(instantiated.seq().lhs, Tm::truth());
        let reflexivity = Thm::refl(&t.term(), None).unwrap().symm().unwrap();
        assert_eq!(reflexivity.seq().lhs, Tm::truth());
        assert_eq!(
            store.1.load(Ordering::Relaxed),
            0,
            "ordinary inference must never read the descriptor"
        );
    }
}

#[test]
fn primitive_list_descriptor_identity_and_arity_are_pinned() {
    let cid = TypeOp::list_descriptor().cid().unwrap();
    assert_eq!(TypeOp::list().cid(), cid.into());
    assert_eq!(TypeOp::list().arity(), 1);
    for (arity, arguments) in [(0, vec![]), (2, vec![Ty::bool(), Ty::bool()])] {
        let opaque = Ty::application(TypeOp::new(cid.into(), arity).unwrap(), arguments).unwrap();
        assert!(opaque.list_element().is_none());
    }
    for arguments in [vec![], vec![Ty::bool(), Ty::bool()]] {
        let opaque = Ty::application(TypeOp::list(), arguments).unwrap();
        assert!(opaque.list_element().is_none());
        let tail = Var::new("tail", opaque).unwrap().term();
        assert!(Tm::cons(Tm::bool(true), tail).is_err());
    }
}

#[test]
fn homogeneous_literals_and_independent_fold_accumulators_round_trip() {
    let store = Store::default();
    let empty = Tm::list(Ty::nat(), vec![]).unwrap();
    let literal = Tm::list(Ty::nat(), vec![Tm::nat(0u8), Tm::nat(255u8)]).unwrap();
    let cons = Tm::cons(Tm::nat(1u8), literal.clone()).unwrap();
    for term in [empty, literal, cons] {
        assert_eq!(term.ty(), &Ty::list(Ty::nat()));
        assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
    }
    assert!(Tm::list(Ty::nat(), vec![Tm::bool(false)]).is_err());
    assert!(Tm::cons(Tm::nat(0u8), Tm::list(Ty::bool(), vec![]).unwrap()).is_err());
    assert!(Tm::cons(Tm::nat(0u8), Tm::nat(0u8)).is_err());
    for op in [ListOp::Len, ListOp::At, ListOp::Cat, ListOp::Flatten] {
        let term = Tm::list_op(op, Ty::nat(), None).unwrap();
        assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
        assert!(Tm::list_op(op, Ty::nat(), Some(Ty::bool())).is_err());
    }
    for op in [ListOp::Foldl, ListOp::Foldr] {
        assert!(Tm::list_op(op, Ty::nat(), None).is_err());
        let term = Tm::list_op(op, Ty::nat(), Some(Ty::bool())).unwrap();
        let step = if op == ListOp::Foldl {
            Ty::function(Ty::bool(), Ty::function(Ty::nat(), Ty::bool()))
        } else {
            Ty::function(Ty::nat(), Ty::function(Ty::bool(), Ty::bool()))
        };
        assert_eq!(
            term.ty(),
            &Ty::function(
                step,
                Ty::function(Ty::bool(), Ty::function(Ty::list(Ty::nat()), Ty::bool()))
            )
        );
        assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
    }
    let malformed = object(
        "vc.cov.tm#list",
        [
            ("element", Ty::nat().value()),
            ("items", Value::List(vec![Tm::bool(true).value()])),
        ],
    );
    assert!(Tm::decode(&store, &malformed).is_err());
}

#[test]
fn list_walkers_preserve_capture_safety_when_types_merge() {
    let a = Ty::variable("a").unwrap();
    let b = Ty::variable("b").unwrap();
    let bound = Var::new("x", Ty::list(a)).unwrap();
    let free = Var::new("x", Ty::list(b)).unwrap();
    let term = Tm::lambda(
        bound.clone(),
        Tm::list(free.ty().clone(), vec![free.term()]).unwrap(),
    );
    let instantiated = term
        .instantiate_types(&BTreeMap::from([
            ("a".into(), Ty::nat()),
            ("b".into(), Ty::nat()),
        ]))
        .unwrap();
    let free = Var::new("x", Ty::list(Ty::nat())).unwrap();
    let TmKind::Lambda { var, body } = instantiated.kind() else {
        panic!()
    };
    assert_ne!(var, &free);
    assert_eq!(
        body,
        &Tm::list(free.ty().clone(), vec![free.term()]).unwrap()
    );
    assert_eq!(instantiated.free_vars(), BTreeSet::from([free]));

    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let literal = Tm::list(Ty::nat(), vec![x.term(), y.term()]).unwrap();
    let abstraction = Tm::lambda(x.clone(), literal);
    let changed = abstraction.substitute(&y, &x.term()).unwrap();
    let TmKind::Lambda { var, body } = changed.kind() else {
        panic!()
    };
    assert_ne!(var, &x);
    assert_eq!(
        body,
        &Tm::list(Ty::nat(), vec![var.term(), x.term()]).unwrap()
    );
    assert_eq!(changed.free_vars(), BTreeSet::from([x]));
}

#[test]
fn explicit_schemes_bind_exact_hidden_parameters_and_replay_instances() {
    let mut store = Store::default();
    let a = Ty::variable("a").unwrap();
    let x = Var::new("x", a.clone()).unwrap();
    let body = Tm::lambda(x.clone(), x.term());
    let params = vec![Symbol::from("a")];
    let cid = store.add(&Tm::scheme_definition(&params, &body).unwrap());
    let nat = Tm::scheme(&store, cid, vec![Ty::nat()]).unwrap();
    let boolean = Tm::scheme(&store, cid, vec![Ty::bool()]).unwrap();
    assert_ne!(nat, boolean);
    assert_eq!(nat.ty(), &Ty::function(Ty::nat(), Ty::nat()));
    for term in [nat, boolean] {
        assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
    }
    assert!(Tm::scheme(&store, cid, vec![]).is_err());
    assert!(Tm::scheme(&store, cid, vec![Ty::nat(), Ty::bool()]).is_err());
    assert!(Tm::constant(&store, cid).is_err());
    let generic = Tm::scheme(&store, cid, vec![a]).unwrap();
    let changed = generic
        .instantiate_types(&BTreeMap::from([("a".into(), Ty::nat())]))
        .unwrap();
    assert_eq!(changed, Tm::scheme(&store, cid, vec![Ty::nat()]).unwrap());
    assert_eq!(Tm::decode(&store, &changed.value()).unwrap(), changed);

    // Explicit parameters may occur internally even when the result is Bool.
    // Their arguments remain part of term identity and cannot disappear into a
    // legacy monomorphic definition or a fixed subtype descriptor.
    let hidden = Tm::forall(x, Tm::bool(true)).unwrap();
    let hidden_cid = store.add(&Tm::scheme_definition(&params, &hidden).unwrap());
    let hidden_nat = Tm::scheme(&store, hidden_cid, vec![Ty::nat()]).unwrap();
    assert_eq!(hidden_nat.ty(), &Ty::bool());
    let hidden_generic = Tm::scheme(&store, hidden_cid, vec![Ty::variable("a").unwrap()]).unwrap();
    let wrapper = store.add(&object(
        "vc.cov.def#term",
        [("body", hidden_generic.value())],
    ));
    assert!(Tm::constant(&store, wrapper).is_err());
    assert!(Tm::scheme_definition(&[], &hidden).is_err());
    assert!(Tm::scheme_definition(&[Symbol::from("a"), Symbol::from("b")], &hidden).is_err());
    assert!(Tm::scheme_definition(&[Symbol::from("a"), Symbol::from("a")], &hidden).is_err());
    assert!(Tm::scheme_definition(&[Symbol::from("")], &hidden).is_err());
    let free = Var::new("free", Ty::nat()).unwrap().term();
    assert!(Tm::scheme_definition(&[], &free).is_err());

    let forged = store.add(&object(
        "vc.cov.def#schemeTerm",
        [("params", Value::List(vec![])), ("body", hidden.value())],
    ));
    assert!(Tm::scheme(&store, forged, vec![]).is_err());
    let duplicate = store.add(&object(
        "vc.cov.def#schemeTerm",
        [
            (
                "params",
                Value::List(vec![Value::String("a".into()), Value::String("a".into())]),
            ),
            ("body", hidden.value()),
        ],
    ));
    assert!(Tm::scheme(&store, duplicate, vec![Ty::nat(), Ty::bool()]).is_err());
}

#[test]
fn scheme_authentication_annotations_and_transitive_parameters_are_checked() {
    let mut store = Store::default();
    let a = Ty::variable("a").unwrap();
    let decl = Tm::scheme_declaration("opaque", &[Symbol::from("a")], &a).unwrap();
    let cid = store.add(&decl);
    let instance = Tm::scheme(&store, cid, vec![Ty::nat()]).unwrap();
    let wrong = object(
        "vc.cov.tm#const",
        [
            ("def", Value::Link(cid.try_into().unwrap())),
            ("tys", Value::List(vec![Ty::nat().value()])),
            ("ty", Ty::bool().value()),
        ],
    );
    assert!(Tm::decode(&store, &wrong).is_err());
    assert_eq!(Tm::decode(&store, &instance.value()).unwrap(), instance);
    assert!(Tm::scheme(&Store::default(), cid, vec![Ty::nat()]).is_err());
    let original = store.0.get(&cid).unwrap().clone();
    store
        .0
        .insert(cid, Value::Bool(false).encode().unwrap().into());
    assert!(Tm::scheme(&store, cid, vec![Ty::nat()]).is_err());
    store.0.insert(cid, original);
    let generic = Tm::scheme(&store, cid, vec![a]).unwrap();
    assert!(Tm::scheme_definition(&[], &generic).is_err());
    assert!(Tm::scheme_definition(&[Symbol::from("a")], &generic).is_ok());
    assert!(matches!(
        Tm::scheme_with_limits(
            &store,
            cid,
            vec![Ty::nat()],
            DecodeLimits {
                max_nodes: 1,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
}

#[test]
fn packed_octets_have_a_checked_interpretation_and_stay_compact() {
    let store = Store::default();
    let x = Var::new("n", Ty::nat()).unwrap();
    let identity = Tm::lambda(x.clone(), x.term());
    for bytes in [vec![], vec![0, 255], vec![37; 65_536]] {
        let term = Tm::packed_bytes(identity.clone(), bytes.clone().into()).unwrap();
        assert_eq!(term.ty(), &Ty::list(Ty::nat()));
        assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
        let TmKind::Bytes { value, .. } = term.kind() else {
            panic!()
        };
        assert_eq!(value.as_ref(), bytes.as_slice());
        assert!(term.value().to_json().unwrap().contains("$bytes"));
    }
    assert!(Tm::packed_bytes(Tm::nat(0u8), Bytes::default()).is_err());
    let b = Var::new("b", Ty::bool()).unwrap();
    assert!(Tm::packed_bytes(Tm::lambda(b.clone(), b.term()), Bytes::default()).is_err());
    let open = Tm::lambda(x, Var::new("free", Ty::nat()).unwrap().term());
    assert!(Tm::packed_bytes(open, Bytes::default()).is_err());
}

#[test]
fn scheme_substitution_renames_colliding_nested_binders_and_retains_arguments() {
    let mut store = Store::default();
    let outer = Var::new("x", Ty::variable("a").unwrap()).unwrap();
    let inner = Var::new("x", Ty::variable("b").unwrap()).unwrap();
    let body = Tm::lambda(outer.clone(), Tm::lambda(inner, outer.term()));
    let cid =
        store.add(&Tm::scheme_definition(&[Symbol::from("a"), Symbol::from("b")], &body).unwrap());
    let term = Tm::scheme(&store, cid, vec![Ty::bool(), Ty::bool()]).unwrap();
    let TmKind::Scheme {
        body: Some(body),
        arguments,
        ..
    } = term.kind()
    else {
        panic!()
    };
    assert_eq!(arguments, &vec![Ty::bool(), Ty::bool()]);
    let TmKind::Lambda { var: outer, body } = body.kind() else {
        panic!()
    };
    let TmKind::Lambda { var: inner, body } = body.kind() else {
        panic!()
    };
    assert_ne!(outer, inner);
    assert_eq!(body, &outer.term());
    assert!(term.free_vars().is_empty());
    assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
}

#[test]
fn compact_literal_decode_limits_bound_buffers_nodes_and_nested_types() {
    let store = Store::default();
    let n = Var::new("n", Ty::nat()).unwrap();
    let packed = Tm::packed_bytes(Tm::lambda(n.clone(), n.term()), vec![7; 100].into()).unwrap();
    assert!(matches!(
        Tm::decode_with_limits(
            &store,
            &packed.value(),
            DecodeLimits {
                max_block_bytes: 99,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
    let list = Tm::list(Ty::nat(), vec![Tm::nat(0u8); 100]).unwrap();
    assert!(matches!(
        Tm::decode_with_limits(
            &store,
            &list.value(),
            DecodeLimits {
                max_nodes: 101,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
    assert!(
        Tm::decode_with_limits(
            &store,
            &list.value(),
            DecodeLimits {
                max_nodes: 102,
                ..DecodeLimits::default()
            }
        )
        .is_ok()
    );
    let nested = Ty::list(Ty::list(Ty::list(Ty::nat())));
    assert!(matches!(
        Ty::decode_with_limits(
            &store,
            &nested.value(),
            DecodeLimits {
                max_depth: 3,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
    assert!(
        Ty::decode_with_limits(
            &store,
            &nested.value(),
            DecodeLimits {
                max_depth: 4,
                ..DecodeLimits::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn repeated_scheme_instantiation_has_the_same_body_bytes_as_fresh_loading() {
    let mut store = Store::default();
    let vars = ["a", "b", "c"].map(|name| Var::new("x", Ty::variable(name).unwrap()).unwrap());
    let body = Tm::lambda(
        vars[0].clone(),
        Tm::lambda(vars[1].clone(), Tm::lambda(vars[2].clone(), vars[1].term())),
    );
    let params = ["a", "b", "c"].map(Symbol::from);
    let cid = store.add(&Tm::scheme_definition(&params, &body).unwrap());
    // First merge only b/c; then merge a with them. Instantiating a cached body
    // would retain old fresh names and choose a different spelling order.
    let partial = Tm::scheme(
        &store,
        cid,
        vec![
            Ty::variable("v").unwrap(),
            Ty::variable("u").unwrap(),
            Ty::variable("u").unwrap(),
        ],
    )
    .unwrap();
    let final_instance = partial
        .instantiate_types(&BTreeMap::from([
            ("u".into(), Ty::nat()),
            ("v".into(), Ty::nat()),
        ]))
        .unwrap();
    let fresh = Tm::scheme(&store, cid, vec![Ty::nat(), Ty::nat(), Ty::nat()]).unwrap();
    assert_eq!(final_instance.value(), fresh.value());
    let TmKind::Scheme {
        body: Some(first), ..
    } = final_instance.kind()
    else {
        panic!()
    };
    let TmKind::Scheme {
        body: Some(second), ..
    } = fresh.kind()
    else {
        panic!()
    };
    assert_eq!(first, second);
    assert_eq!(first.value(), second.value());
    assert_eq!(first.value().cid().unwrap(), second.value().cid().unwrap());
    let native = Thm::delta(&final_instance, None).unwrap();
    let replayed = Thm::delta(&Tm::decode(&store, &final_instance.value()).unwrap(), None).unwrap();
    assert_eq!(native.seq().lhs, Tm::truth());
    assert_eq!(native.seq().value(), replayed.seq().value());
    assert_eq!(
        native.seq().value().cid().unwrap(),
        replayed.seq().value().cid().unwrap()
    );
}

#[test]
fn zero_parameter_scheme_instances_round_trip_without_becoming_legacy_constants() {
    let mut store = Store::default();
    let body = Tm::nat(23u8);
    let cid = store.add(&Tm::scheme_definition(&[], &body).unwrap());
    let term = Tm::scheme(&store, cid, vec![]).unwrap();
    assert_eq!(term.ty(), &Ty::nat());
    assert_eq!(Tm::decode(&store, &term.value()).unwrap(), term);
    assert!(Tm::constant(&store, cid).is_err());
    assert!(Tm::scheme(&store, cid, vec![Ty::nat()]).is_err());
    let delta = Thm::delta(&term, None).unwrap();
    assert_eq!(delta.seq().lhs, Tm::truth());
    assert_eq!(delta.seq().rhs, Tm::eq(vec![term.clone(), body]).unwrap());
    let declaration = store.add(&Tm::scheme_declaration("opaqueNat", &[], &Ty::nat()).unwrap());
    let opaque = Tm::scheme(&store, declaration, vec![]).unwrap();
    assert_eq!(Tm::decode(&store, &opaque.value()).unwrap(), opaque);
    assert!(Thm::delta(&opaque, None).is_err());
}

fn apply_list(op: ListOp, element: Ty, args: &[Tm]) -> Tm {
    let mut term = Tm::list_op(op, element, None).unwrap();
    for arg in args {
        term = Tm::app(term, arg.clone()).unwrap();
    }
    term
}

#[test]
fn mixed_list_equations_obey_constructed_tail_and_natural_bit_limits() {
    use covalence_tcb_kernel::ReductionLimits;
    let literal = Tm::list(Ty::nat(), vec![Tm::nat(1u8), Tm::nat(2u8), Tm::nat(3u8)]).unwrap();
    let symbolic = Var::new("ys", Ty::list(Ty::nat())).unwrap().term();
    let cat = apply_list(ListOp::Cat, Ty::nat(), &[literal.clone(), symbolic]);
    let limited = ReductionLimits {
        max_list_elements: 1,
        ..ReductionLimits::default()
    };
    assert!(matches!(
        Thm::list_reduce_with_limits(&cat, None, limited),
        Err(Error::Limit)
    ));

    let nested = Tm::list(
        Ty::list(Ty::nat()),
        vec![
            literal.clone(),
            Var::new("s", Ty::list(Ty::nat())).unwrap().term(),
            literal.clone(),
        ],
    )
    .unwrap();
    let flatten = apply_list(ListOp::Flatten, Ty::nat(), &[nested]);
    assert!(matches!(
        Thm::list_reduce_with_limits(&flatten, None, limited),
        Err(Error::Limit)
    ));

    let n = Var::new("n", Ty::nat()).unwrap();
    let packed = Tm::packed_bytes(Tm::lambda(n.clone(), n.term()), vec![0, 1, 2].into()).unwrap();
    let rhs = Var::new("zs", Ty::list(Ty::nat())).unwrap().term();
    let packed_cat = apply_list(ListOp::Cat, Ty::nat(), &[packed, rhs]);
    assert!(matches!(
        Thm::list_reduce_with_limits(&packed_cat, None, limited),
        Err(Error::Limit)
    ));

    let len = apply_list(ListOp::Len, Ty::nat(), &[literal]);
    assert!(matches!(
        Thm::list_reduce_with_limits(
            &len,
            None,
            ReductionLimits {
                max_nat_bits: 1,
                ..ReductionLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
}

#[test]
fn discarded_recursion_checks_new_natural_result_bits_and_binder_shadowing() {
    use covalence_tcb_kernel::ReductionLimits;
    let index = Var::new("i", Ty::nat()).unwrap();
    let accumulator = Var::new("r", Ty::nat()).unwrap();
    let predecessor = Tm::natrec(
        Tm::nat(0u8),
        Tm::lambda(index.clone(), Tm::lambda(accumulator, index.term())),
        Tm::nat(256u16),
    )
    .unwrap();
    assert!(matches!(
        Thm::reduce_with_limits(
            &predecessor,
            None,
            ReductionLimits {
                max_nat_bits: 1,
                ..ReductionLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
    let same = Var::new("x", Ty::nat()).unwrap();
    let shadowed = Tm::natrec(
        Tm::nat(0u8),
        Tm::lambda(same.clone(), Tm::lambda(same.clone(), same.term())),
        Tm::nat(3u8),
    )
    .unwrap();
    // λx.λx.x keeps the accumulator: it is not predecessor and should not be
    // optimized to 2 by mistaking the outer typed identity for a reference.
    let theorem = Thm::reduce(&shadowed, None).unwrap();
    assert_eq!(
        theorem.seq().rhs,
        Tm::eq(vec![shadowed, Tm::nat(0u8)]).unwrap()
    );
}
