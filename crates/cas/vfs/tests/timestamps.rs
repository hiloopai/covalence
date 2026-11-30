use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Edit, Entry, InodeTimes, Path, Profile, Timestamp, Tree, closure};
use covalence_lib_dasl::Value;
use proptest::prelude::*;

fn ts(s: i64, n: u32) -> Timestamp {
    Timestamp::new(s, n).unwrap()
}

proptest! {
    #[test]
    fn timestamp_only_delta_transfers_and_replays(s in any::<i64>(), n in 0..1_000_000_000u32) {
        let p = Profile::TIMESTAMPS;
        let source = MemoryCas::default().into_dyn();
        let target = MemoryCas::default().into_dyn();
        let file = Path::parse("d/f").unwrap();
        let base = Tree::empty(source.clone(), p).unwrap().write(&file, b"bytes", false).unwrap();
        let times = InodeTimes { atime: ts(s, n), mtime: ts(i64::MAX, n), ctime: ts(123, n) };
        let leaf = base.lookup(&file).unwrap().unwrap();
        let updated = base.edit_with_times([(file.clone(), Some((leaf.clone(), times)))]).unwrap()
            .with_directory_times(times).unwrap();
        prop_assert_ne!(base.root(), updated.root());
        prop_assert_eq!(base.content(&file).unwrap(), updated.content(&file).unwrap());
        let (cid, delta) = base.diff(&updated).unwrap();
        let edits = delta.edits(source.clone()).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        prop_assert_eq!(edits, [(Path::root(), Edit::SetDirectoryTimes(times)), (file.clone(), Edit::SetTimed(leaf.clone(), times))]);
        closure::copy(&*source, &*target, [base.root()]).unwrap();
        closure::delta_transfer(&*source, &*target, cid).unwrap();
        let replay = Tree::open(target, p, base.root()).apply(&delta).unwrap();
        replay.verify().unwrap();
        prop_assert_eq!(replay.root(), updated.root());
        prop_assert_eq!(replay.directory_times().unwrap(), times);
        prop_assert_eq!(replay.lookup_with_times(&file).unwrap(), Some((leaf, times)));
    }
}

#[test]
fn directory_times_are_an_edit_before_children_and_are_not_a_name() {
    let p = Profile::TIMESTAMPS;
    let cas = MemoryCas::default().into_dyn();
    let old_profile = Tree::empty(cas.clone(), Profile::CANDIDATE).unwrap();
    let base = Tree::empty(cas.clone(), p).unwrap();
    assert_ne!(base.root(), old_profile.root());
    assert!(
        Tree::open(cas.clone(), p, old_profile.root())
            .verify()
            .is_err()
    );
    assert!(
        Tree::open(cas.clone(), Profile::CANDIDATE, base.root())
            .verify()
            .is_err()
    );
    let dir = Path::parse("d").unwrap();
    let file = Path::parse("d/f").unwrap();
    let base = base.make_directory(&dir).unwrap();
    let times = InodeTimes {
        mtime: ts(i64::MIN, 123),
        ..Default::default()
    };
    let child = base
        .subtree(&dir)
        .unwrap()
        .with_directory_times(times)
        .unwrap();
    assert!(child.is_empty());
    let after = base
        .insert(&dir, Entry::directory(child.root()))
        .unwrap()
        .write(&file, b"f", false)
        .unwrap();
    let (_, delta) = base.diff(&after).unwrap();
    let edits = delta
        .edits(cas.clone())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(edits[0], (dir.clone(), Edit::SetDirectoryTimes(times)));
    assert_eq!(edits[1].0, file);
    assert_eq!(base.apply(&delta).unwrap().root(), after.root());
    assert_eq!(after.list(&dir, None, 10).unwrap().len(), 1);
    assert_eq!(
        after.subtree(&dir).unwrap().directory_times().unwrap(),
        times
    );
    for (cid, bytes) in closure::walk(&*cas, [after.root()], |_| false).map(Result::unwrap) {
        let (_, edges) = closure::shape(p, cid, &bytes).unwrap();
        assert_eq!(
            edges.into_iter().map(|e| e.cid).collect::<Vec<_>>(),
            closure::links(cid, &bytes).unwrap()
        );
    }
}

#[test]
fn malformed_timestamp_leaf_is_rejected_by_typed_decoder() {
    let p = Profile::TIMESTAMPS;
    let timed = |n| {
        Value::List(vec![
            Value::Integer(5),
            Value::List(vec![
                Value::Integer(-1),
                Value::Integer(n),
                Value::Integer(0),
                Value::Integer(0),
                Value::Integer(0),
                Value::Integer(0),
            ]),
        ])
    };
    for (name, value) in [
        (b"".as_slice(), timed(-1)),
        (b"", timed(1_000_000_000)),
        (b"file", timed(1)),
        (b"", Value::Null),
    ] {
        let leaf = Value::Map(std::collections::BTreeMap::from([
            (
                "$type".to_owned(),
                Value::String("vc.cov.prolly.leaf".to_owned()),
            ),
            (
                "entries".to_owned(),
                Value::List(vec![Value::List(vec![
                    Value::Bytes(name.to_vec().into()),
                    value,
                ])]),
            ),
        ]));
        assert!(closure::shape(p, leaf.cid().unwrap(), &leaf.encode().unwrap()).is_err());
    }
}
