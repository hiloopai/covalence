//! Every engine shares these comparisons to a scan, including across pages and merges.
mod scan;
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::*;
use covalence_cas_trait::Cas;
use proptest::prelude::*;
use scan::Scan;
use std::ops::Bound::*;

const NAME: &str = "n.\\%";
fn id(n: u8) -> DocId {
    DocId::new(vec![255 - n, 0]).unwrap()
}
fn document(n: u8, k: u8) -> Document {
    let mut d = Document::new(id(n));
    d.payload = vec![0, n, k].into();
    let mut text = words(["café", "猫", "🌸", "common"]);
    if k % 2 == 1 {
        text[1].position = 0;
    }
    if k % 3 == 1 {
        text.extend(words(["猫", "common"]).into_iter().map(|mut t| {
            t.position += 4;
            t
        }));
    }
    d.text.insert("body".into(), text);
    if k.is_multiple_of(3) {
        d.text.insert(NAME.into(), words(["猫", "café"]));
    }
    for value in ["one", if k % 2 == 1 { "猫.\n" } else { "other" }] {
        d.terms.insert((NAME.into(), value.into()));
    }
    if k % 4 != 1 {
        d.ints.insert((NAME.into(), i64::from(k % 4) - 1));
        d.ints.insert((NAME.into(), 7));
    }
    d.ints.insert(("n%2E%5C%25".into(), i64::MAX));
    d
}
fn setup<E: Engine + Default>(docs: &[Document], chunk: usize) -> (SegmentStore<E>, Root) {
    let store = SegmentStore::with_engine(MemoryCas::default().into_dyn(), 1 << 20, E::default());
    let mut r = store.create(Schema::new(["body", NAME]).unwrap()).unwrap();
    for group in docs.chunks(chunk) {
        r = store
            .append(
                r,
                &Batch {
                    add: group.to_vec(),
                    ..Batch::default()
                },
            )
            .unwrap();
    }
    (store, r)
}
fn queries() -> Vec<Query> {
    let word = Query::Word {
        field: "body".into(),
        word: "猫".into(),
    };
    let term = Query::Term {
        name: NAME.into(),
        value: "other".into(),
    };
    let prefix = Query::WordPrefix {
        field: NAME.into(),
        prefix: "猫".into(),
    };
    vec![
        Query::All(vec![]),
        Query::Any(vec![]),
        Query::Id(id(2)),
        word.clone(),
        term.clone(),
        prefix.clone(),
        Query::TermPrefix {
            name: NAME.into(),
            prefix: "猫.".into(),
        },
        Query::WordPrefix {
            field: "body".into(),
            prefix: "".into(),
        },
        Query::Phrase {
            field: "body".into(),
            words: vec!["café".into(), "猫".into()],
        },
        Query::Phrase {
            field: "body".into(),
            words: vec!["🌸".into()],
        },
        Query::Int {
            name: NAME.into(),
            range: (Excluded(-1), Included(2)),
        },
        Query::Int {
            name: NAME.into(),
            range: (Unbounded, Unbounded),
        },
        Query::Int {
            name: "absent".into(),
            range: (Unbounded, Excluded(2)),
        },
        Query::Int {
            name: "n%2E%5C%25".into(),
            range: (Included(i64::MAX), Unbounded),
        },
        Query::Int {
            name: NAME.into(),
            range: (Excluded(i64::MAX), Unbounded),
        },
        Query::Not(Box::new(term.clone())),
        Query::Boost(Box::new(prefix.clone()), 3.0),
        Query::Any(vec![term.clone(), prefix.clone(), word.clone()]),
        Query::All(vec![
            word,
            Query::Not(Box::new(Query::Any(vec![term, prefix]))),
        ]),
    ]
}
fn compare<E: Engine + Default>(
    index: &Snapshot<E>,
    scan: &Snapshot<Scan>,
    query: &Query,
    order: &[Sort],
    page: usize,
) {
    let expected = scan.search(query, order, usize::MAX, None).unwrap();
    let all = index.search(query, order, usize::MAX, None).unwrap();
    assert_eq!(all, expected, "{query:?} {order:?}");
    let mut actual = Vec::<Hit>::new();
    loop {
        let next = index
            .search(query, order, page, actual.last().map(|h| &h.position))
            .unwrap();
        if next.is_empty() {
            break;
        }
        assert!(next.len() <= page);
        actual.extend(next);
        assert!(actual.len() <= expected.len());
    }
    assert_eq!(actual, expected, "pages {query:?} {order:?}");
}
const EAGER: Policy = Policy {
    fanout: 2,
    floor_bytes: 1 << 20,
    max_bytes: 1 << 25,
    max_deleted_percent: 0,
};
fn contract<E: Engine + Default>() {
    let docs: Vec<_> = (0..16).map(|n| document(n, n)).collect();
    let (store, root) = setup::<E>(&docs, 4);
    let (scan, sr) = setup::<Scan>(&docs, 16);
    let reference = scan.open(sr).unwrap();
    let split = store.open(root).unwrap();
    let merged = store
        .open(store.compact(root, &EAGER).unwrap().unwrap())
        .unwrap();
    for query in queries() {
        for order in [
            vec![],
            vec![Sort::Asc(NAME.into())],
            vec![Sort::Desc(NAME.into()), Sort::Score],
            vec![Sort::Score, Sort::Asc(NAME.into())],
        ] {
            for s in [&split, &merged] {
                compare(s, &reference, &query, &order, 3);
            }
        }
        let batch = Batch {
            delete: vec![query],
            add: vec![],
        };
        let deleted = store.append(root, &batch).unwrap();
        let expected = scan.open(scan.append(sr, &batch).unwrap()).unwrap();
        let all = Query::All(vec![]);
        compare(&store.open(deleted).unwrap(), &expected, &all, &[], 5);
        let compact = store.compact(deleted, &EAGER).unwrap().unwrap();
        compare(&store.open(compact).unwrap(), &expected, &all, &[], 5);
    }
    // Drop earlier deletes, then carry a racing replacement and later deletes across the merge.
    let early = store
        .append(
            root,
            &Batch {
                delete: vec![Query::Id(id(0))],
                ..Batch::default()
            },
        )
        .unwrap();
    let merge = store.merge(early, &EAGER).unwrap().unwrap();
    let later = store
        .append(
            early,
            &Batch {
                delete: vec![Query::Id(id(9))],
                add: vec![document(3, 45), document(20, 0)],
            },
        )
        .unwrap();
    let landed = store.apply(later, &merge).unwrap().unwrap();
    assert!(store.apply(landed, &merge).unwrap().is_none());
    for q in queries() {
        let search = |r| {
            store
                .open(r)
                .unwrap()
                .search(&q, &[], usize::MAX, None)
                .unwrap()
        };
        assert_eq!(search(later), search(landed));
    }
}
#[test]
fn engines_match() {
    contract::<DefaultEngine>();
    contract::<Scan>();
}
proptest! {
    #![proptest_config(ProptestConfig::with_cases(80))]
    #[test]
    fn generated_pages(
        values in prop::collection::vec(any::<u8>(), 0..30),
        width in 1..10usize, page in 1..8usize,
        which in any::<prop::sample::Index>(),
        sorts in prop::collection::vec(0..3, 0..4),
        lo in -9..9i64, hi in -9..9i64,
    ) {
        let docs: Vec<_> = (0..).zip(values).map(|(n,k)| document(n,k)).collect();
        let (a,r) = setup::<DefaultEngine>(&docs,width);
        let (b,t) = setup::<Scan>(&docs,30);
        let qs = queries();
        let q = Query::Any(vec![
            qs[which.index(qs.len())].clone(),
            Query::Int { name: NAME.into(), range: (Included(lo), Excluded(hi)) },
        ]);
        let order: Vec<_> = sorts.into_iter().map(|s| match s {
            0 => Sort::Asc(NAME.into()),
            1 => Sort::Desc(NAME.into()),
            _ => Sort::Score,
        }).collect();
        compare(&a.open(r).unwrap(), &b.open(t).unwrap(), &q, &order, page);
    }
}

