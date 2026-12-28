//! Runs the store against a plain map, as `formal/SearchSegments.tla` does.
mod scan;
use scan::Scan;
use std::collections::{BTreeMap, BTreeSet};

use covalence_cas_client::BlockWalk;
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::*;
use covalence_cas_trait::Cas;
use proptest::prelude::*;
fn batch(delete: &BTreeSet<u8>, add: &BTreeMap<u8, u8>) -> Batch {
    let id = |id: &u8| DocId::new(vec![*id]).unwrap();
    Batch {
        delete: delete.iter().map(|i| Query::Id(id(i))).collect(),
        add: add
            .iter()
            .map(|(i, payload)| Document {
                payload: vec![*payload].into(),
                ..Document::new(id(i))
            })
            .collect(),
    }
}

fn contents<E: Engine + Default>(store: &SegmentStore<E>, root: Root) -> Vec<(u8, u8)> {
    let hits = store
        .open(root)
        .unwrap()
        .search(&Query::All(vec![]), &[], usize::MAX, None);
    let mut rows: Vec<_> = hits
        .unwrap()
        .into_iter()
        .map(|hit| (hit.position.id.as_bytes()[0], hit.payload[0]))
        .collect();
    rows.sort_unstable();
    rows
}

/// Merges as soon as two segments or one delete allow it, so that merges are common.
const EAGER: Policy = Policy {
    fanout: 2,
    floor_bytes: 1 << 20,
    max_bytes: 1 << 30,
    max_deleted_percent: 0,
};

#[derive(Clone, Debug)]
enum Step {
    Append(BTreeSet<u8>, BTreeMap<u8, u8>),
    Merge,
    Apply(prop::sample::Index),
}

fn step() -> impl Strategy<Value = Step> {
    // Two payloads, so that a batch often writes a segment that existed before.
    let add = prop::collection::btree_map(0..6u8, 0..2u8, 0..4);
    prop_oneof![
        3 => (prop::collection::btree_set(0..6u8, 0..3), add).prop_map(|(d, a)| Step::Append(d, a)),
        2 => Just(Step::Merge),
        2 => any::<prop::sample::Index>().prop_map(Step::Apply),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// `Exact` and `Lands` of the model.
    #[test]
    fn late_merges_keep_newer_deletes_and_documents(steps in prop::collection::vec(step(), 1..24)) {
        schedule::<Scan>(steps.clone())?;
        schedule::<DefaultEngine>(steps)?;
    }
}
fn schedule<E: Engine + Default>(steps: Vec<Step>) -> proptest::test_runner::TestCaseResult {
    let cas = MemoryCas::default().into_dyn();
    let store = SegmentStore::<E>::with_engine(cas.clone(), 1 << 20, E::default());
    let mut root = store.create(Schema::new(["body"]).unwrap()).unwrap();
    let mut model = BTreeMap::new();
    // Finished merges, and whether another merge has landed since each began.
    let mut merges: Vec<(Merge, bool)> = Vec::new();
    for step in steps {
        match step {
            Step::Append(delete, add) => {
                root = store.append(root, &batch(&delete, &add)).unwrap();
                model.retain(|id, _| !delete.contains(id));
                model.extend(add);
            }
            Step::Merge => {
                merges.extend(
                    store
                        .merge(root, &EAGER)
                        .unwrap()
                        .map(|merge| (merge, false)),
                );
            }
            Step::Apply(at) if !merges.is_empty() => {
                let (merge, contested) = merges.remove(at.index(merges.len()));
                match store.apply(root, &merge).unwrap() {
                    Some(next) => {
                        root = next;
                        merges
                            .iter_mut()
                            .for_each(|(_, contested)| *contested = true);
                    }
                    None => prop_assert!(contested, "an uncontested merge was lost"),
                }
            }
            Step::Apply(_) => {}
        }
        let expected: Vec<_> = model.iter().map(|(id, payload)| (*id, *payload)).collect();
        prop_assert_eq!(contents(&store, root), expected);
    }
    // Following DRISL links finds exactly the blocks that the manifest lists.
    let mut walk = BlockWalk::new(1000, 1 << 20);
    walk.add_root(root.link().into()).unwrap();
    let mut reached = BTreeSet::new();
    while let Some((cid, _)) = walk.next_block(&cas).unwrap() {
        reached.insert(cid);
    }
    prop_assert_eq!(store.blocks(root).unwrap(), reached);
    Ok(())
}

#[test]
fn compacting_after_each_append_bounds_segments_and_writes() {
    bound::<Scan>();
    bound::<DefaultEngine>();
}

fn bound<E: Engine + Default>() {
    let store =
        SegmentStore::<E>::with_engine(MemoryCas::default().into_dyn(), 1 << 20, E::default());
    let policy = Policy {
        floor_bytes: 64,
        ..Policy::default()
    };
    let mut root = store.create(Schema::new(["body"]).unwrap()).unwrap();
    let mut most = 0;
    for n in 0..2000u32 {
        root = store
            .append(root, &batch(&[].into(), &[((n % 251) as u8, 0)].into()))
            .unwrap();
        while let Some(next) = store.compact(root, &policy).unwrap() {
            assert_ne!(next, root);
            root = next;
        }
        most = most.max(store.blocks(root).unwrap().len());
    }
    assert!(most <= 24, "{most} blocks");
    assert_eq!(contents(&store, root).len(), 251);
}
