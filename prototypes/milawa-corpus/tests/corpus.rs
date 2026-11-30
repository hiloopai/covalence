use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_set::TypedSet;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, HashFn};
use covalence_lib_dasl::{MAX_DEPTH, Value};
use covalence_lib_data::Bytes;
use covalence_proto_milawa_corpus::e4_iface::CorpusReader;
use covalence_proto_milawa_corpus::{
    Arena, Error, Reader, ingest, ingest_with_switches, verify_corpus,
};

const FIXTURE: &str = include_str!("../fixtures/eleven.events");

#[derive(Default)]
struct Recorded(RwLock<BTreeMap<Blake3, Bytes>>);

impl Get for Recorded {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Ok(cid
            .raw_blake3()
            .and_then(|k| self.0.read().unwrap().get(&k).cloned()))
    }
}

impl AsyncGet for Recorded {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}

impl Put for Recorded {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        let cid = Blake3::of(&bytes);
        self.0.write().unwrap().insert(cid, bytes);
        Ok(cid.into())
    }
}

impl AsyncPut for Recorded {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Recorded {}

#[test]
fn shared_renumbered_and_inline_inputs_have_identical_arenas_and_corpora() {
    let forms = [
        "(VERIFY V (EQUAL X X) (#12=(A . B) #12#))",
        "(VERIFY V (EQUAL X X) (#789=(A . B) #789#))",
        "(VERIFY V (EQUAL X X) ((A . B) (A . B)))",
    ];
    let baseline = Reader::new(forms[0]).read_arena().unwrap().unwrap();
    let baseline_bytes = baseline.encode().unwrap();
    let cas = Arc::new(MemoryCas::default());
    let root = ingest(cas.clone(), forms[0]).unwrap();
    let cid = baseline.store(cas.as_ref()).unwrap();
    assert_eq!(baseline, Arena::load(cas.as_ref(), cid).unwrap());
    for input in forms {
        let actual = Reader::new(input).read_arena().unwrap().unwrap();
        assert_eq!(actual.encode().unwrap(), baseline_bytes);
        assert_eq!(actual.store(cas.as_ref()).unwrap(), cid);
        assert_eq!(ingest(cas.clone(), input).unwrap(), root);
    }
}

#[test]
fn repeated_and_shuffled_histories_produce_identical_blocks_and_roots() {
    let cas = Arc::new(Recorded::default());
    let first = ingest(cas.clone(), FIXTURE).unwrap();
    let mut by_level = vec![Vec::new()];
    Reader::new(FIXTURE)
        .events(|event| {
            if event.epoch_target().is_some() {
                by_level.push(Vec::new());
            }
            by_level.last_mut().unwrap().push(event.arena().to_sexpr()?);
            Ok(())
        })
        .unwrap();
    for (index, events) in by_level.iter_mut().enumerate() {
        let ordinary = &mut events[usize::from(index > 0)..];
        ordinary.rotate_left(2);
        ordinary.reverse();
    }
    let shuffled = by_level
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    for input in [FIXTURE, &shuffled] {
        let other = Arc::new(Recorded::default());
        assert_eq!(first, ingest(other.clone(), input).unwrap());
        assert_eq!(*cas.0.read().unwrap(), *other.0.read().unwrap());
    }
    for (cid, kind) in [
        (first.events, "milawa.event.v1"),
        (first.theorems, "milawa.theorem.v1"),
        (first.switches, "milawa.switch.v1"),
    ] {
        let set = TypedSet::open(cas.clone(), cid).unwrap();
        let rebuilt = TypedSet::build(cas.clone(), kind, set.rows().iter().rev().cloned()).unwrap();
        assert_eq!(rebuilt.cid(), cid);
    }
    let declarations = Map::open(cas.clone(), first.world.declarations);
    let mut rows = declarations
        .range(..)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows.reverse();
    rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        Map::build(cas.clone(), rows).unwrap().root(),
        declarations.root()
    );
}

