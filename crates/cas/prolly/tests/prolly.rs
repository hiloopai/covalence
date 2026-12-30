use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{Bound, RangeBounds},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::{
    Arena, BranchPack, Change, Edit, Error, Layout, LexiconLayout, LexiconTree, Map, Node,
    PackBranch,
};
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, GetExt, Op, Put, ready,
};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Cid32, Codec, HashFn, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use proptest::prelude::*;

type Model = BTreeMap<Bytes, Value>;

/// Short keys from a small alphabet, so maps share keys and prefixes.
fn key() -> impl Strategy<Value = Bytes> {
    prop::collection::vec(0..64u8, 1..4).prop_map(Bytes::from)
}

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        (0..10i64).prop_map(Value::Integer),
        (0..1000u32).prop_map(|i| Value::String(format!("v{i}"))),
        key().prop_map(Value::Bytes),
    ]
}

fn model(max: usize) -> impl Strategy<Value = Model> {
    prop::collection::btree_map(key(), value(), 0..max)
}

/// Sorted, distinct edits; `None` removes.
fn edits(max: usize) -> impl Strategy<Value = Vec<Edit>> {
    prop::collection::btree_map(key(), prop::option::of(value()), 0..max).prop_map(|edits| {
        edits
            .into_iter()
            .map(|(key, value)| match value {
                Some(value) => Edit::Insert(key, value),
                None => Edit::Remove(key),
            })
            .collect()
    })
}

fn edited(model: &Model, edits: &[Edit]) -> Model {
    let mut model = model.clone();
    for edit in edits {
        match edit {
            Edit::Insert(key, value) => model.insert(key.clone(), value.clone()),
            Edit::Remove(key) => model.remove(key),
        };
    }
    model
}

fn build(cas: &Arc<impl Cas + 'static>, model: &Model) -> Map {
    Map::build(cas.clone(), model.clone()).unwrap()
}

