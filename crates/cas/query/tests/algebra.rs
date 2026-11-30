use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_query::{
    Answer, Binary, Boundary, Edge, EdgeSpec, Error, Expansion, Gap, Limits, Work, closure,
    combine, image,
};
use covalence_cas_set::TypedSet;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use proptest::prelude::*;

const AMPLE: Limits = Limits {
    rows: 100,
    expansions: 100,
};

fn row(value: u8) -> Bytes {
    Bytes::copy_from_slice(&[value])
}

fn set(cas: &Arc<dyn Cas>, kind: &str, rows: &[u8]) -> Answer {
    Answer::literal(TypedSet::build(cas.clone(), kind, rows.iter().copied().map(row)).unwrap())
        .unwrap()
}

fn known(answer: &Answer) -> Vec<u8> {
    answer.known().rows().iter().map(|key| key[0]).collect()
}

struct Graph {
    input: &'static str,
    output: &'static str,
    edges: BTreeMap<u8, Vec<u8>>,
    gap: Option<(u8, Boundary)>,
    calls: Vec<u8>,
    view: Cid<Bdasl>,
}

impl Graph {
    fn new(edges: &[(u8, &[u8])]) -> Self {
        Self {
            input: "vertex",
            output: "vertex",
            edges: edges
                .iter()
                .map(|(source, targets)| (*source, targets.to_vec()))
                .collect(),
            gap: None,
            calls: vec![],
            view: Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"test view"),
        }
    }
}

impl Edge for Graph {
    fn spec(&self) -> EdgeSpec<'_> {
        EdgeSpec {
            name: "edge.v1",
            input: self.input,
            output: self.output,
            view: self.view,
        }
    }
    fn expand(
        &mut self,
        source: &[u8],
        emit: &mut dyn FnMut(Bytes) -> bool,
    ) -> Result<Expansion, BoxError> {
        let &[source] = source else {
            return Err("invalid row".into());
        };
        self.calls.push(source);
        if let Some(targets) = self.edges.get(&source) {
            for &target in targets {
                if !emit(row(target)) {
                    break;
                }
            }
        }
        Ok(match self.gap {
            Some((blocked, boundary)) if source == blocked => Expansion::Partial(boundary),
            _ => Expansion::Complete,
        })
    }
}

#[test]
fn noninjective_image_distributes_over_union_not_difference() {
    let cas = MemoryCas::default().into_dyn();
    let mut root = Graph::new(&[(1, &[9]), (2, &[9])]);
    root.output = "tree";
    let left = set(&cas, "vertex", &[1]);
    let right = set(&cas, "vertex", &[2]);
    let before = |op| combine(cas.clone(), op, &left, &right, 100).unwrap();
    let roots_left = image(cas.clone(), &left, &mut root, AMPLE).unwrap();
    let roots_right = image(cas.clone(), &right, &mut root, AMPLE).unwrap();
    assert_eq!(roots_left.complete(), roots_right.complete());
    assert_ne!(roots_left.query(), roots_right.query());
    let after = |op| combine(cas.clone(), op, &roots_left, &roots_right, 100).unwrap();
    let union_image = image(cas.clone(), &before(Binary::Union), &mut root, AMPLE).unwrap();
    assert_eq!(union_image.complete(), after(Binary::Union).complete());
    assert_ne!(union_image.query(), after(Binary::Union).query());
    assert_eq!(
        known(&image(cas.clone(), &before(Binary::Difference), &mut root, AMPLE).unwrap()),
        [9]
    );
    assert_eq!(after(Binary::Difference).contains(&[9]), Some(false));
    assert!(matches!(
        combine(cas.clone(), Binary::Union, &left, &roots_right, 100),
        Err(Error::Kind { .. })
    ));
    assert!(matches!(
        closure(cas, &left, &mut root, 0, AMPLE),
        Err(Error::Kind { .. })
    ));
}

