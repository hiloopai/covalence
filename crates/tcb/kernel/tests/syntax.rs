use std::collections::{BTreeMap, BTreeSet};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Op, Put, ready};
use covalence_lib_data::Bytes;
use covalence_tcb_kernel::{Cid, DecodeLimits, Error, Thm, Tm, TmKind, Ty, Value, Var};

#[derive(Default)]
struct Store(BTreeMap<Cid, Bytes>);

impl Store {
    fn add(&mut self, value: &Value) -> Cid {
        let cid = value.cid().unwrap().into();
        self.0.insert(cid, value.encode().unwrap().into());
        cid
    }
}
impl Get for Store {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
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
fn opaque_type_names_need_neither_available_nor_valid_type_content() {
    let mut store = Store::default();
    let arbitrary = store.add(&Tm::nat(37u8).value());
    let missing = Value::String("unavailable nominal name".into())
        .cid()
        .unwrap()
        .into();
    for cid in [arbitrary, missing] {
        let nominal = Ty::constant(cid).unwrap();
        assert_eq!(Ty::nominal(&store, cid).unwrap(), nominal);
        assert_eq!(Ty::decode(&store, &nominal.value()).unwrap(), nominal);
        assert_eq!(
            Ty::decode(&Store::default(), &nominal.value()).unwrap(),
            nominal
        );
        assert!(Tm::constant(&store, cid).is_err());
    }
    let raw: Cid = covalence_lib_cid::Blake3::of(b"raw opaque type name").into();
    let nominal = Ty::constant(raw).unwrap();
    assert_eq!(Ty::decode(&store, &nominal.value()).unwrap(), nominal);
    let exotic: Cid = covalence_lib_cid::Cid::<covalence_lib_cid::GitSha1>::of(b"blob 0\0").into();
    assert!(Ty::constant(exotic).is_err());
}

#[test]
fn shared_subtrees_do_not_bypass_asymmetric_binding_contexts() {
    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let shared = x.term();
    assert_eq!(shared, shared.clone());
    assert_ne!(
        Tm::lambda(x.clone(), shared.clone()),
        Tm::lambda(y.clone(), shared.clone())
    );
    let lhs = Tm::lambda(x.clone(), Tm::lambda(y.clone(), shared.clone()));
    let rhs = Tm::lambda(y, Tm::lambda(x, shared));
    assert_ne!(lhs, rhs);
}

#[test]
fn canonical_closed_definitions_ignore_display_names_and_preserve_shadowing() {
    let mut store = Store::default();
    let x = Var::new("x", Ty::bool()).unwrap();
    let p = Var::new("predicate", Ty::bool()).unwrap();
    let q = Var::new("selected", Ty::bool()).unwrap();
    let left = Tm::lambda(
        x.clone(),
        Tm::select(
            x.clone(),
            Tm::forall(x.clone(), Tm::eq(vec![x.term(), x.term()]).unwrap()).unwrap(),
        )
        .unwrap(),
    );
    let right = Tm::lambda(
        p.clone(),
        Tm::select(
            q.clone(),
            Tm::forall(p.clone(), Tm::eq(vec![p.term(), p.term()]).unwrap()).unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(left, right);
    assert_eq!(left.value(), right.value());
    let definitions =
        [left.clone(), right].map(|body| object("vc.cov.def#term", [("body", body.value())]));
    let first = store.add(&definitions[0]);
    let second = store.add(&definitions[1]);
    assert_eq!(first, second);
    let constant = Tm::constant(&store, first).unwrap();
    let unfolded = Thm::delta(&constant, None).unwrap();
    assert_eq!(
        unfolded.seq().rhs,
        Tm::eq(vec![constant, left.clone()]).unwrap()
    );
    let decoded = Tm::decode(&store, &left.value()).unwrap();
    assert_eq!(decoded, left);
    assert_eq!(decoded.value(), left.value());
    assert_eq!(
        Thm::refl(&decoded, None)
            .unwrap()
            .seq()
            .value()
            .cid()
            .unwrap(),
        Thm::refl(&left, None).unwrap().seq().value().cid().unwrap()
    );

    let outer = Var::new("outer", Ty::bool()).unwrap();
    let inner = Var::new("inner", Ty::bool()).unwrap();
    let uses_outer = Tm::lambda(outer.clone(), Tm::lambda(inner.clone(), outer.term()));
    let uses_inner = Tm::lambda(outer, Tm::lambda(inner.clone(), inner.term()));
    assert_ne!(uses_outer, uses_inner);
    assert_ne!(
        uses_outer.value().cid().unwrap(),
        uses_inner.value().cid().unwrap()
    );
}

#[test]
fn canonical_fresh_names_preserve_open_terms_and_capture_distinctions() {
    let mut store = Store::default();
    let x = Var::new("x", Ty::bool()).unwrap();
    let renamed = Var::new("renamed", Ty::bool()).unwrap();
    let free = ["_b0", "_b0'", "_b0''", "_b1"].map(|name| Var::new(name, Ty::bool()).unwrap());
    let body = |bound: &Var| {
        Tm::all(
            std::iter::once(bound.term())
                .chain(free.iter().map(Var::term))
                .collect(),
        )
        .unwrap()
    };
    let term = Tm::lambda(x.clone(), body(&x));
    let renamed = Tm::lambda(renamed.clone(), body(&renamed));
    assert_eq!(term.value(), renamed.value());
    let decoded = Tm::decode(&store, &term.value()).unwrap();
    assert_eq!(decoded, term);
    assert_eq!(decoded.free_vars(), BTreeSet::from(free.clone()));
    let TmKind::Lambda { var, .. } = decoded.kind() else {
        panic!()
    };
    assert_eq!(var.name(), "_b0'''");
    let open_definition = store.add(&object("vc.cov.def#term", [("body", term.value())]));
    assert!(Tm::constant(&store, open_definition).is_err());
    let capturing = Tm::lambda(free[0].clone(), free[0].term());
    let open = Tm::lambda(x, free[0].term());
    assert_ne!(open, capturing);
    assert_ne!(
        open.value().cid().unwrap(),
        capturing.value().cid().unwrap()
    );
    assert_ne!(
        free[0].term().value(),
        Var::new("_b0", Ty::nat()).unwrap().term().value()
    );
}

#[test]
fn canonical_identity_after_type_merging_matches_capture_safe_alpha_form() {
    let outer = Var::new("x", Ty::variable("a").unwrap()).unwrap();
    let inner = Var::new("x", Ty::variable("b").unwrap()).unwrap();
    let original = Tm::lambda(outer.clone(), Tm::lambda(inner, outer.term()));
    let instantiated = original
        .instantiate_types(&BTreeMap::from([
            ("a".into(), Ty::nat()),
            ("b".into(), Ty::nat()),
        ]))
        .unwrap();
    let u = Var::new("u", Ty::nat()).unwrap();
    let v = Var::new("v", Ty::nat()).unwrap();
    let expected = Tm::lambda(u.clone(), Tm::lambda(v.clone(), u.term()));
    let capturing = Tm::lambda(u, Tm::lambda(v.clone(), v.term()));
    assert_eq!(instantiated, expected);
    assert_eq!(instantiated.value(), expected.value());
    assert_ne!(instantiated.value(), capturing.value());
    let decoded = Tm::decode(&Store::default(), &instantiated.value()).unwrap();
    assert_eq!(decoded, expected);
    assert_eq!(decoded.value(), instantiated.value());
}

#[test]
fn canonical_spelling_cannot_reauthenticate_different_immutable_bytes() {
    let mut store = Store::default();
    let named = object(
        "vc.cov.tm#var",
        [
            ("name", Value::String("preferred_display_name".into())),
            ("ty", Ty::bool().value()),
        ],
    );
    let raw = object(
        "vc.cov.tm#lambda",
        [("var", named.clone()), ("body", named)],
    );
    let canonical = Tm::decode(&store, &raw).unwrap().value();
    assert_ne!(raw.cid().unwrap(), canonical.cid().unwrap());
    assert!(
        covalence_lib_cid::Fact::new(raw.cid().unwrap(), canonical.encode().unwrap().into())
            .is_err()
    );
    let original_definition = store.add(&object("vc.cov.def#term", [("body", raw)]));
    let canonical_definition = store.add(&object("vc.cov.def#term", [("body", canonical)]));
    assert_ne!(original_definition, canonical_definition);
    let old_constant = Tm::constant(&store, original_definition).unwrap();
    let new_constant = Tm::constant(&store, canonical_definition).unwrap();
    assert_eq!(old_constant.constant_cid(), Some(original_definition));
    assert_eq!(new_constant.constant_cid(), Some(canonical_definition));
    assert_ne!(old_constant, new_constant);
}

#[test]
fn type_instantiation_renames_binders_before_typed_variables_merge() {
    let alpha = Ty::variable("a").unwrap();
    let beta = Ty::variable("b").unwrap();
    let bound = Var::new("x", alpha).unwrap();
    let free = Var::new("x", beta).unwrap();
    let term = Tm::lambda(bound.clone(), free.term());
    let variables = BTreeMap::from([("a".into(), Ty::nat()), ("b".into(), Ty::nat())]);
    let result = term.instantiate_types(&variables).unwrap();
    let free = Var::new("x", Ty::nat()).unwrap();
    let TmKind::Lambda { var, body } = result.kind() else {
        panic!()
    };
    assert_ne!(var, &free);
    assert_eq!(body, &free.term());
    assert_eq!(result.free_vars(), BTreeSet::from([free]));
}

#[test]
fn type_instantiation_preserves_distinct_nested_binding_levels_and_shadowing() {
    let outer = Var::new("x", Ty::variable("a").unwrap()).unwrap();
    let inner = Var::new("x", Ty::variable("b").unwrap()).unwrap();
    let original = Tm::lambda(outer.clone(), Tm::lambda(inner, outer.term()));
    let variables = BTreeMap::from([("a".into(), Ty::bool()), ("b".into(), Ty::bool())]);
    let result = original.instantiate_types(&variables).unwrap();
    let TmKind::Lambda { var: outer, body } = result.kind() else {
        panic!()
    };
    let TmKind::Lambda { var: inner, body } = body.kind() else {
        panic!()
    };
    assert_ne!(outer, inner);
    assert_eq!(body, &outer.term());
    assert!(result.free_vars().is_empty());

    let x = Var::new("x", Ty::variable("a").unwrap()).unwrap();
    let shadow = Tm::lambda(x.clone(), Tm::lambda(x.clone(), x.term()));
    let result = shadow.instantiate_types(&variables).unwrap();
    let y = Var::new("y", Ty::bool()).unwrap();
    let z = Var::new("z", Ty::bool()).unwrap();
    assert_eq!(result, Tm::lambda(y, Tm::lambda(z.clone(), z.term())));
}

#[test]
fn conditional_and_selection_are_checked_and_round_trip_without_annotations() {
    let store = Store::default();
    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let conditional = Tm::if_then_else(Tm::bool(false), x.term(), y.term()).unwrap();
    assert_eq!(conditional.ty(), &Ty::nat());
    assert_eq!(
        conditional.free_vars(),
        BTreeSet::from([x.clone(), y.clone()])
    );
    assert_eq!(
        Tm::decode(&store, &conditional.value()).unwrap(),
        conditional
    );
    assert!(Tm::if_then_else(x.term(), y.term(), Tm::nat(0u8)).is_err());
    assert!(Tm::if_then_else(Tm::bool(true), y.term(), Tm::bool(false)).is_err());
    let selection = Tm::select(x.clone(), Tm::eq(vec![x.term(), y.term()]).unwrap()).unwrap();
    assert_eq!(selection.ty(), &Ty::nat());
    assert_eq!(selection.free_vars(), BTreeSet::from([y.clone()]));
    assert_eq!(Tm::decode(&store, &selection.value()).unwrap(), selection);
    let result = selection.substitute(&y, &x.term()).unwrap();
    let TmKind::Select { var, body } = result.kind() else {
        panic!()
    };
    assert_ne!(var, &x);
    assert_eq!(body, &Tm::eq(vec![var.term(), x.term()]).unwrap());
    assert!(
        selection
            .replace(&[Value::String("body".into())], &y.term(), &x.term())
            .is_err()
    );
    assert!(Tm::select(x, Tm::nat(0u8)).is_err());
}

#[test]
fn decode_limits_include_annotations_width_and_transitive_constant_content() {
    let store = Store::default();
    let limits = DecodeLimits {
        max_nodes: 3,
        ..DecodeLimits::default()
    };
    let pair = Tm::all(vec![Tm::bool(true), Tm::bool(false)])
        .unwrap()
        .value();
    assert!(Tm::decode_with_limits(&store, &pair, limits).is_ok());
    assert!(matches!(
        Tm::decode_with_limits(
            &store,
            &pair,
            DecodeLimits {
                max_nodes: 2,
                ..limits
            }
        ),
        Err(Error::Limit)
    ));
    let variable = Tm::variable("f", Ty::function(Ty::bool(), Ty::bool()))
        .unwrap()
        .value();
    assert!(matches!(
        Tm::decode_with_limits(&store, &variable, limits),
        Err(Error::Limit)
    ));
    assert!(matches!(
        Tm::decode_with_limits(
            &store,
            &variable,
            DecodeLimits {
                max_depth: 2,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
    assert!(
        Tm::decode_with_limits(
            &store,
            &variable,
            DecodeLimits {
                max_depth: 3,
                ..DecodeLimits::default()
            }
        )
        .is_ok()
    );

    let mut store = Store::default();
    let first = store.add(&object(
        "vc.cov.def#term",
        [("body", Tm::bool(true).value())],
    ));
    let constant = Tm::constant(&store, first).unwrap();
    let second = store.add(&object("vc.cov.def#term", [("body", constant.value())]));
    assert!(Tm::constant_with_limits(&store, second, DecodeLimits::default()).is_ok());
    assert!(matches!(
        Tm::constant_with_limits(
            &store,
            second,
            DecodeLimits {
                max_depth: 3,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
    assert!(matches!(
        Tm::constant_with_limits(
            &store,
            first,
            DecodeLimits {
                max_block_bytes: 0,
                ..DecodeLimits::default()
            }
        ),
        Err(Error::Limit)
    ));
}

#[test]
fn monomorphic_constants_cannot_acquire_unreplayable_type_instantiations() {
    let mut store = Store::default();
    let x = Var::new("x", Ty::variable("a").unwrap()).unwrap();
    let cid = store.add(&object(
        "vc.cov.def#term",
        [("body", Tm::lambda(x.clone(), x.term()).value())],
    ));
    let constant = Tm::constant(&store, cid).unwrap();
    assert!(
        constant
            .instantiate_types(&BTreeMap::from([("a".into(), Ty::nat())]))
            .is_err()
    );
    assert_eq!(
        constant.instantiate_types(&BTreeMap::new()).unwrap(),
        constant
    );
    assert!(
        Thm::delta(&constant, None)
            .unwrap()
            .instantiate_types(&BTreeMap::from([("a".into(), Ty::nat())]))
            .is_err()
    );
    for harmless in [
        BTreeMap::from([("unused".into(), Ty::nat())]),
        BTreeMap::from([("a".into(), Ty::variable("a").unwrap())]),
    ] {
        assert_eq!(constant.instantiate_types(&harmless).unwrap(), constant);
    }
}

#[test]
fn authenticated_definitions_reject_type_variables_absent_from_result_type() {
    let mut store = Store::default();
    let x = Var::new("x", Ty::variable("a").unwrap()).unwrap();
    // Even an unused binder's type is part of the defining proposition.
    let boolean_body = Tm::forall(x.clone(), Tm::bool(true)).unwrap();
    let natural_body = Tm::app(
        Tm::lambda(x.clone(), Tm::nat(0u8)),
        Tm::select(x, Tm::bool(true)).unwrap(),
    )
    .unwrap();
    for body in [boolean_body.clone(), natural_body] {
        assert!(body.free_vars().is_empty());
        let cid = store.add(&object("vc.cov.def#term", [("body", body.value())]));
        // Authenticated bytes are ordinary CAS data; loading cannot create the
        // invalid constant or issue its defining equation.
        assert!(Tm::constant(&store, cid).is_err());
        let reference = object(
            "vc.cov.tm#const",
            [
                ("def", Value::Link(cid.try_into().unwrap())),
                ("tys", Value::List(vec![])),
                ("ty", body.ty().value()),
            ],
        );
        assert!(Tm::decode(&store, &reference).is_err());
        let wrapper = store.add(&object("vc.cov.def#term", [("body", reference)]));
        assert!(Tm::constant(&store, wrapper).is_err());
    }
    // Ordinary schematic terms still support checked type instantiation.
    assert_eq!(
        boolean_body
            .instantiate_types(&BTreeMap::from([("a".into(), Ty::nat())]))
            .unwrap(),
        Tm::forall(Var::new("x", Ty::nat()).unwrap(), Tm::bool(true)).unwrap()
    );
}