#[test]
fn eleven_levels_verify_and_diff_exact_declaration_changes() {
    let cas: Arc<dyn Cas> = Arc::new(MemoryCas::default());
    let first = ingest(cas.clone(), FIXTURE).unwrap();
    assert_eq!(verify_corpus(cas.clone(), first.root).unwrap(), first);
    assert_eq!(first.event_count, 66);
    assert_eq!(first.levels.len(), 11);
    for (cid, count) in [
        (first.events, 66),
        (first.theorems, 11),
        (first.switches, 10),
    ] {
        assert_eq!(
            TypedSet::open(cas.clone(), cid).unwrap().rows().len(),
            count
        );
    }
    for epoch in &first.levels {
        assert_eq!(cas.epoch(first.root, epoch.level).unwrap(), *epoch);
        let map = Map::open(cas.clone(), epoch.world.slices);
        assert_eq!(map.len().unwrap(), u64::from(epoch.level));
        assert_eq!(
            map.get(&epoch.level.to_be_bytes()).unwrap(),
            Some(Value::Link(epoch.slice))
        );
    }
    for pair in first.levels.windows(2) {
        let [before, after] = pair else {
            unreachable!()
        };
        let a = Map::open(cas.clone(), before.world.declarations);
        let b = Map::open(cas.clone(), after.world.declarations);
        let diff = a
            .diff_iter(&b)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut expected = [
            format!("LEMMA-{}", after.level),
            format!("STEP-{}", after.level),
            format!("WITNESS-{}", after.level),
            "epoch-dependent".into(),
        ];
        expected.sort_unstable();
        assert_eq!(diff.len(), expected.len());
        for (change, name) in diff.into_iter().zip(expected) {
            assert_eq!(change.key.as_ref(), name.as_bytes());
            let latest = cas
                .declaration(&after.world, name.as_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(change.new, Some(Value::Link(latest)));
            assert_eq!(cas.event(latest).unwrap().name(), Some(name.as_str()));
            let previous = cas
                .declaration(&before.world, name.as_bytes())
                .unwrap()
                .map(Value::Link);
            assert_eq!(change.old, previous);
            assert_eq!(change.old.is_some(), name == "epoch-dependent");
            assert_ne!(change.old, change.new);
        }
    }
}

#[test]
fn deep_proofs_round_trip_without_drisl_nesting() {
    let depth = 700;
    assert!(depth > MAX_DEPTH);
    let input = format!(
        "(VERIFY DEEP T {}X{})",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let arena = Reader::new(&input).read_arena().unwrap().unwrap();
    assert_eq!(Arena::decode(&arena.encode().unwrap()).unwrap(), arena);
    assert_eq!(
        Reader::new(&arena.to_sexpr().unwrap())
            .read_arena()
            .unwrap()
            .unwrap(),
        arena
    );
    let cas: Arc<dyn Cas> = Arc::new(MemoryCas::default());
    let manifest = ingest(cas.clone(), &input).unwrap();
    assert_eq!(verify_corpus(cas, manifest.root).unwrap(), manifest);
}

#[test]
fn every_fixture_block_is_required_and_hash_checked() {
    let cas = Arc::new(Recorded::default());
    let manifest = ingest(cas.clone(), FIXTURE).unwrap();
    let blocks = cas.0.read().unwrap().clone();
    for (key, original) in blocks {
        cas.0.write().unwrap().remove(&key);
        let missing = verify_corpus(cas.clone(), manifest.root).unwrap_err();
        assert!(
            matches!(missing, Error::Missing { cid } if cid.raw_blake3() == Some(key)),
            "{key}: {missing}"
        );
        let mut wrong = original.to_vec();
        // A flipped byte in each block exercises the hash boundary even if its syntax stays valid.
        let byte = wrong.len() / 2;
        wrong[byte] ^= 1;
        cas.0.write().unwrap().insert(key, wrong.into());
        let corrupt = verify_corpus(cas.clone(), manifest.root).unwrap_err();
        assert!(matches!(corrupt, Error::Corrupt { .. }), "{key}: {corrupt}");
        cas.0.write().unwrap().insert(key, original);
    }
}

#[test]
fn valid_hash_with_false_summary_is_rejected() {
    let cas = Arc::new(Recorded::default());
    let original = ingest(cas.clone(), FIXTURE).unwrap();
    let mut bytes = cas.get_unchecked(&original.root.into()).unwrap().unwrap();
    let Value::Map(mut fields) = Value::decode(&bytes).unwrap() else {
        unreachable!()
    };
    fields.insert("event_count".into(), Value::Integer(77));
    bytes = Value::Map(fields).encode().unwrap().into();
    let root = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    cas.put(bytes).unwrap();
    assert!(matches!(
        verify_corpus(cas, root),
        Err(Error::Invalid { .. })
    ));
}

#[test]
fn native_switches_and_explicit_nondefault_ordinals() {
    let cas: Arc<dyn Cas> = Arc::new(MemoryCas::default());
    let input =
        "((VERIFY SOUND T #1=(AXIOM . T)) (SWITCH |level2.proofp|) (AUDIT #1#) (SWITCH OTHER))";
    let native = ingest(cas.clone(), input).unwrap();
    let selected = ingest_with_switches(cas.clone(), input, &[1]).unwrap();
    assert_eq!(native.levels.len(), 3);
    assert_eq!(selected.levels.len(), 2);
    assert_eq!(selected.event_count, 4);
    assert_eq!(verify_corpus(cas.clone(), selected.root).unwrap(), selected);
    for invalid in [&[2][..], &[3, 1], &[4]] {
        assert!(matches!(
            ingest_with_switches(cas.clone(), input, invalid),
            Err(Error::Invalid { .. })
        ));
    }
    assert!(matches!(
        ingest(cas.clone(), "(SWITCH 3 CHECKER PROOF)"),
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        ingest(cas, "(DEFINE F (X) X) (DEFINE F (X) Y)"),
        Err(Error::Invalid { .. })
    ));
}

#[test]
fn duplicate_events_have_distinct_canonical_keys() {
    let cas: Arc<dyn Cas> = Arc::new(MemoryCas::default());
    let a = ingest(cas.clone(), "(AUDIT A) (AUDIT B) (AUDIT A)").unwrap();
    let b = ingest(cas.clone(), "(AUDIT A) (AUDIT A) (AUDIT B)").unwrap();
    assert_eq!(a, b);
    assert_eq!(a.event_count, 3);
    assert_eq!(
        TypedSet::open(cas.clone(), a.events).unwrap().rows().len(),
        3
    );
    assert_eq!(verify_corpus(cas, a.root).unwrap(), a);
}