/// Check every read of `map` at `key` and `end` against `model`.
fn check(map: &Map, model: &Model, key: &Bytes, end: &Bytes) {
    map.verify().unwrap();
    assert_eq!(map.len().unwrap(), model.len() as u64);
    assert_eq!(map.is_empty(), model.is_empty());
    let all: Model = map.range(..).unwrap().map(Result::unwrap).collect();
    assert_eq!(&all, model);
    assert_eq!(map.get(key).unwrap().as_ref(), model.get(key));
    let rank = map.rank(key).unwrap();
    assert_eq!(rank, model.range(..key.clone()).count() as u64);
    let found = map.nth(rank).unwrap();
    assert_eq!(
        found.as_ref().map(|(k, v)| (k, v)),
        model.iter().nth(rank as usize)
    );
    assert_eq!(map.nth(model.len() as u64).unwrap(), None);
    for bounds in [
        (Bound::Included(key), Bound::Excluded(end)),
        (Bound::Excluded(key), Bound::Included(end)),
        (Bound::Unbounded, Bound::Included(end)),
    ] {
        let byte_bounds = (bounds.0.map(|k| &k[..]), bounds.1.map(|k| &k[..]));
        let got: Vec<_> = map
            .range(byte_bounds)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let want: Vec<_> = model
            .iter()
            .filter(|(k, _)| (bounds.0.cloned(), bounds.1.cloned()).contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(got, want);
    }
}

/// Edits taking `old` to `new`.
fn edits_of(old: &Model, new: &Model) -> Vec<Edit> {
    changes(old, new)
        .into_iter()
        .map(|change| match change.new {
            Some(value) => Edit::Insert(change.key, value),
            None => Edit::Remove(change.key),
        })
        .collect()
}

fn changes(old: &Model, new: &Model) -> Vec<Change> {
    let keys: BTreeSet<&Bytes> = old.keys().chain(new.keys()).collect();
    keys.into_iter()
        .filter(|key| old.get(*key) != new.get(*key))
        .map(|key| Change {
            key: key.clone(),
            old: old.get(key).cloned(),
            new: new.get(key).cloned(),
        })
        .collect()
}

/// The resolver the union tests use: both values, ours first.
fn both(_: &Bytes, ours: Value, theirs: Value) -> Value {
    Value::List(vec![ours, theirs])
}

fn union_model(ours: &Model, theirs: &Model) -> Model {
    let mut union = ours.clone();
    for (key, value) in theirs {
        let merged = match union.remove(key) {
            Some(ours) if ours != *value => both(key, ours, value.clone()),
            _ => value.clone(),
        };
        union.insert(key.clone(), merged);
    }
    union
}

/// A small deterministic shuffle, seeded by the test case.
fn shuffle<T>(items: &mut [T], mut seed: u64) {
    for i in (1..items.len()).rev() {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        items.swap(i, (seed >> 33) as usize % (i + 1));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn matches_btreemap(
        model in prop_oneof![model(20), model(3000)],
        edits in prop_oneof![edits(5), edits(300)],
        key in key(),
        end in key(),
    ) {
        let cas = Arc::new(MemoryCas::default());
        let map = build(&cas, &model);
        check(&map, &model, &key, &end);
        let new_model = edited(&model, &edits);
        let new = map.apply(edits).unwrap();
        check(&new, &new_model, &key, &end);
        prop_assert_eq!(new.root(), build(&cas, &new_model).root());
        prop_assert_eq!(map.diff(&new).unwrap(), changes(&model, &new_model));
        prop_assert_eq!(new.diff(&map).unwrap(), changes(&new_model, &model));
    }

    #[test]
    fn canonical_whatever_the_edit_order(
        model in model(3000),
        edits in edits(400),
        batch in prop::collection::vec(0..8usize, 400),
    ) {
        let cas = Arc::new(MemoryCas::default());
        let want = build(&cas, &edited(&model, &edits));
        let mut batches = vec![Vec::new(); 8];
        for (edit, i) in edits.iter().cloned().zip(batch) {
            batches[i].push(edit);
        }
        let mut map = build(&cas, &model);
        for batch in batches {
            map = map.apply(batch.clone()).unwrap();
        }
        prop_assert_eq!(map.root(), want.root());
        let undo = edits_of(&edited(&model, &edits), &model);
        prop_assert_eq!(map.apply(undo).unwrap().root(), build(&cas, &model).root());
    }

    /// Building, inserting one entry at a time in any order, and any history
    /// of single inserts and removes give the same root, which verifies.
    #[test]
    fn canonical_whatever_the_history(
        model in model(600),
        noise in edits(200),
        seed in any::<u64>(),
    ) {
        let cas = Arc::new(MemoryCas::default());
        let want = build(&cas, &model);
        want.verify().unwrap();

        let mut entries: Vec<_> = model.clone().into_iter().collect();
        shuffle(&mut entries, seed);
        let mut map = Map::empty(cas.clone()).unwrap();
        for (key, value) in entries {
            map = map.insert(key, value).unwrap();
        }
        prop_assert_eq!(map.root(), want.root());

        // Random single edits, then single edits back to `model`, all in
        // shuffled order.
        let mut history: Vec<_> = noise.into_iter().chain(edits_of(&Model::new(), &model)).collect();
        shuffle(&mut history, seed ^ 1);
        let (mut map, mut now) = (Map::empty(cas.clone()).unwrap(), Model::new());
        for edit in history {
            now = edited(&now, std::slice::from_ref(&edit));
            map = map.apply([edit]).unwrap();
        }
        map.verify().unwrap();
        let mut back = edits_of(&now, &model);
        shuffle(&mut back, seed ^ 2);
        for edit in back {
            map = map.apply([edit]).unwrap();
        }
        prop_assert_eq!(map.root(), want.root());
    }

    /// Union and diff of two edits of one map, which share most subtrees,
    /// match the model and give canonical maps.
    #[test]
    fn union_and_diff(
        base in prop_oneof![model(50), model(3000)],
        ours in edits(200),
        theirs in edits(200),
    ) {
        let cas = Arc::new(MemoryCas::default());
        let base = build(&cas, &base);
        let (ours_model, theirs_model) = {
            let all: Model = base.range(..).unwrap().map(Result::unwrap).collect();
            (edited(&all, &ours), edited(&all, &theirs))
        };
        let ours = base.apply(ours).unwrap();
        let theirs = base.apply(theirs).unwrap();
        prop_assert_eq!(ours.diff(&theirs).unwrap(), changes(&ours_model, &theirs_model));
        let union = ours.union(&theirs, both).unwrap();
        let want = union_model(&ours_model, &theirs_model);
        prop_assert_eq!(union.root(), build(&cas, &want).root());
        union.verify().unwrap();
        prop_assert_eq!(ours.union(&ours, both).unwrap().root(), ours.root());
    }

    /// `diff_iter` yields the changes `diff` returns, which are the model's:
    /// between unrelated maps, and between a map and an edit of it, which
    /// share most subtrees.
    #[test]
    fn diff_iter_matches_diff(
        ours in prop_oneof![model(20), model(3000)],
        theirs in prop_oneof![model(20), model(3000)],
        edits in prop_oneof![edits(5), edits(300)],
    ) {
        let cas = Arc::new(MemoryCas::default());
        let map = build(&cas, &ours);
        let edited_model = edited(&ours, &edits);
        let maps = [
            (&ours, map.clone()),
            (&theirs, build(&cas, &theirs)),
            (&edited_model, map.apply(edits).unwrap()),
        ];
        for (old_model, old) in &maps {
            for (new_model, new) in &maps {
                let scanned = old.scan_diff(new).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
                let mut diff = old.diff_iter(new).unwrap();
                let got: Vec<Change> = diff.by_ref().map(Result::unwrap).collect();
                prop_assert!(diff.next().is_none());
                prop_assert_eq!(&got, &scanned);
                prop_assert_eq!(&got, &old.diff(new).unwrap());
                prop_assert_eq!(got, changes(old_model, new_model));
            }
        }
    }
}

/// Union reads `other` from its own store and writes to this map's.
#[test]
fn union_across_stores() {
    let (ours_cas, theirs_cas) = (
        Arc::new(MemoryCas::default()),
        Arc::new(MemoryCas::default()),
    );
    let key = |i: u64| Bytes::from(format!("key{i:05}"));
    let ours: Model = (0..3000).map(|i| (key(i), Value::Integer(1))).collect();
    let theirs: Model = (2000..5000).map(|i| (key(i), Value::Integer(2))).collect();
    let union = build(&ours_cas, &ours)
        .union(&build(&theirs_cas, &theirs), both)
        .unwrap();
    union.verify().unwrap();
    let want = union_model(&ours, &theirs);
    assert_eq!(
        union.root(),
        build(&Arc::new(MemoryCas::default()), &want).root()
    );
}

#[test]
fn one_entry_at_a_time() {
    let cas = Arc::new(MemoryCas::default());
    let key = |i: u64| Bytes::from(format!("{:08}", i.wrapping_mul(0x9e37_79b9) % 100_000_000));
    let model: Model = (0..1500).map(|i| (key(i), Value::Null)).collect();
    let mut map = Map::empty(cas.clone()).unwrap();
    for i in 0..1500 {
        map = map.insert(key(i), Value::Null).unwrap();
    }
    assert_eq!(map.root(), build(&cas, &model).root());
    for i in (0..1500).rev() {
        map = map.remove(key(i)).unwrap();
    }
    assert!(map.is_empty());
}

/// Whether `key` ends a node of `level` that holds at least 2 items.
fn ends(level: u8, key: &[u8]) -> bool {
    let digest = HashFn::Blake3.digest(&[&[level], key].concat());
    u32::from_be_bytes(digest[..4].try_into().unwrap()) < 1 << 26
}

/// The first key `{prefix}{i}` that ends a node of `level`, or does not.
fn key_at(prefix: &str, level: u8, boundary: bool) -> String {
    (0..)
        .map(|i| format!("{prefix}{i}"))
        .find(|key| ends(level, key.as_bytes()) == boundary)
        .unwrap()
}

/// Keys that never end a leaf by hash.
fn quiet_keys(n: usize) -> Model {
    (0u32..)
        .map(|i| Bytes::from(i.to_be_bytes().to_vec()))
        .filter(|key| !ends(0, key))
        .take(n)
        .map(|key| (key, Value::Null))
        .collect()
}

/// Leaves that end at the maximum width.
#[test]
fn full_width_leaves() {
    let cas = Arc::new(MemoryCas::default());
    let model = quiet_keys(3000);
    let map = build(&cas, &model);
    let edits: Vec<_> = model
        .keys()
        .step_by(7)
        .map(|k| Edit::Remove(k.clone()))
        .collect();
    let new_model = edited(&model, &edits);
    let new = map.apply(edits).unwrap();
    assert_eq!(new.root(), build(&cas, &new_model).root());
    check(
        &new,
        &new_model,
        &Bytes::from_static(&[0, 0, 1]),
        &Bytes::from_static(&[0, 0, 9]),
    );
}

/// A boundary key does not end a node of one item.
#[test]
fn min_width_two() {
    let cas = Arc::new(MemoryCas::default());
    let boundary = key_at("", 0, true);
    let map = Map::build(
        cas.clone(),
        [(boundary.into(), Value::Null), ("z".into(), Value::Null)],
    )
    .unwrap();
    let fact = cas.get_fact(&Cid32::from(map.root())).unwrap().unwrap();
    let Value::Map(record) = Value::decode(fact.bytes()).unwrap() else {
        panic!("not a record");
    };
    assert_eq!(record["$type"], Value::String("vc.cov.prolly.leaf".into()));
}

/// The root of a fixed map, pinned so that a change to how trees are built
/// shows up.
#[test]
fn golden_root() {
    let cas = Arc::new(MemoryCas::default());
    let model: Model = (0..2000)
        .map(|i| (Bytes::from(format!("key{i:05}")), Value::Integer(i)))
        .collect();
    assert_eq!(
        build(&cas, &model).root().to_string(),
        "bafyr4idaucrnpulmucff2ca3xvtw6uj74fh24sp3fjzhlhyrgblcanwfku"
    );
}

#[test]
fn lexicon_opens_and_rebuilds_original_blocks() {
    // The original writer emitted the root, its two leaves, and the empty leaf.
    let blocks: [(&str, &[u8]); 4] = [
        (
            "bafyr4iapjmb6hogfnfk7ewj2auehfb7zbpueowewuvqhai2jryzu7cm53u",
            b"\xa2e$typetvc.cov.prolly.branchhchildren\x82\x83Aa\x02\xd8*X%\x00\x01\
             q\x1e\x20\xc0\x807I\x82\x8d\xc6\xb4d5[\x8bla\xb6\x9f\xe0\xb7W\x12}\
             \xa7Q\x83$e\xb0\x87\xa4_\xe1\x0e\x83Az\x01\xd8*X%\x00\x01q\x1e\x20\
             \x8aE$j\x91\xb9\xff\xd4\x07~\x8f\xe8\xf48\x14d0\x1a\x8c|ka\xc8qs\x99\
             \xff\x8fi\xfa]G",
        ),
        (
            "bafyr4igaqa3utauny22gink3rnwgdnu74c3voet5u5iygjdfwcd2ix7bby",
            b"\xa2e$typervc.cov.prolly.leafgentries\x82\x82Aa\x07\x82Db066\xf6",
        ),
        (
            "bafyr4iekiusgvenz77kao7up5d2dqfdeganiy7dlmhehc44z76hwt6s5i4",
            b"\xa2e$typervc.cov.prolly.leafgentries\x81\x82Azdlast",
        ),
        (
            "bafyr4igwxhvnbxoq5v24u6xmxozyk7xltf2gl6jdoycjlz7mmvfmfe3tie",
            b"\xa2e$typervc.cov.prolly.leafgentries\x80",
        ),
    ];
    let original = MemoryCas::default().into_dyn();
    for (cid, bytes) in blocks {
        let cid: Cid<Bdasl> = cid.parse().unwrap();
        assert!(
            original
                .put(Bytes::from_static(bytes))
                .unwrap()
                .same_multihash(&cid.into())
        );
    }

    let entries = [
        (Bytes::from("a"), Value::Integer(7)),
        (Bytes::from("b066"), Value::Null),
        (Bytes::from("z"), Value::String("last".into())),
    ];
    let root = blocks[0].0.parse().unwrap();
    let empty = blocks[3].0.parse().unwrap();
    let Some(Node::Branch(children)) = LexiconLayout::decode(Value::decode(blocks[0].1).unwrap())
    else {
        panic!("fixture root must be a branch");
    };
    let pack = BranchPack::encode(&[PackBranch {
        children: &children,
        parent_or_base: None,
    }])
    .unwrap();
    let restored = BranchPack::decode(&pack).unwrap().pop().unwrap();
    let wire = LexiconLayout::encode(&Node::Branch(restored))
        .unwrap()
        .encode()
        .unwrap();
    assert_eq!(wire, blocks[0].1);
    assert_eq!(Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &wire), root);
    let opened = LexiconTree::open(original, root);
    opened.verify().unwrap();
    assert!(opened.at(empty).is_empty());
    assert_eq!(
        opened
            .range(..)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        entries
    );
    let edited = opened
        .remove("z".into())
        .unwrap()
        .insert(entries[2].0.clone(), entries[2].1.clone())
        .unwrap();
    assert_eq!(edited.root(), root);

    let fresh = MemoryCas::default().into_dyn();
    let arena = Arena::<LexiconLayout>::new(fresh.clone());
    assert_eq!(arena.map_cid(entries.clone()).unwrap(), root);
    assert_eq!(
        LexiconTree::build(fresh.clone(), entries).unwrap().root(),
        root
    );
    assert_eq!(LexiconTree::empty(fresh.clone()).unwrap().root(), empty);
    for (cid, bytes) in blocks {
        let fact = fresh
            .get_fact(&cid.parse::<Cid32>().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(fact.bytes().as_ref(), bytes);
    }
}

/// Keys out of order are an error, also across a leaf closed at the maximum
/// width, and no map is returned.
#[test]
fn rejects_unsorted_keys() {
    let cas = Arc::new(MemoryCas::default());
    let mut entries: Vec<_> = quiet_keys(1025).into_iter().collect();
    let repeated = entries[1023].clone();
    entries[1024] = repeated.clone();
    assert!(matches!(
        Map::build(cas.clone(), entries),
        Err(Error::Unsorted { key }) if key == repeated.0
    ));
    let map = Map::empty(cas.clone()).unwrap();
    let edits = [Edit::Remove("b".into()), Edit::Remove("a".into())];
    assert!(matches!(map.apply(edits), Err(Error::Unsorted { key }) if key == "a"));
    let edits = [Edit::Remove("a".into()), Edit::Remove("a".into())];
    assert!(matches!(map.apply(edits), Err(Error::Unsorted { .. })));
}

/// Counts reads and puts, and can fail reads or a specific put.
#[derive(Default)]
struct Counting {
    cas: MemoryCas,
    reads: AtomicUsize,
    puts: AtomicUsize,
    fail_reads: AtomicBool,
    fail_put: AtomicUsize,
    lost: Vec<Cid32>,
}

impl Counting {
    fn take(&self) -> (usize, usize) {
        (self.reads.swap(0, Relaxed), self.puts.swap(0, Relaxed))
    }
}

impl Get for Counting {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.reads.fetch_add(1, Relaxed);
        if self.fail_reads.load(Relaxed) {
            return Err(Op::Get.unsupported());
        }
        if self.lost.contains(key) {
            return Ok(None);
        }
        self.cas.get_unchecked(key)
    }
}

impl AsyncGet for Counting {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Counting {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        let attempt = self.puts.fetch_add(1, Relaxed) + 1;
        if attempt == self.fail_put.load(Relaxed) {
            return Err(Op::Put.unsupported());
        }
        self.cas.put(bytes)
    }
}

impl AsyncPut for Counting {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Counting {}

#[test]
fn read_through_checks_store_again_on_compact_branch_hit() {
    let store = Arc::new(Counting::default());
    let built = LexiconTree::build(
        store.clone(),
        (0..2000).map(|i| (Bytes::from(format!("key{i:05}")), Value::Integer(i))),
    )
    .unwrap();
    let tree = LexiconTree::open_read_through(store.clone(), built.root());
    let mut keys = 0;
    tree.visit_root::<Error>(|_, value| {
        assert!(value.is_none());
        keys += 1;
        Ok(())
    })
    .unwrap();
    assert!(keys >= 2);

    store.fail_reads.store(true, Relaxed);
    store.take();
    assert!(matches!(
        tree.visit_root::<Error>(|_, _| panic!("read was denied")),
        Err(Error::Cas { .. })
    ));
    assert_eq!(store.take(), (1, 0));
    store.fail_reads.store(false, Relaxed);
    assert_eq!(tree.get(b"key00042").unwrap(), Some(Value::Integer(42)));
}

#[test]
fn arena_build_paths_share_roots_and_only_insert_allocates() {
    let cas = Arc::new(Counting::default());
    let mut arena = Arena::<LexiconLayout>::new(cas.clone());
    let mut other = Arena::<LexiconLayout>::new(MemoryCas::default().into_dyn());
    let inputs = [
        Vec::new(),
        vec![("a".into(), Value::Null)],
        (0..2000)
            .map(|i| (Bytes::from(format!("key{i:05}")), Value::Integer(i)))
            .collect(),
    ];
    for entries in inputs {
        let next = other.insert_map([]).unwrap();
        let want = LexiconTree::build(MemoryCas::default().into_dyn(), entries.clone())
            .unwrap()
            .root();

        cas.fail_put.store(1, Relaxed);
        assert_eq!(arena.map_cid(entries.clone()).unwrap(), want);
        assert_eq!(cas.take(), (0, 0));
        assert!(matches!(
            arena.insert_map(entries.clone()),
            Err(Error::Cas { .. })
        ));
        cas.take();
        cas.fail_put.store(0, Relaxed);

        assert_eq!(arena.store_map(entries.clone()).unwrap(), want);
        LexiconTree::open(cas.clone(), want).verify().unwrap();
        // The other arena's next index is still out of range here.
        cas.take();
        assert!(matches!(arena.get(next), Err(Error::InvalidMapId)));
        assert!(matches!(
            arena.apply(next, [Edit::Remove("a".into())]),
            Err(Error::InvalidMapId)
        ));
        assert_eq!(cas.take(), (0, 0));
        let id = arena.insert_map(entries).unwrap();
        cas.take();
        assert_eq!(arena.get(id).unwrap().root(), want);
        assert_eq!(arena.get(next).unwrap().root(), want);
        assert_eq!(cas.take(), (0, 0));
    }
}

#[test]
fn arena_build_paths_report_the_same_input_errors() {
    let cas = Arc::new(Counting::default());
    let mut arena = Arena::<LexiconLayout>::new(cas.clone());
    let mut deep = Value::Null;
    for _ in 0..covalence_lib_dasl::MAX_DEPTH {
        deep = Value::List(vec![deep]);
    }
    for entries in [
        vec![("a".into(), Value::Null), ("a".into(), Value::Null)],
        vec![("a".into(), deep)],
    ] {
        let want = LexiconTree::build(cas.clone(), entries.clone())
            .unwrap_err()
            .to_string();
        cas.take();
        assert_eq!(
            arena.map_cid(entries.clone()).unwrap_err().to_string(),
            want
        );
        assert_eq!(cas.take(), (0, 0));
        assert_eq!(
            arena.store_map(entries.clone()).unwrap_err().to_string(),
            want
        );
        assert_eq!(arena.insert_map(entries).unwrap_err().to_string(), want);
    }
}

#[test]
fn arena_shares_decoded_nodes_between_distinct_roots() {
    let cas = Arc::new(Counting::default());
    let mut arena = Arena::<LexiconLayout>::new(cas.clone());
    // b066 ends the first leaf, which is identical in both maps.
    let entries = |z| {
        [
            ("a".into(), Value::Null),
            ("b066".into(), Value::Null),
            ("z".into(), Value::Integer(z)),
        ]
    };
    let first = arena.insert_map(entries(1)).unwrap();
    let second = arena.insert_map(entries(2)).unwrap();
    let (first, second) = (arena.get(first).unwrap(), arena.get(second).unwrap());
    assert_ne!(first.root(), second.root());
    cas.take();
    assert_eq!(first.get(b"a").unwrap(), Some(Value::Null));
    assert_eq!(cas.take(), (1, 0));
    assert_eq!(second.get(b"a").unwrap(), Some(Value::Null));
    assert_eq!(cas.take(), (0, 0));
    assert_eq!(second.get(b"z").unwrap(), Some(Value::Integer(2)));
}

#[test]
fn arena_apply_updates_one_slot_and_preserves_snapshots() {
    let cas = Arc::new(Counting::default());
    let mut arena = Arena::<LexiconLayout>::new(cas.clone());
    let entries = |a, z| {
        [
            ("a".into(), Value::Integer(a)),
            ("b066".into(), Value::Null),
            ("z".into(), Value::Integer(z)),
        ]
    };
    let id = arena.insert_map(entries(1, 2)).unwrap();
    let sibling = arena.insert_map(entries(1, 2)).unwrap();
    assert_ne!(id, sibling);
    let snapshot = arena.get(id).unwrap();
    snapshot.verify().unwrap();
    let want = arena.map_cid(entries(3, 4)).unwrap();
    let first_leaf = arena.map_cid(entries(3, 4).into_iter().take(2)).unwrap();
    assert!(!cas.has(&first_leaf.into()).unwrap());
    let edits = || {
        [
            Edit::Insert("a".into(), Value::Integer(3)),
            Edit::Insert("z".into(), Value::Integer(4)),
        ]
    };

    cas.take();
    cas.fail_put.store(2, Relaxed);
    assert!(matches!(arena.apply(id, edits()), Err(Error::Cas { .. })));
    assert_eq!(cas.take().1, 2);
    assert!(cas.has(&first_leaf.into()).unwrap());
    assert_eq!(arena.get(id).unwrap().root(), snapshot.root());

    // The old tree is warm. The rewrite writes all blocks before its first
    // store read, which checks the new root.
    cas.fail_put.store(0, Relaxed);
    cas.fail_reads.store(true, Relaxed);
    assert!(matches!(
        arena.apply(id, edits()),
        Err(Error::Cas {
            source: CasError::Unsupported { op: Op::Get }
        })
    ));
    cas.fail_reads.store(false, Relaxed);
    assert!(cas.has(&want.into()).unwrap());
    assert_eq!(arena.get(id).unwrap().root(), snapshot.root());

    assert_eq!(arena.apply(id, edits()).unwrap(), want);
    assert_eq!(arena.get(id).unwrap().root(), want);
    assert_eq!(arena.get(sibling).unwrap().root(), snapshot.root());
    drop(arena);

    assert_eq!(snapshot.get(b"a").unwrap(), Some(Value::Integer(1)));
    assert_eq!(snapshot.get(b"z").unwrap(), Some(Value::Integer(2)));
    LexiconTree::open(cas.clone(), snapshot.root())
        .verify()
        .unwrap();
    let changed = LexiconTree::open(cas, want);
    changed.verify().unwrap();
    assert_eq!(changed.get(b"a").unwrap(), Some(Value::Integer(3)));
    assert_eq!(changed.get(b"z").unwrap(), Some(Value::Integer(4)));
}

/// Keys blocks by SHA-256, so it cannot find nodes by their CIDs.
#[derive(Default)]
struct Rekeying(MemoryCas);

impl Get for Rekeying {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.0.get_unchecked(key)
    }
}

impl AsyncGet for Rekeying {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Rekeying {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        Ok(Sha256::of(&bytes).into())
    }
}

impl AsyncPut for Rekeying {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Rekeying {}

#[test]
fn stores_must_keep_nodes_by_cid() {
    let cas = Arc::new(Rekeying::default());
    let empty = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &leaf_bytes(&[]));
    assert!(matches!(Map::empty(cas.clone()), Err(Error::Rekeyed { cid }) if cid == empty));
}

/// 100k entries: edits, reads, diffs and unions touch few nodes.
#[test]
fn large_map() {
    let cas = Arc::new(Counting::default());
    let key = |i: u64| Bytes::from(format!("key{i:08}"));
    let n = 100_000;
    let map = Map::build(
        cas.clone(),
        (0..n).map(|i| (key(i), Value::Integer(i as i64))),
    )
    .unwrap();
    let edits = [
        Edit::Remove(key(10)),
        Edit::Insert(key(50_000), Value::Null),
        Edit::Insert("key00070000x".into(), Value::Null),
    ];
    cas.take();
    let new = map.apply(edits).unwrap();
    let (reads, puts) = cas.take();
    assert!(reads <= 20 && puts <= 15, "{reads} reads, {puts} puts");
    assert_eq!(new.len().unwrap(), n);
    cas.take();
    assert_eq!(
        new.nth(69_999).unwrap(),
        Some((key(70_000), Value::Integer(70_000)))
    );
    assert_eq!(new.rank(&key(70_001)).unwrap(), 70_001);
    assert_eq!(new.get(&key(10)).unwrap(), None);
    let (reads, _) = cas.take();
    assert!(reads <= 3 * 4, "{reads} reads");
    assert_eq!(map.diff(&new).unwrap().len(), 3);
    let (reads, _) = cas.take();
    assert!(reads < 30, "{reads} reads");
    let union = map.union(&new, |_, _, theirs| theirs).unwrap();
    let (reads, puts) = cas.take();
    assert!(reads < 50 && puts <= 15, "{reads} reads, {puts} puts");
    assert_eq!(union.len().unwrap(), n + 1);
}

#[test]
fn apply_at_the_end_is_canonical() {
    let cas = Arc::new(MemoryCas::default());
    let model: Model = (0..4092)
        .map(|i| (Bytes::from(format!("2044/{i:05}")), Value::Null))
        .collect();
    let map = build(&cas, &model);
    let edits = [Edit::Remove("2044/00000".into())];
    let map = map.apply(edits.clone()).unwrap();
    assert_eq!(map.root(), build(&cas, &edited(&model, &edits)).root());
}

/// Store `value` under its DRISL CID.
fn put_value(cas: &MemoryCas, value: &Value) -> Cid<Bdasl> {
    let _: Cid32 = cas.put(value.encode().unwrap().into()).unwrap();
    value.cid().unwrap()
}

fn record_value(kind: &str, field: &str, items: Vec<Value>) -> Value {
    let record = [
        ("$type", Value::String(format!("vc.cov.prolly.{kind}"))),
        (field, Value::List(items)),
    ];
    Value::Map(record.map(|(k, v)| (k.to_owned(), v)).into())
}

fn record(cas: &MemoryCas, kind: &str, field: &str, items: Vec<Value>) -> Cid<Bdasl> {
    put_value(cas, &record_value(kind, field, items))
}

fn leaf_value(keys: &[&str]) -> Value {
    let entries = keys
        .iter()
        .map(|key| {
            Value::List(vec![
                Value::Bytes(key.as_bytes().to_vec().into()),
                Value::Null,
            ])
        })
        .collect();
    record_value("leaf", "entries", entries)
}

fn leaf_bytes(keys: &[&str]) -> Vec<u8> {
    leaf_value(keys).encode().unwrap()
}

fn leaf(cas: &MemoryCas, keys: &[&str]) -> Cid<Bdasl> {
    put_value(cas, &leaf_value(keys))
}

fn branch_value(children: &[(&str, i64, Cid<Bdasl>)]) -> Value {
    let children = children
        .iter()
        .map(|(key, count, cid)| {
            Value::List(vec![
                Value::Bytes(key.as_bytes().to_vec().into()),
                Value::Integer(*count),
                Value::Link(*cid),
            ])
        })
        .collect();
    record_value("branch", "children", children)
}

fn branch(cas: &MemoryCas, children: &[(&str, i64, Cid<Bdasl>)]) -> Cid<Bdasl> {
    put_value(cas, &branch_value(children))
}

/// The CID of a node that is not stored.
fn unstored(value: &Value) -> Cid<Bdasl> {
    value.cid().unwrap()
}

/// The first node a read of `root` rejects.
fn malformed(cas: &Arc<MemoryCas>, root: Cid<Bdasl>) -> Option<Cid<Bdasl>> {
    let map = Map::open(cas.clone(), root);
    let scanned = Map::open(cas.clone(), root)
        .scan()
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>());
    let ranged = Map::open(cas.clone(), root)
        .range(..)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>());
    assert_eq!(
        scanned.as_ref().map_err(ToString::to_string),
        ranged.as_ref().map_err(ToString::to_string)
    );
    let reads = [
        map.get(b"b").map(drop),
        map.get(b"d").map(drop),
        map.range(..)
            .and_then(|range| range.collect::<Result<Vec<_>, _>>())
            .map(drop),
        map.verify(),
    ];
    let mut cids = reads.into_iter().filter_map(|read| match read {
        Err(Error::Malformed { cid }) => Some(cid),
        _ => None,
    });
    cids.next()
}