#[test]
fn partial_rhs_cannot_prove_a_survivor_or_alias_an_exact_operand() {
    let cas = MemoryCas::default().into_dyn();
    let mut graph = Graph::new(&[(1, &[2])]);
    graph.gap = Some((1, Boundary::Policy));
    let left = set(&cas, "vertex", &[2, 3]);
    let seed = set(&cas, "vertex", &[1]);
    let incomplete = image(cas.clone(), &seed, &mut graph, AMPLE).unwrap();
    let minus = |rhs: &Answer| combine(cas.clone(), Binary::Difference, &left, rhs, 10).unwrap();
    let partial = minus(&incomplete);
    assert!(known(&partial).is_empty());
    assert_eq!(partial.contains(&[3]), None);
    assert_eq!(partial.frontier(), incomplete.frontier());
    let exact_literal = set(&cas, "vertex", &[2]);
    assert_eq!(incomplete.known().cid(), exact_literal.known().cid());
    assert_ne!(minus(&exact_literal).query(), partial.query());
    assert_eq!(known(&minus(&exact_literal)), [3]);
    graph.gap = None;
    graph.edges.get_mut(&1).unwrap().push(3);
    let replay = image(cas.clone(), &seed, &mut graph, AMPLE).unwrap();
    assert_eq!(minus(&replay).query(), partial.query());
    assert_eq!(minus(&replay).contains(&[3]), Some(false));
    assert_eq!(partial.known().cid(), minus(&replay).complete().unwrap());
    graph.view = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"another grant");
    let other = image(cas.clone(), &seed, &mut graph, AMPLE).unwrap();
    assert_ne!(other.query(), replay.query());
    assert_eq!(other.complete(), replay.complete());
}

#[test]
fn partial_left_preserves_checked_positives_and_scoped_gaps() {
    let cas = MemoryCas::default().into_dyn();
    let mut graph = Graph::new(&[(1, &[3]), (2, &[4])]);
    graph.gap = Some((1, Boundary::Shallow));
    let seed = set(&cas, "vertex", &[1, 2]);
    let left = image(cas.clone(), &seed, &mut graph, AMPLE).unwrap();
    let right = set(&cas, "vertex", &[4, 5]);
    for (op, expected) in [
        (Binary::Union, vec![3, 4, 5]),
        (Binary::Intersect, vec![4]),
        (Binary::Difference, vec![3]),
    ] {
        let answer = combine(cas.clone(), op, &left, &right, 10).unwrap();
        assert_eq!(known(&answer), expected);
        assert_eq!(answer.frontier(), left.frontier());
        assert_eq!(answer.contains(&[6]), None);
    }
    graph.gap = None;
    let next = closure(cas, &left, &mut graph, 3, AMPLE).unwrap();
    assert_eq!(next.frontier(), left.frontier());
    assert_eq!(next.complete(), None);
}

#[test]
fn closure_hop_bound_is_semantic_and_fuel_is_not() {
    let cas = MemoryCas::default().into_dyn();
    let seed = set(&cas, "vertex", &[0]);
    let mut graph = Graph::new(&[(0, &[1, 2, 1]), (1, &[0, 2, 3]), (2, &[3]), (3, &[0])]);
    let zero = closure(
        cas.clone(),
        &seed,
        &mut graph,
        0,
        Limits {
            expansions: 0,
            rows: 1,
        },
    )
    .unwrap();
    assert_eq!(zero.complete(), seed.complete());
    assert!(graph.calls.is_empty());
    let one = closure(cas.clone(), &seed, &mut graph, 1, AMPLE).unwrap();
    assert_eq!(known(&one), [0, 1, 2]);
    assert_eq!(graph.calls, [0]);
    let partial = closure(
        cas.clone(),
        &seed,
        &mut graph,
        2,
        Limits {
            expansions: 1,
            rows: 10,
        },
    )
    .unwrap();
    assert_eq!(partial.known().cid(), one.known().cid());
    assert_ne!(partial.query(), one.query());
    assert_eq!(partial.contains(&[3]), None);
    for source in [1, 2] {
        assert!(partial.frontier().contains(&Gap {
            query: partial.query(),
            work: Work::Expand {
                source: row(source),
                depth: 1
            },
            boundary: Boundary::Expansions
        }));
    }
    let exact = closure(cas.clone(), &seed, &mut graph, 2, AMPLE).unwrap();
    assert_eq!(partial.query(), exact.query());
    assert_eq!(known(&exact), [0, 1, 2, 3]);
    graph.calls.clear();
    let cyclic = closure(cas, &seed, &mut graph, u32::MAX, AMPLE).unwrap();
    assert_eq!(cyclic.complete(), exact.complete());
    assert_eq!(graph.calls, [0, 1, 2, 3]);
}