#[test]
fn sparse_positions_and_large_replacement_batches() {
    let mut docs: Vec<_> = (0..120).map(|n| document(n, n)).collect();
    let mut tokens = words(["a", "b", "c"]);
    tokens[1].position = u32::MAX - 1;
    tokens[2].position = u32::MAX;
    docs[0].text.insert("body".into(), tokens);
    let (store, root) = setup::<DefaultEngine>(&docs, 40);
    let snapshot = store.open(root).unwrap();
    for (a, b, count) in [("a", "b", 0), ("b", "c", 1)] {
        let q = Query::Phrase {
            field: "body".into(),
            words: vec![a.into(), b.into()],
        };
        assert_eq!(snapshot.search(&q, &[], 10, None).unwrap().len(), count);
    }
    // Reverse ID order in each segment forces later score ties to displace earlier hits.
    let q = Query::WordPrefix {
        field: "body".into(),
        prefix: "".into(),
    };
    let (scan, sr) = setup::<Scan>(&docs, 120);
    compare(&snapshot, &scan.open(sr).unwrap(), &q, &[Sort::Score], 5);
    let r = store
        .append(
            root,
            &Batch {
                add: docs,
                delete: vec![],
            },
        )
        .unwrap();
    let results = store
        .open(r)
        .unwrap()
        .search(&q, &[], usize::MAX, None)
        .unwrap();
    assert_eq!(results.len(), 120);
}