#[test]
fn rejects_other_records() {
    let cas = Arc::new(MemoryCas::default());
    let bad = [
        record(
            &cas,
            "leaf",
            "entries",
            vec![Value::List(vec![Value::Integer(1), Value::Null])],
        ),
        record(&cas, "leaf", "children", vec![]),
        record(&cas, "branch", "children", vec![]),
        // Another field, or none.
        put_value(&cas, &{
            let Value::Map(mut map) = leaf_value(&["a"]) else {
                unreachable!()
            };
            map.insert("extra".into(), Value::Null);
            Value::Map(map)
        }),
        put_value(&cas, &Value::Null),
        Cid::from(Put::<Blake3>::put(&*cas, "raw".into()).unwrap()),
        // A leaf stored under a SHA-256 CID.
        Cid::<Bdasl>::of(Codec::Drisl, HashFn::Sha256, &leaf_bytes(&["a"])),
    ];
    for root in bad {
        let got = Map::open(cas.clone(), root).get(b"a");
        assert!(matches!(got, Err(Error::Malformed { cid }) if cid == root));
    }
    assert_eq!(leaf(&cas, &[]), Map::empty(cas.clone()).unwrap().root());
    let missing = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"missing");
    let got = Map::open(cas.clone(), missing).get(b"a");
    assert!(matches!(got, Err(Error::Missing { cid }) if cid == missing));
}