#[test]
fn row_and_source_limits_are_independent_and_corruption_is_not_partial() {
    let cas = MemoryCas::default().into_dyn();
    let mut graph = Graph::new(&[(1, &[7, 7, 8, 9]), (2, &[7])]);
    let seed = set(&cas, "vertex", &[1, 2]);
    let partial = image(
        cas.clone(),
        &seed,
        &mut graph,
        Limits {
            expansions: 1,
            rows: 2,
        },
    )
    .unwrap();
    assert_eq!(known(&partial), [7, 8]);
    assert_eq!(graph.calls, [1]);
    assert!(partial.frontier().contains(&Gap {
        query: partial.query(),
        work: Work::Suffix(row(2)),
        boundary: Boundary::Expansions
    }));
    assert!(partial.frontier().contains(&Gap {
        query: partial.query(),
        work: Work::Expand {
            source: row(1),
            depth: 0
        },
        boundary: Boundary::Rows
    }));
    let exact = image(
        cas.clone(),
        &seed,
        &mut graph,
        Limits {
            expansions: 2,
            rows: 3,
        },
    )
    .unwrap();
    assert!(exact.complete().is_some());
    assert_eq!(exact.query(), partial.query());
    let invalid =
        Answer::literal(TypedSet::build(cas.clone(), "vertex", [Bytes::new()]).unwrap()).unwrap();
    assert!(matches!(
        image(cas, &invalid, &mut graph, AMPLE),
        Err(Error::Edge { .. })
    ));
}

proptest! {
    #[test]
    fn complete_binary_operations_match_set_denotations(left in 0u16..256, right in 0u16..256, budget in 0usize..10) {
        let cas = MemoryCas::default().into_dyn();
        let members = |mask: u16| (0u8..8).filter(|index| mask & (1 << index) != 0).collect::<Vec<_>>();
        let lhs = set(&cas, "vertex", &members(left));
        let rhs = set(&cas, "vertex", &members(right));
        for (op, denotation) in [(Binary::Union,left | right), (Binary::Intersect,left & right), (Binary::Difference,left & !right)] {
            let answer = combine(cas.clone(), op, &lhs, &rhs, budget).unwrap();
            let expected = members(denotation);
            prop_assert_eq!(known(&answer), &expected[..expected.len().min(budget)]);
            prop_assert_eq!(answer.complete().is_some(), expected.len() <= budget);
        }
    }

    #[test]
    fn bounded_walk_matches_layer_expansion_or_returns_only_sound_positives(adjacency in any::<[u8; 8]>(), depth in 0u32..8, fuel in 0usize..10, capacity in 0usize..10) {
        let cas = MemoryCas::default().into_dyn();
        let seeds = set(&cas, "vertex", &[0, 6]);
        let mut graph = Graph::new(&[]);
        for (source, mask) in adjacency.into_iter().enumerate() {
            graph.edges.insert(source as u8, (0..8).filter(|target| mask & (1 << target) != 0).collect());
        }
        let mut expected = BTreeSet::from([0, 6]);
        for _ in 0..depth {
            expected.extend(expected.clone().iter().flat_map(|source| graph.edges[source].iter().copied()));
        }
        let exact = closure(cas.clone(), &seeds, &mut graph, depth, AMPLE).unwrap();
        prop_assert!(exact.complete().is_some());
        prop_assert_eq!(known(&exact), expected.iter().copied().collect::<Vec<_>>());
        let answer = closure(cas, &seeds, &mut graph, depth, Limits { rows: capacity, expansions: fuel }).unwrap();
        prop_assert_eq!(answer.query(), exact.query());
        prop_assert!(known(&answer).len() <= capacity);
        prop_assert!(known(&answer).iter().all(|key| expected.contains(key)));
        if answer.complete().is_some() { prop_assert_eq!(answer.complete(), exact.complete()); }
    }
}