#[test]
fn boolean_scores_do_not_depend_on_local_term_frequencies() {
    // The rarest term changes from segment to segment. Adding three f32
    // scores in rarity order can break ties differently after a merge.
    let mut seed = 0u32;
    let terms = ["one", "two", "three", "four", "five"];
    let docs: Vec<_> = (0..120)
        .map(|n| {
            let mut d = Document::new(id(n));
            let text = words((0..(n % 15) + 6).map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                terms[(seed >> 16) as usize % terms.len()]
            }));
            d.text.insert("body".into(), text);
            d
        })
        .collect();
    let (store, root) = setup::<DefaultEngine>(&docs, 20);
    let split = store.open(root).unwrap();
    let merged = store
        .open(store.compact(root, &EAGER).unwrap().unwrap())
        .unwrap();
    let (scan, sr) = setup::<Scan>(&docs, docs.len());
    let reference = scan.open(sr).unwrap();
    let qs: Vec<_> = terms[..3]
        .iter()
        .map(|word| Query::Word {
            field: "body".into(),
            word: (*word).into(),
        })
        .collect();
    for q in [Query::All(qs.clone()), Query::Any(qs)] {
        for snapshot in [&split, &merged] {
            compare(snapshot, &reference, &q, &[Sort::Score], 7);
        }
    }
}

#[test]
fn engine_settings_change_bytes_but_not_answers() {
    let cas = MemoryCas::default().into_dyn();
    let store = |engine| SegmentStore::with_engine(cas.clone(), 0, engine);
    let base = DefaultEngine::default();
    let docs: Vec<_> = (0..60)
        .map(|n| {
            let mut d = document(n, n);
            d.payload = format!("payload {n} ").repeat(50).into();
            d
        })
        .collect();
    let build = |engine| {
        let store = store(engine);
        let empty = store.create(Schema::new(["body", NAME]).unwrap()).unwrap();
        docs.chunks(30).fold(empty, |root, docs| {
            let add = docs.to_vec();
            let batch = Batch {
                add,
                ..Batch::default()
            };
            store.append(root, &batch).unwrap()
        })
    };
    let answers = |engine, root| {
        let snapshot = store(engine).open(root).unwrap();
        let all = |q| snapshot.search(&q, &[Sort::Score], 60, None).unwrap();
        queries().into_iter().map(all).collect::<Vec<_>>()
    };
    let root = build(base);
    let expected = answers(base, root);
    // The first two only affect memory. The others are part of a segment's bytes.
    for (same, engine) in [
        (
            true,
            DefaultEngine {
                writer_bytes: DefaultEngine::MIN_WRITER_BYTES,
                ..base
            },
        ),
        (
            true,
            DefaultEngine {
                cached_blocks: 0,
                ..base
            },
        ),
        (
            false,
            DefaultEngine {
                compression_level: 19,
                ..base
            },
        ),
        (
            false,
            DefaultEngine {
                block_bytes: 0,
                ..base
            },
        ),
    ] {
        let other = build(engine);
        assert_eq!(other == root, same, "{engine:?}");
        assert_eq!(answers(base, other), expected);
        // An index can change its settings: these merge segments that the default wrote.
        let merged = store(engine).compact(root, &EAGER).unwrap().unwrap();
        assert_eq!(store(engine).blocks(merged).unwrap().len(), 2);
        assert_eq!(answers(base, merged), expected);
    }
}

#[test]
fn settings_out_of_range_are_refused() {
    let base = DefaultEngine::default();
    for engine in [
        DefaultEngine {
            writer_bytes: DefaultEngine::MIN_WRITER_BYTES - 1,
            ..base
        },
        DefaultEngine {
            compression_level: 0,
            ..base
        },
        DefaultEngine {
            compression_level: 23,
            ..base
        },
    ] {
        let store = SegmentStore::with_engine(MemoryCas::default().into_dyn(), 0, engine);
        let root = store.create(Schema::new(["body", NAME]).unwrap()).unwrap();
        let add = vec![document(0, 0)];
        let batch = Batch {
            add,
            ..Batch::default()
        };
        assert!(matches!(
            store.append(root, &batch),
            Err(Error::Input { .. })
        ));
    }
    let (store, root) = setup::<DefaultEngine>(&[document(0, 0)], 1);
    for policy in [
        Policy {
            fanout: 1,
            ..Policy::default()
        },
        Policy {
            max_deleted_percent: 101,
            ..Policy::default()
        },
    ] {
        assert!(matches!(
            store.merge(root, &policy),
            Err(Error::Input { .. })
        ));
    }
}