/// Keys `a < b < c < d` with which `[[a, b], [c, d]]` is canonical: `b` ends
/// a leaf and `c` does not.
fn abcd() -> [String; 4] {
    let (b, c) = (key_at("b", 0, true), key_at("c", 0, false));
    ["a".into(), b, c, "d".into()]
}

/// Trees whose answers would be wrong are rejected where they are read.
#[test]
fn checks_keys_links_and_counts() {
    let cas = Arc::new(MemoryCas::default());
    let [a, b, c, d] = abcd();
    let (a, b, c, d) = (&a[..], &b[..], &c[..], &d[..]);
    let ab = leaf(&cas, &[a, b]);
    let cd = leaf(&cas, &[c, d]);
    let good = branch(&cas, &[(a, 2, ab), (c, 2, cd)]);
    assert_eq!(malformed(&cas, good), None);
    let model: Model = [a, b, c, d]
        .map(|key| (Bytes::from(key.to_owned()), Value::Null))
        .into();
    assert_eq!(build(&cas, &model).root(), good);

    let unsorted = leaf(&cas, &[b, a]);
    let repeated = leaf(&cas, &[a, a]);
    let bd = leaf(&cas, &[b, d]);
    let raw = ab.with_codec(Codec::Raw);
    let sha = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Sha256, &leaf_bytes(&[a, b]));
    // Each tree, and the child that is rejected (`None` for the root).
    for (root, child) in [
        (unsorted, None),
        (repeated, None),
        // Children out of order, a zero count, or a raw child link.
        (branch(&cas, &[(c, 2, cd), (a, 2, ab)]), None),
        (branch(&cas, &[(a, 0, ab), (c, 2, cd)]), None),
        (branch(&cas, &[(a, 2, raw), (c, 2, cd)]), None),
        (branch(&cas, &[(a, 2, sha), (c, 2, cd)]), None),
        // Counts that overflow a `u64`.
        (
            branch(&cas, &[(a, i64::MAX, ab), (c, i64::MAX, cd), ("e", 2, cd)]),
            None,
        ),
        // A child that does not start at its key, or holds another count.
        (branch(&cas, &[(a, 2, bd), (c, 2, cd)]), Some(bd)),
        (branch(&cas, &[(a, 3, ab), (c, 2, cd)]), Some(ab)),
        // A child with keys from the next child's key on.
        (branch(&cas, &[(a, 2, ab), (b, 2, bd)]), Some(ab)),
    ] {
        assert_eq!(malformed(&cas, root), Some(child.unwrap_or(root)));
    }
}

