//! Cached constant decoding and judgment limit checks agree with the uncached paths.

use std::collections::{BTreeMap, BTreeSet};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Op, Put, ready};
use covalence_lib_data::{Bytes, Symbol};
use covalence_tcb_kernel::{
    Cid, ConstantCache, DecodeLimits, JudgmentLimits, ListOp, Sequent, Tm, Ty, TypeOp, Value, Var,
};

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

/// Comparable decoding outcome: the canonical term or the error text.
fn outcome(result: covalence_tcb_kernel::Result<Tm>) -> Result<Value, String> {
    result
        .map(|term| term.value())
        .map_err(|error| error.to_string())
}

/// Every constant form, nested definitions, a packed literal and repeated references.
fn fixture() -> (Store, Vec<(&'static str, Value)>) {
    let mut store = Store::default();
    let declaration = store.add(&object(
        "vc.cov.def#decl",
        [
            ("name", Value::String("opaque".into())),
            ("params", Value::Integer(0)),
            ("ty", Ty::nat().value()),
        ],
    ));
    let opaque = Tm::constant(&store, declaration).unwrap();
    let n = Var::new("n", Ty::nat()).unwrap();
    let identity = Tm::lambda(n.clone(), n.term());
    let bytes = Tm::packed_bytes(identity, Bytes::from(vec![7u8; 4_000])).unwrap();
    let inner = store.add(&object(
        "vc.cov.def#term",
        [(
            "body",
            Tm::eq(vec![opaque.clone(), Tm::nat(3u8)]).unwrap().value(),
        )],
    ));
    let inner = Tm::constant(&store, inner).unwrap();
    let packed = store.add(&object("vc.cov.def#term", [("body", bytes.value())]));
    let packed = Tm::constant(&store, packed).unwrap();
    // A small block whose dependency exceeds a byte limit that it meets itself.
    let wrapper = store.add(&object(
        "vc.cov.def#term",
        [(
            "body",
            Tm::eq(vec![packed.clone(), packed]).unwrap().value(),
        )],
    ));
    let wrapper = Tm::constant(&store, wrapper).unwrap();
    let outer = store.add(&object(
        "vc.cov.def#term",
        [(
            "body",
            Tm::all(vec![inner.clone(), inner.clone(), Tm::bool(true)])
                .unwrap()
                .value(),
        )],
    ));
    let outer = Tm::constant(&store, outer).unwrap();

    let a = Symbol::from("A");
    let x = Var::new("x", Ty::variable("A").unwrap()).unwrap();
    let scheme_identity = store.add(
        &Tm::scheme_definition(std::slice::from_ref(&a), &Tm::lambda(x.clone(), x.term())).unwrap(),
    );
    let scheme_declaration = store.add(
        &Tm::scheme_declaration(
            "choose",
            std::slice::from_ref(&a),
            &Ty::function(Ty::variable("A").unwrap(), Ty::bool()),
        )
        .unwrap(),
    );
    let instance = |cid, ty: Ty| Tm::scheme(&store, cid, vec![ty]).unwrap();
    let identity_bool = instance(scheme_identity, Ty::bool());
    let identity_nat = instance(scheme_identity, Ty::nat());
    let choose_nat = instance(scheme_declaration, Ty::nat());

    let everything = Tm::all(vec![
        outer.clone(),
        outer.clone(),
        wrapper,
        Tm::eq(vec![
            Tm::app(identity_bool.clone(), Tm::bool(true)).unwrap(),
            Tm::app(
                choose_nat.clone(),
                Tm::app(identity_nat, Tm::nat(2u8)).unwrap(),
            )
            .unwrap(),
        ])
        .unwrap(),
        Tm::app(choose_nat, opaque).unwrap(),
    ])
    .unwrap()
    .value();

    // The wrong number of scheme arguments, and arguments to a legacy
    // constant, each after a cacheable constant in the same term.
    let with_arguments = |term: &Tm, arguments: Vec<Value>| {
        let mut value = term.value();
        let Value::Map(fields) = &mut value else {
            unreachable!()
        };
        fields.insert("tys".into(), Value::List(arguments));
        let conjunction = Tm::all(vec![outer.clone(), Tm::bool(true)]).unwrap();
        replace_member(conjunction.value(), 1, value)
    };
    let wrong_arity = with_arguments(&identity_bool, vec![]);
    let legacy_arguments = with_arguments(&inner, vec![Ty::bool().value()]);
    (
        store,
        vec![
            ("everything", everything),
            ("wrong arity", wrong_arity),
            ("legacy arguments", legacy_arguments),
        ],
    )
}

/// Replace one member of an encoded conjunction.
fn replace_member(mut conjunction: Value, index: usize, member: Value) -> Value {
    let Value::Map(fields) = &mut conjunction else {
        unreachable!()
    };
    let Some(Value::List(args)) = fields.get_mut("args") else {
        unreachable!()
    };
    args[index] = member;
    conjunction
}

#[test]
fn cached_decoding_matches_uncached_decoding_at_every_limit() {
    let (store, terms) = fixture();
    let mut sizes = store.0.values().map(Bytes::len).collect::<Vec<_>>();
    sizes.extend([0, 4_000, usize::MAX]);
    let sizes = sizes
        .into_iter()
        .flat_map(|size| [size.saturating_sub(1), size, size.saturating_add(1)])
        .collect::<Vec<_>>();
    let mut limits = Vec::new();
    for max_nodes in 0..160 {
        limits.push(DecodeLimits {
            max_nodes,
            ..DecodeLimits::default()
        });
    }
    for max_depth in 0..24 {
        limits.push(DecodeLimits {
            max_depth,
            ..DecodeLimits::default()
        });
    }
    for &max_block_bytes in &sizes {
        limits.push(DecodeLimits {
            max_block_bytes,
            ..DecodeLimits::default()
        });
    }
    for (name, term) in &terms {
        // Fill a cache under the default limits, as a session's earlier
        // certificates would, and reuse it under every other limit.
        let mut warm = ConstantCache::new();
        let first = Tm::decode_with_cache(&store, term, DecodeLimits::default(), &mut warm);
        assert_eq!(
            outcome(first),
            outcome(Tm::decode_with_limits(
                &store,
                term,
                DecodeLimits::default()
            )),
            "{name}"
        );
        assert!(!warm.is_empty(), "{name} loads constants");
        let mut accepted = 0;
        for &limits in &limits {
            let uncached = outcome(Tm::decode_with_limits(&store, term, limits));
            let cold = outcome(Tm::decode_with_cache(
                &store,
                term,
                limits,
                &mut ConstantCache::new(),
            ));
            let reused = outcome(Tm::decode_with_cache(&store, term, limits, &mut warm));
            assert_eq!(cold, uncached, "{name} with a cold cache at {limits:?}");
            assert_eq!(reused, uncached, "{name} with a warm cache at {limits:?}");
            accepted += usize::from(uncached.is_ok());
        }
        // The sweep crosses each boundary: some limits accept, others refuse.
        if *name == "everything" {
            assert!(accepted > 0 && accepted < limits.len(), "{accepted}");
        }
    }
}

#[test]
fn only_completely_checked_constants_are_cached() {
    let mut store = Store::default();
    let x = Var::new("x", Ty::bool()).unwrap();
    // An open body is authenticated data but not a definition.
    let open = store.add(&object("vc.cov.def#term", [("body", x.term().value())]));
    let reference = object(
        "vc.cov.tm#const",
        [
            ("def", Value::Link(open.cast().unwrap())),
            ("tys", Value::List(vec![])),
            ("ty", Ty::bool().value()),
        ],
    );
    let mut cache = ConstantCache::new();
    for _ in 0..2 {
        let error = Tm::decode_with_cache(&store, &reference, DecodeLimits::default(), &mut cache)
            .unwrap_err();
        assert!(error.to_string().contains("closed"), "{error}");
        assert!(cache.is_empty());
    }
}

#[test]
fn a_cached_constant_is_not_read_again() {
    let mut store = Store::default();
    let definition = store.add(&object(
        "vc.cov.def#term",
        [("body", Tm::bool(true).value())],
    ));
    let reference = Tm::constant(&store, definition).unwrap().value();
    let mut cache = ConstantCache::new();
    let first = Tm::decode_with_cache(&store, &reference, DecodeLimits::default(), &mut cache);
    store.0.clear();
    assert!(Tm::decode_with_limits(&store, &reference, DecodeLimits::default()).is_err());
    let again = Tm::decode_with_cache(&store, &reference, DecodeLimits::default(), &mut cache);
    assert_eq!(outcome(again), outcome(first));
    assert_eq!(cache.len(), 1);
}

#[test]
fn a_cached_scheme_checks_its_visit_before_its_arity() {
    let mut store = Store::default();
    let a = Symbol::from("A");
    let x = Var::new("x", Ty::variable("A").unwrap()).unwrap();
    let identity = store.add(
        &Tm::scheme_definition(std::slice::from_ref(&a), &Tm::lambda(x.clone(), x.term())).unwrap(),
    );
    let reference = Tm::scheme(&store, identity, vec![Ty::nat()])
        .unwrap()
        .value();
    let mut wrong_arity = reference.clone();
    let Value::Map(fields) = &mut wrong_arity else {
        unreachable!()
    };
    fields.insert("tys".into(), Value::List(vec![]));
    let mut warm = ConstantCache::new();
    Tm::decode_with_cache(&store, &reference, DecodeLimits::default(), &mut warm).unwrap();
    assert_eq!(warm.len(), 1);
    let limits = (0..64)
        .map(|max_nodes| DecodeLimits {
            max_nodes,
            ..DecodeLimits::default()
        })
        .chain((0..24).map(|max_depth| DecodeLimits {
            max_depth,
            ..DecodeLimits::default()
        }));
    let mut refused = BTreeMap::<String, usize>::new();
    for limits in limits {
        let cached = outcome(Tm::decode_with_cache(
            &store,
            &wrong_arity,
            limits,
            &mut warm,
        ));
        let uncached = outcome(Tm::decode_with_limits(&store, &wrong_arity, limits));
        assert_eq!(cached, uncached, "{limits:?}");
        *refused.entry(uncached.unwrap_err()).or_default() += 1;
    }
    // Both the visit's limit and the arity check decide some of these.
    assert_eq!(refused.len(), 2, "{refused:?}");
}

/// A term or type shape nested `levels` times.
type Nest = Box<dyn Fn(usize) -> Tm>;

/// Every map and list container a judgment can hold, each nested repeatedly.
fn nested_shapes(store: &mut Store) -> Vec<(&'static str, Nest)> {
    fn types(levels: usize, wrap: impl Fn(Ty) -> Ty) -> Ty {
        (0..levels).fold(Ty::bool(), |ty, _| wrap(ty))
    }
    fn terms(levels: usize, start: Tm, wrap: impl Fn(Tm) -> Tm) -> Tm {
        (0..levels).fold(start, |term, _| wrap(term))
    }
    let variable = |ty: Ty| Tm::variable("v", ty).unwrap();
    let operator = TypeOp::new(store.add(&Value::String("pair".into())), 2).unwrap();
    let a = Symbol::from("A");
    let choose = store.add(
        &Tm::scheme_declaration(
            "choose",
            std::slice::from_ref(&a),
            &Ty::function(Ty::variable("A").unwrap(), Ty::bool()),
        )
        .unwrap(),
    );
    // Declarations stop where their own block would exceed the DRISL depth;
    // inside a judgment the reference sits deeper, so it still crosses.
    let declarations = (0..160)
        .map(|levels| {
            object(
                "vc.cov.def#decl",
                [
                    ("name", Value::String("c".into())),
                    ("params", Value::Integer(0)),
                    (
                        "ty",
                        types(levels, |ty| Ty::function(ty, Ty::bool())).value(),
                    ),
                ],
            )
        })
        .take_while(|declaration| declaration.encode().is_ok())
        .map(|declaration| store.add(&declaration))
        .collect::<Vec<_>>();
    let constants = declarations
        .iter()
        .map(|cid| Tm::constant(&*store, *cid).unwrap())
        .collect::<Vec<_>>();
    let schemes = (0..160)
        .map(|levels| {
            Tm::scheme(
                &*store,
                choose,
                vec![types(levels, |ty| Ty::function(Ty::nat(), ty))],
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let n = Var::new("n", Ty::nat()).unwrap();
    let p = Var::new("p", Ty::bool()).unwrap();
    let c = Var::new("c", Ty::bool()).unwrap();
    let f = Var::new("f", Ty::function(Ty::nat(), Ty::nat())).unwrap();
    let step = Tm::lambda(
        n.clone(),
        Tm::lambda(
            Var::new("a", Ty::nat()).unwrap(),
            Var::new("a", Ty::nat()).unwrap().term(),
        ),
    );
    vec![
        (
            "function domain type",
            Box::new(move |k| variable(types(k, |ty| Ty::function(ty, Ty::bool())))),
        ),
        (
            "function codomain type",
            Box::new(move |k| variable(types(k, |ty| Ty::function(Ty::bool(), ty)))),
        ),
        ("list type", Box::new(move |k| variable(types(k, Ty::list)))),
        (
            "applied type",
            Box::new(move |k| {
                variable(types(k, |ty| {
                    Ty::application(operator.clone(), vec![Ty::nat(), ty]).unwrap()
                }))
            }),
        ),
        (
            "binder variable type",
            Box::new(move |k| {
                let x = Var::new("x", types(k, |ty| Ty::function(ty, Ty::bool()))).unwrap();
                Tm::forall(x, Tm::truth()).unwrap()
            }),
        ),
        (
            "constant annotation",
            Box::new(move |k| constants[k.min(constants.len() - 1)].clone()),
        ),
        ("scheme argument", Box::new(move |k| schemes[k].clone())),
        ("lambda", {
            let n = n.clone();
            Box::new(move |k| terms(k, n.term(), |body| Tm::lambda(n.clone(), body)))
        }),
        ("select", {
            let p = p.clone();
            Box::new(move |k| {
                terms(k, Tm::truth(), |body| {
                    Tm::select(p.clone(), Tm::eq(vec![p.term(), body]).unwrap()).unwrap()
                })
            })
        }),
        ("application", {
            let f = f.clone();
            Box::new(move |k| terms(k, Tm::nat(0u8), |arg| Tm::app(f.term(), arg).unwrap()))
        }),
        ("if", {
            let c = c.clone();
            Box::new(move |k| {
                terms(k, Tm::nat(0u8), |branch| {
                    Tm::if_then_else(c.term(), branch, Tm::nat(1u8)).unwrap()
                })
            })
        }),
        ("natrec", {
            let step = step.clone();
            Box::new(move |k| {
                terms(k, Tm::nat(0u8), |base| {
                    Tm::natrec(base, step.clone(), Tm::nat(0u8)).unwrap()
                })
            })
        }),
        (
            "all",
            Box::new(|k| terms(k, Tm::truth(), |term| Tm::all(vec![term]).unwrap())),
        ),
        (
            "list items",
            Box::new(|k| {
                terms(k, Tm::nat(0u8), |item| {
                    Tm::list(item.ty().clone(), vec![item]).unwrap()
                })
            }),
        ),
        (
            "list item under a shallow element type",
            Box::new(|k| {
                let item = terms(k, Tm::nat(0u8), |term| Tm::succ(term).unwrap());
                Tm::list(Ty::nat(), vec![item]).unwrap()
            }),
        ),
        (
            "cons",
            Box::new(|k| {
                terms(k, Tm::list(Ty::nat(), vec![]).unwrap(), |tail| {
                    Tm::cons(Tm::nat(0u8), tail).unwrap()
                })
            }),
        ),
        (
            "list operation element",
            Box::new(|k| Tm::list_op(ListOp::Len, types(k, Ty::list), None).unwrap()),
        ),
        (
            "list operation accumulator",
            Box::new(|k| Tm::list_op(ListOp::Foldr, Ty::nat(), Some(types(k, Ty::list))).unwrap()),
        ),
        ("packed literal function", {
            let n = n.clone();
            Box::new(move |k| {
                let body = terms(k, n.term(), |term| Tm::succ(term).unwrap());
                Tm::packed_bytes(Tm::lambda(n.clone(), body), Bytes::from(vec![1u8, 2])).unwrap()
            })
        }),
    ]
}

#[test]
fn judgment_limit_checks_agree_with_materialized_encoding_for_every_shape() {
    let mut store = Store::default();
    let limits = [
        JudgmentLimits::default(),
        JudgmentLimits {
            max_nodes: 200,
            ..JudgmentLimits::default()
        },
        JudgmentLimits {
            max_payload_bytes: 600,
            ..JudgmentLimits::default()
        },
    ];
    for (name, nest) in nested_shapes(&mut store) {
        // Find where this shape crosses the default limits, then check every
        // level around that boundary and a few shallow ones.
        let accepted = |levels: usize| {
            let term = nest(levels);
            Sequent {
                lhs: Tm::truth(),
                rhs: Tm::eq(vec![term.clone(), term]).unwrap(),
            }
            .value_with_limits(JudgmentLimits::default())
            .is_ok()
        };
        let refused = (0..200)
            .step_by(8)
            .find(|&levels| !accepted(levels))
            .unwrap_or_else(|| panic!("{name} never crosses the depth limit"));
        let mut decided = BTreeSet::new();
        for levels in (0..4).chain(refused.saturating_sub(8)..=refused + 2) {
            let term = nest(levels);
            let both = Tm::eq(vec![term.clone(), term]).unwrap();
            for sequent in [
                Sequent {
                    lhs: both.clone(),
                    rhs: Tm::truth(),
                },
                Sequent {
                    lhs: Tm::truth(),
                    rhs: both,
                },
            ] {
                for limits in limits {
                    let checked = sequent.check_limits(limits).is_ok();
                    let materialized = sequent
                        .value_with_limits(limits)
                        .and_then(|value| Ok(value.encode()?))
                        .is_ok();
                    assert_eq!(checked, materialized, "{name} at {levels} with {limits:?}");
                    if limits == JudgmentLimits::default() {
                        decided.insert(checked);
                    }
                }
            }
        }
        // The default limits accept shallow and refuse deep nesting.
        assert_eq!(decided.len(), 2, "{name} never crosses the depth limit");
    }
}

#[test]
fn a_retention_bound_skips_entries_without_changing_results() {
    let (store, terms) = fixture();
    let (_, everything) = &terms[0];
    let mut full = ConstantCache::new();
    let expected = outcome(Tm::decode_with_limits(
        &store,
        everything,
        DecodeLimits::default(),
    ));
    assert_eq!(
        outcome(Tm::decode_with_cache(
            &store,
            everything,
            DecodeLimits::default(),
            &mut full
        )),
        expected
    );
    // The fixture retains 62 nodes in total, so each bound skips some.
    for bound in [0, 1, 8, 32] {
        let mut bounded = ConstantCache::with_max_retained_nodes(bound);
        for _ in 0..2 {
            let result =
                Tm::decode_with_cache(&store, everything, DecodeLimits::default(), &mut bounded);
            assert_eq!(outcome(result), expected, "bound {bound}");
        }
        assert!(
            bounded.len() < full.len(),
            "bound {bound} keeps {bounded:?}"
        );
    }
    assert!(ConstantCache::with_max_retained_nodes(0).is_empty());
}