/// Trees with the right keys but another shape are rejected: reads reject
/// the nodes they load, and `verify` any node.
#[test]
fn rejects_non_canonical_trees() {
    let cas = Arc::new(MemoryCas::default());
    let [a, b, c, d] = abcd();
    let (a, b, c, d) = (&a[..], &b[..], &c[..], &d[..]);
    let ab = leaf(&cas, &[a, b]);
    let cd = leaf(&cas, &[c, d]);
    let good = branch(&cas, &[(a, 2, ab), (c, 2, cd)]);
    let bc = key_at("bc", 0, false);
    let abc = leaf(&cas, &[a, b, &bc]);
    let abcd_leaf = leaf(&cas, &[a, b, c, d]);
    let a_ = leaf(&cas, &[a]);
    let bcd = leaf(&cas, &[b, c, d]);
    let a_bc = leaf(&cas, &[a, &bc]);
    let over_ab = branch(&cas, &[(a, 2, ab)]);
    let over_cd = branch(&cas, &[(c, 2, cd)]);
    let over_good = branch(&cas, &[(a, 4, good)]);
    // Each tree, and the node that is rejected.
    for (root, bad) in [
        // A leaf that holds a boundary before its end.
        (branch(&cas, &[(a, 3, abc), (c, 2, cd)]), abc),
        (abcd_leaf, abcd_leaf),
        // A leaf split early, under-full, or not at a boundary.
        (branch(&cas, &[(a, 1, a_), (b, 3, bcd)]), a_),
        (branch(&cas, &[(a, 2, a_bc), (c, 2, cd)]), a_bc),
        // A one-child root.
        (over_ab, over_ab),
        (over_good, over_good),
        // An extra level of one-child branches, and uneven heights.
        (branch(&cas, &[(a, 2, over_ab), (c, 2, over_cd)]), over_ab),
        (branch(&cas, &[(a, 2, ab), (c, 2, over_cd)]), over_cd),
    ] {
        assert_eq!(malformed(&cas, root), Some(bad));
    }
}

/// A node wider than the maximum is rejected, even the root.
#[test]
fn rejects_wide_nodes() {
    let cas = Arc::new(MemoryCas::default());
    let model = quiet_keys(1025);
    let entries = model
        .keys()
        .map(|key| Value::List(vec![Value::Bytes(key.clone()), Value::Null]))
        .collect();
    let wide = record(&cas, "leaf", "entries", entries);
    assert_eq!(malformed(&cas, wide), Some(wide));
    assert_ne!(build(&cas, &model).root(), wide);
}

/// Reads trust the counts of subtrees they skip; `verify` does not.
#[test]
fn verify_checks_skipped_counts() {
    let cas = Arc::new(MemoryCas::default());
    let [a, b, c, d] = abcd();
    let ab = leaf(&cas, &[&a, &b]);
    let cd = leaf(&cas, &[&c, &d]);
    let root = branch(&cas, &[(&a, 2, ab), (&c, 5, cd)]);
    let map = Map::open(cas.clone(), root);
    assert_eq!(map.len().unwrap(), 7);
    assert_eq!(map.get(a.as_bytes()).unwrap(), Some(Value::Null));
    assert!(matches!(map.verify(), Err(Error::Malformed { cid }) if cid == cd));
}

/// `apply` rewrites leaves only at the leftmost one's depth, at most 64
/// levels down.
#[test]
fn apply_checks_height() {
    let cas = Arc::new(MemoryCas::default());
    let [a, b, c, d] = abcd();
    let ab = leaf(&cas, &[&a, &b]);
    let cd = leaf(&cas, &[&c, &d]);
    let over_cd = branch(&cas, &[(&c, 2, cd)]);
    let uneven = Map::open(cas.clone(), branch(&cas, &[(&a, 2, ab), (&c, 2, over_cd)]));
    let edit = || [Edit::Insert(d.clone().into(), Value::Integer(1))];
    assert!(matches!(uneven.apply(edit()), Err(Error::Malformed { cid }) if cid == over_cd));

    let mut tall = ab;
    for _ in 0..65 {
        tall = branch(&cas, &[(&a, 2, tall)]);
    }
    let got = Map::open(cas.clone(), tall).apply(edit());
    assert!(matches!(got, Err(Error::Malformed { cid }) if cid == tall));
}

/// Counts of children fed whole are trusted, but a total too large to
/// record is an error.
#[test]
fn apply_rejects_huge_counts() {
    let cas = Arc::new(MemoryCas::default());
    let unread = |name: &[u8]| Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, name);
    let [a, b, ..] = abcd();
    // Keys that do not end the root.
    let (x, y, z) = (key_at("x", 1, false), key_at("y", 1, false), "z");
    let ab = leaf(&cas, &[&a, &b]);
    let z_ = leaf(&cas, &[z]);
    // `2^64 - 1` entries, as the root records.
    let root = branch(
        &cas,
        &[
            (&a, 2, ab),
            (&x, i64::MAX, unread(b"x")),
            (&y, i64::MAX - 2, unread(b"y")),
            (z, 1, z_),
        ],
    );
    let map = Map::open(cas.clone(), root);
    assert_eq!(map.len().unwrap(), u64::MAX);
    assert!(matches!(
        map.insert("zz".into(), Value::Null),
        Err(Error::TooLarge)
    ));
}

/// A value too deep to encode in a node is an error.
#[test]
fn rejects_deep_values() {
    let cas = Arc::new(MemoryCas::default());
    let mut value = Value::Null;
    for _ in 0..covalence_lib_dasl::MAX_DEPTH {
        value = Value::List(vec![value]);
    }
    assert!(matches!(
        Map::build(cas.clone(), [("a".into(), value)]),
        Err(Error::Encode { .. })
    ));
}

#[test]
fn scanning_moves_fresh_leaves_without_disturbing_cached_ones() {
    let cas = Arc::new(Counting::default());
    let [a, b, c, d] = abcd();
    let ab = leaf(&cas.cas, &[&a, &b]);
    let cd = leaf(&cas.cas, &[&c, &d]);
    let root = branch(&cas.cas, &[(&a, 2, ab), (&c, 2, cd)]);
    let tree = Map::open(cas.clone(), root);
    let expected = Map::open(cas.clone(), root)
        .range(..)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    cas.take();
    for reads in [3, 2] {
        let rows = tree.scan().unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(rows, expected);
        assert_eq!(cas.take(), (reads, 0));
    }
    // Cache the first leaf and hold a reader across a mixed scan.
    let range = tree.range(..).unwrap();
    assert_eq!(cas.take(), (1, 0));
    assert_eq!(
        tree.scan().unwrap().collect::<Result<Vec<_>, _>>().unwrap(),
        expected
    );
    assert_eq!(cas.take(), (1, 0));
    assert_eq!(range.collect::<Result<Vec<_>, _>>().unwrap(), expected);
    assert_eq!(cas.take(), (1, 0));
    assert_eq!(
        tree.scan().unwrap().collect::<Result<Vec<_>, _>>().unwrap(),
        expected
    );
    assert_eq!(cas.take(), (0, 0));
}

#[test]
fn diff_scans_reuse_cached_leaves_but_do_not_keep_new_ones() {
    let cas = Arc::new(Counting::default());
    let [a, b, c, d] = abcd();
    let ab = leaf(&cas.cas, &[&a, &b]);
    let cd = leaf(&cas.cas, &[&c, &d]);
    let root = branch(&cas.cas, &[(&a, 2, ab), (&c, 2, cd)]);
    let old = Map::open(cas.clone(), root);
    let new = Map::open(cas.clone(), leaf(&cas.cas, &["z"]));
    let expected = Map::open(cas.clone(), root).diff(&new).unwrap();
    // A live reader holds the first leaf. The second and the opposite
    // root leaf should be read afresh in each one-pass diff.
    let reader = old.range(..).unwrap();
    let new = Map::open(cas.clone(), new.root());
    cas.take();
    for _ in 0..2 {
        let got = old
            .scan_diff(&new)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(got, expected);
        assert_eq!(cas.take(), (2, 0));
    }
    assert_eq!(
        reader.map(|row| row.unwrap().0).collect::<Vec<_>>(),
        [a, b, c, d]
    );
    assert_eq!(cas.take(), (1, 0));
    assert_eq!(old.diff(&new).unwrap(), expected);
    assert_eq!(cas.take(), (1, 0));
    assert!(
        old.scan_diff(&new)
            .unwrap()
            .map(Result::unwrap)
            .eq(expected)
    );
    assert_eq!(cas.take(), (0, 0));
}

#[test]
fn a_scan_checks_read_through_access_even_on_a_cached_leaf() {
    let cas = Arc::new(Counting::default());
    let root = leaf(&cas.cas, &["a"]);
    let tree = Map::open_read_through(cas.clone(), root);
    assert_eq!(tree.get(b"a").unwrap(), Some(Value::Null));
    let other = Map::open(cas.clone(), leaf(&cas.cas, &["b"]));
    assert_eq!(other.get(b"b").unwrap(), Some(Value::Null));
    cas.fail_reads.store(true, Relaxed);
    assert!(matches!(tree.scan(), Err(Error::Cas { .. })));
    assert!(matches!(tree.scan_diff(&other), Err(Error::Cas { .. })));
    assert!(matches!(other.scan_diff(&tree), Err(Error::Cas { .. })));
}

#[test]
fn a_scan_reports_a_late_bad_count_once_after_the_valid_prefix() {
    let cas = Arc::new(MemoryCas::default());
    let [a, b, c, d] = abcd();
    let ab = leaf(&cas, &[&a, &b]);
    let cd = leaf(&cas, &[&c, &d]);
    let root = branch(&cas, &[(&a, 2, ab), (&c, 3, cd)]);
    let mut scan = Map::open(cas, root).scan().unwrap();
    for key in [a, b] {
        assert_eq!(
            scan.next().unwrap().unwrap(),
            (Bytes::from(key), Value::Null)
        );
    }
    assert!(matches!(scan.next(), Some(Err(Error::Malformed {cid})) if cid == cd));
    assert!(scan.next().is_none());
}

/// A range stops before children past its end, so it does not read them.
#[test]
fn range_reads_only_its_leaves() {
    let [a, b, c, d] = abcd();
    let mut cas = Counting::default();
    let ab = put_value(&cas.cas, &leaf_value(&[&a, &b]));
    let cd = unstored(&leaf_value(&[&c, &d]));
    let root = put_value(&cas.cas, &branch_value(&[(&a, 2, ab), (&c, 2, cd)]));
    cas.lost.push(cd.into());
    let cas = Arc::new(cas);
    let map = Map::open(cas.clone(), root);
    let got: Vec<_> = map
        .range((Bound::Unbounded, Bound::Excluded(c.as_bytes())))
        .unwrap()
        .map(|entry| entry.unwrap().0)
        .collect();
    assert_eq!(got, [Bytes::from(a), Bytes::from(b)]);
    assert_eq!(cas.take().0, 2);
    let got = map
        .range((Bound::Unbounded, Bound::Included(c.as_bytes())))
        .unwrap()
        .last()
        .unwrap();
    assert!(matches!(got, Err(Error::Missing { cid }) if cid == cd));
}

/// `diff` reads entries before a shared subtree first, so it skips the
/// subtree together on both sides, unread.
#[test]
fn diff_skips_shared_subtrees_unread() {
    let cas = Arc::new(MemoryCas::default());
    let model = |range: std::ops::Range<u32>| -> Model {
        range
            .map(|i| (Bytes::from(format!("key{i:05}")), Value::Null))
            .collect()
    };
    let old = build(&cas, &model(0..5000));
    let new = build(&cas, &model(1000..5000));
    // Lose every node of `new` that `old` also has, but the roots.
    let reachable = |map: &Map| -> BTreeSet<Cid<Bdasl>> {
        let mut cids = BTreeSet::new();
        let mut todo = vec![map.root()];
        while let Some(cid) = todo.pop() {
            cids.insert(cid);
            let fact = cas.get_fact(&Cid32::from(cid)).unwrap().unwrap();
            if let Value::Map(record) = Value::decode(fact.bytes()).unwrap()
                && let Some(Value::List(children)) = record.get("children")
            {
                for child in children {
                    let Value::List(fields) = child else { panic!() };
                    let Value::Link(cid) = fields[2] else {
                        panic!()
                    };
                    todo.push(cid);
                }
            }
        }
        cids
    };
    let lossy = Counting::default();
    let (old_nodes, new_nodes) = (reachable(&old), reachable(&new));
    for cid in old_nodes.union(&new_nodes) {
        let fact = cas.get_fact(&Cid32::from(*cid)).unwrap().unwrap();
        let _: Cid32 = lossy.cas.put(fact.bytes().clone()).unwrap();
    }
    let shared: Vec<Cid32> = old_nodes
        .intersection(&new_nodes)
        .map(|cid| (*cid).into())
        .collect();
    assert!(!shared.is_empty());
    let lossy = Arc::new(Counting {
        lost: shared,
        ..lossy
    });
    let (old, new) = (
        Map::open(lossy.clone(), old.root()),
        Map::open(lossy.clone(), new.root()),
    );
    let want = changes(&model(0..5000), &model(1000..5000));
    assert_eq!(old.diff(&new).unwrap(), want);
}

/// When every leaf of one side is shared, `diff` learns its height from the
/// other side, and still reads no shared node.
#[test]
fn diff_learns_heights_from_shared_subtrees() {
    let [a, b, ..] = abcd();
    let (c, e, f) = (key_at("c", 1, false), "e", "f");
    let c2 = key_at(&format!("{c}z"), 0, true);
    let mut cas = Counting::default();
    let la = put_value(&cas.cas, &leaf_value(&[&a, &b]));
    let lc = unstored(&leaf_value(&[&c, &c2]));
    let le = unstored(&leaf_value(&[e, f]));
    cas.lost.extend([Cid32::from(lc), Cid32::from(le)]);
    let old = branch_value(&[(&a, 2, la), (&c, 2, lc), (e, 2, le)]);
    let old = put_value(&cas.cas, &old);
    let new = put_value(&cas.cas, &branch_value(&[(&c, 2, lc), (e, 2, le)]));
    let removed = |key: &str| Change {
        key: key.to_owned().into(),
        old: Some(Value::Null),
        new: None,
    };
    let cas = Arc::new(cas);
    let (old, new) = (Map::open(cas.clone(), old), Map::open(cas.clone(), new));
    assert_eq!(old.diff(&new).unwrap(), [removed(&a), removed(&b)]);
    assert_eq!(cas.take().0, 3);
}

/// Two maps of 100k entries on `cas` that differ at 50 keys far apart: their
/// roots, and the changes from the first to the second.
fn far_apart(cas: &Arc<Counting>) -> (Cid<Bdasl>, Cid<Bdasl>, Vec<Change>) {
    let key = |i: u64| Bytes::from(format!("key{i:08}"));
    let entries = (0..100_000).map(|i| (key(i), Value::Integer(i as i64)));
    let old = Map::build(cas.clone(), entries).unwrap();
    let changes: Vec<_> = (1000..100_000)
        .step_by(2000)
        .map(|i| Change {
            key: key(i),
            old: Some(Value::Integer(i as i64)),
            new: Some(Value::Null),
        })
        .collect();
    let edits = changes
        .iter()
        .map(|change| Edit::Insert(change.key.clone(), Value::Null));
    let new = old.apply(edits).unwrap();
    (old.root(), new.root(), changes)
}

/// `diff_iter` reads nodes as it advances: the first of many changes far
/// apart costs a path in each map and each later one no more, where
/// collecting them all reads a leaf of each map for every change.
#[test]
fn diff_iter_reads_as_it_advances() {
    let cas = Arc::new(Counting::default());
    let (old, new, want) = far_apart(&cas);
    // Maps opened afresh have empty caches, so they read every node they
    // load from the store.
    let open = || (Map::open(cas.clone(), old), Map::open(cas.clone(), new));

    // A path from the root to a leaf, in each map.
    let (a, b) = open();
    cas.take();
    a.get(&want[0].key).unwrap();
    b.get(&want[0].key).unwrap();
    let paths = cas.take().0;

    let (a, b) = open();
    let first = a.diff_iter(&b).unwrap().next().unwrap().unwrap();
    let first_reads = cas.take().0;
    assert_eq!(first, want[0]);
    assert!(first_reads <= paths, "{first_reads} reads");

    let (a, b) = open();
    assert_eq!(a.diff(&b).unwrap(), want);
    let all_reads = cas.take().0;
    assert!(all_reads >= 2 * want.len(), "{all_reads} reads");
    assert!(
        10 * first_reads <= all_reads,
        "{first_reads} of {all_reads} reads"
    );

    // Change by change, the iterator reads the nodes `diff` reads.
    let (a, b) = open();
    let mut diff = a.diff_iter(&b).unwrap();
    let mut reads = cas.take().0;
    assert_eq!(reads, 2, "the roots");
    for change in &want {
        assert_eq!(&diff.next().unwrap().unwrap(), change);
        let step = cas.take().0;
        assert!(step <= paths, "{step} reads");
        reads += step;
    }
    assert!(diff.next().is_none());
    assert_eq!(reads + cas.take().0, all_reads);
}

/// The leaf of the tree at `root` whose keys include `key`, or would.
fn leaf_holding(cas: &MemoryCas, root: Cid<Bdasl>, key: &[u8]) -> Cid<Bdasl> {
    let mut cid = root;
    loop {
        let fact = cas.get_fact(&Cid32::from(cid)).unwrap().unwrap();
        let Value::Map(record) = Value::decode(fact.bytes()).unwrap() else {
            panic!("not a record");
        };
        let Some(Value::List(children)) = record.get("children") else {
            return cid;
        };
        // The last child that starts at or before `key`.
        let links = children.iter().map_while(|child| match child {
            Value::List(fields) => match &fields[..] {
                [Value::Bytes(first), _, Value::Link(link)] if first[..] <= *key => Some(*link),
                _ => None,
            },
            _ => None,
        });
        cid = links.last().expect("a child starts at or before the key");
    }
}

/// A node missing deep in one map: the iterator yields the changes before
/// it, then the error, and then stops, where `diff` gives only the error.
#[test]
fn diff_iter_stops_at_a_missing_node() {
    let mut cas = Arc::new(Counting::default());
    let (old, new, want) = far_apart(&cas);
    // Lose the leaf of the second map that holds the fourth change.
    let lost = leaf_holding(&cas.cas, new, &want[3].key);
    Arc::get_mut(&mut cas).unwrap().lost.push(lost.into());
    let (old, new) = (Map::open(cas.clone(), old), Map::open(cas.clone(), new));
    let mut diff = old.diff_iter(&new).unwrap();
    for change in &want[..3] {
        assert_eq!(&diff.next().unwrap().unwrap(), change);
    }
    assert!(matches!(diff.next(), Some(Err(Error::Missing { cid })) if cid == lost));
    assert!(diff.next().is_none());
    assert!(diff.next().is_none());
    assert!(matches!(old.diff(&new), Err(Error::Missing { cid }) if cid == lost));
}

/// The changes `old.diff_iter(new)` yields before it fails, and how the
/// error prints. The iterator must then stop, and `diff` must fail alike.
fn failing_diff(old: &Map, new: &Map) -> (Vec<Change>, String) {
    let mut diff = old.diff_iter(new).unwrap();
    let mut changes = Vec::new();
    let error = loop {
        match diff.next().expect("the diff fails") {
            Ok(change) => changes.push(change),
            Err(error) => break format!("{error:?}"),
        }
    };
    assert!(diff.next().is_none());
    assert!(diff.next().is_none());
    assert_eq!(format!("{:?}", old.diff(new).unwrap_err()), error);
    let mut scan = old.scan_diff(new).unwrap();
    for change in &changes {
        assert_eq!(&scan.next().unwrap().unwrap(), change);
    }
    assert_eq!(format!("{:?}", scan.next().unwrap().unwrap_err()), error);
    assert!(scan.next().is_none());
    (changes, error)
}

/// An error ends the iterator after the changes before it, whichever map it
/// is in: a missing or malformed node where it is loaded, and a level found
/// wrong only when no change is left.
#[test]
fn diff_iter_stops_at_the_first_error() {
    let cas = Arc::new(MemoryCas::default());
    let [a, b, c, d] = abcd();
    let (a2, c1) = (key_at("a", 0, false), key_at("c", 1, true));
    let (d1, f1) = (key_at("d", 0, true), key_at("f", 0, true));
    let (a, a2, b, c, d) = (&a[..], &a2[..], &b[..], &c[..], &d[..]);
    let (c1, d1, e, f1, g, h) = (&c1[..], &d1[..], "e", &f1[..], "g", "h");
    let ab = leaf(&cas, &[a, b]);
    let aab = leaf(&cas, &[a, a2, b]);
    let cd = leaf(&cas, &[c, d]);
    let ce = leaf(&cas, &[c, e]);
    let de = leaf(&cas, &[d, e]);
    let gone = unstored(&leaf_value(&[c, "f"]));
    let over_ce = branch(&cas, &[(c, 2, ce)]);
    let good = branch(&cas, &[(a, 2, ab), (c, 2, cd)]);
    // A tree of two levels of branches, as `c1` ends a branch, and a root
    // that holds its first three leaves, though `c1` should end it.
    let c1d1 = leaf(&cas, &[c1, d1]);
    let ef = leaf(&cas, &[e, f1]);
    let gh = leaf(&cas, &[g, h]);
    let left = branch(&cas, &[(a, 2, ab), (c1, 2, c1d1)]);
    let right = branch(&cas, &[(e, 2, ef), (g, 2, gh)]);
    let tall = branch(&cas, &[(a, 4, left), (e, 4, right)]);
    let flat = branch(&cas, &[(a, 2, ab), (c1, 2, c1d1), (e, 2, ef)]);
    assert_eq!(malformed(&cas, tall), None);
    assert_eq!(malformed(&cas, flat), Some(flat));
    let added = |key: &str| Change {
        key: key.to_owned().into(),
        old: None,
        new: Some(Value::Null),
    };
    let removed = |key: &str| Change {
        key: key.to_owned().into(),
        old: Some(Value::Null),
        new: None,
    };
    // Each pair of trees, the changes from the first to the second before
    // the error, and the error.
    for (old, new, changes, error) in [
        // A leaf that is not stored.
        (
            good,
            branch(&cas, &[(a, 3, aab), (c, 2, gone)]),
            vec![added(a2)],
            Error::Missing { cid: gone },
        ),
        // A leaf that does not start at its key.
        (
            good,
            branch(&cas, &[(a, 3, aab), (c, 2, de)]),
            vec![added(a2)],
            Error::Malformed { cid: de },
        ),
        // A leaf one level below its sibling `ab`. The diff skips `ab` and
        // loads the deeper leaf, so it learns only at the end that `ab` is
        // not at the same level in both trees.
        (
            good,
            branch(&cas, &[(a, 2, ab), (c, 2, over_ce)]),
            vec![removed(d), added(e)],
            Error::Malformed { cid: ab },
        ),
        // The diff skips every leaf of `flat`, so it learns the level of
        // that root, and rejects it, only at the end.
        (
            tall,
            flat,
            vec![removed(g), removed(h)],
            Error::Malformed { cid: flat },
        ),
    ] {
        let (old, new) = (Map::open(cas.clone(), old), Map::open(cas.clone(), new));
        let error = format!("{error:?}");
        assert_eq!(failing_diff(&old, &new), (changes.clone(), error.clone()));
        // The other way round, the opposite changes and the same error.
        let opposite = changes.into_iter().map(|change| Change {
            key: change.key,
            old: change.new,
            new: change.old,
        });
        assert_eq!(failing_diff(&new, &old), (opposite.collect(), error));
    }
}

/// Equal roots are equal maps: the iterator is empty and reads nothing, not
/// even a root. Other roots are read at once.
#[test]
fn diff_iter_of_equal_roots_reads_nothing() {
    let cas = Arc::new(Counting::default());
    let key = |i: u32| Bytes::from(format!("key{i:05}"));
    let entries = (0..10_000).map(|i| (key(i), Value::Null));
    let root = Map::build(cas.clone(), entries).unwrap().root();
    // Opened apart, the maps share no cache.
    let (map, same) = (Map::open(cas.clone(), root), Map::open(cas.clone(), root));
    cas.take();
    let mut diff = map.diff_iter(&same).unwrap();
    assert!(diff.next().is_none());
    assert!(diff.next().is_none());
    assert!(map.diff(&same).unwrap().is_empty());
    assert!(map.scan_diff(&same).unwrap().next().is_none());
    assert_eq!(cas.take().0, 0);
    // Not even roots that are not stored.
    let missing = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"missing");
    let nowhere = Map::open(cas.clone(), missing);
    assert!(nowhere.diff_iter(&nowhere).unwrap().next().is_none());
    assert_eq!(cas.take().0, 0);
    // Different roots are read at once, so a missing one fails `diff_iter`.
    assert!(matches!(map.diff_iter(&nowhere), Err(Error::Missing { cid }) if cid == missing));
    assert!(matches!(nowhere.diff_iter(&map), Err(Error::Missing { cid }) if cid == missing));
}

/// Maps derived from one another, or made with `at`, read a checked node
/// from the store once; an opened map starts afresh.
#[test]
fn derived_maps_share_checked_nodes() {
    let cas = Arc::new(Counting::default());
    let key = |i: u32| Bytes::from(format!("key{i:05}"));
    let entries = (0..10_000).map(|i| (key(i), Value::Null));
    let root = Map::build(cas.clone(), entries).unwrap().root();
    let map = Map::open(cas.clone(), root);
    cas.take();
    assert_eq!(map.get(&key(42)).unwrap(), Some(Value::Null));
    assert!(cas.take().0 >= 2);
    assert_eq!(map.get(&key(42)).unwrap(), Some(Value::Null));
    assert_eq!(map.at(root).rank(&key(42)).unwrap(), 42);
    let new = map.insert(key(10_000), Value::Null).unwrap();
    cas.take();
    assert_eq!(new.get(&key(42)).unwrap(), Some(Value::Null));
    assert_eq!(cas.take().0, 0);
    Map::open(cas.clone(), root).get(&key(42)).unwrap();
    assert!(cas.take().0 >= 2);
}

/// A key that ends no node at levels 0 and 1.
fn quiet_key(prefix: &str) -> String {
    (0..)
        .map(|i| format!("{prefix}{i}"))
        .find(|key| !ends(0, key.as_bytes()) && !ends(1, key.as_bytes()))
        .unwrap()
}

/// A cached node is checked again where its place differs: a leaf that may
/// end its level cannot be reused before another leaf.
#[test]
fn cached_nodes_are_checked_in_place() {
    let cas = Arc::new(MemoryCas::default());
    let (a, b) = ("a".to_owned(), key_at("b", 0, true));
    let (c, d, e, f) = (quiet_key("c"), quiet_key("d"), quiet_key("e"), "f");
    let ab = leaf(&cas, &[&a, &b]);
    let cd = leaf(&cas, &[&c, &d]);
    let ef = leaf(&cas, &[&e, f]);
    let good = Map::open(cas.clone(), branch(&cas, &[(&a, 2, ab), (&c, 2, cd)]));
    assert_eq!(good.get(d.as_bytes()).unwrap(), Some(Value::Null));
    let bad = branch(&cas, &[(&a, 2, ab), (&c, 2, cd), (&e, 2, ef)]);
    let got = good.at(bad).get(d.as_bytes());
    assert!(matches!(got, Err(Error::Malformed { cid }) if cid == cd));
    assert_eq!(malformed(&cas, bad), Some(cd));
}

/// A node too large to cache is returned but does not push out the others.
#[test]
fn large_nodes_skip_the_cache() {
    let cas = Arc::new(Counting::default());
    let key = |i: u32| Bytes::from(format!("key{i:05}"));
    let mut entries: Vec<_> = (0..10_000).map(|i| (key(i), Value::Null)).collect();
    let big = Value::Bytes(Bytes::from(vec![0; 17 << 20]));
    entries.push((Bytes::from("zz"), big.clone()));
    let map = Map::open(
        cas.clone(),
        Map::build(cas.clone(), entries).unwrap().root(),
    );
    map.get(&key(42)).unwrap();
    assert_eq!(map.get(b"zz").unwrap(), Some(big));
    cas.take();
    assert_eq!(map.get(&key(42)).unwrap(), Some(Value::Null));
    assert_eq!(cas.take().0, 0);
}
