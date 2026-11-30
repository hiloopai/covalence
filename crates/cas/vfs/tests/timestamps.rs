use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Edit, Entry, InodeTimes, Path, Profile, Timestamp, Tree, closure};
use covalence_lib_dasl::{DecodeProfile, Value};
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

#[test]
fn timestamp_32k_geometry_and_profile_binding() -> Result<(), Box<dyn std::error::Error>> {
    use covalence_cas_vfs::{FileLink, file};
    use covalence_lib_cid::Blake3;

    let small = Profile::TIMESTAMPS_32K;
    let legacy = Profile::TIMESTAMPS;
    assert_eq!("vc.cov.fs.x2.times.c15.f10".parse::<Profile>()?, small);
    assert_eq!(small.to_string(), "vc.cov.fs.x2.times.c15.f10");
    assert_eq!(legacy.to_string(), "vc.cov.fs.x2.times.c20.f10");

    let cas = MemoryCas::default().into_dyn();
    for (profile, wrong) in [(small, legacy), (legacy, small)] {
        let tree = Tree::empty(cas.clone(), profile)?;
        let root_bytes = cas.get(&tree.root().cast()?)?.unwrap();
        Value::decode_with_profile(&root_bytes, DecodeProfile::Strict)?;
        assert!(closure::decode(wrong, None, tree.root(), &root_bytes).is_err());
        assert!(
            Tree::open(cas.clone(), wrong, tree.root())
                .verify()
                .is_err()
        );

        let chunk = profile.chunk_size() as usize;
        let bytes: Vec<_> = (0..8 * 1024 * 1024)
            .map(|offset| (offset / chunk) as u8)
            .collect();
        let path = Path::parse("nested/data")?;
        let tree = tree.write(&path, &bytes, false)?;
        let content = tree.content(&path)?;
        let cid = content.link.cid();
        let manifest = cas.get(&cid.cast()?)?.unwrap();
        assert!(Value::decode_with_profile(&manifest, DecodeProfile::Strict).is_err());
        Value::decode_with_profile(&manifest, DecodeProfile::Bdasl)?;
        let node = closure::decode(profile, Some(closure::Kind::Index), cid, &manifest)?;
        let closure::Record::Index(children) = node.record() else {
            panic!("expected one level of indexed leaves");
        };
        assert_eq!(children.len(), bytes.len() / chunk);
        assert_eq!(manifest.len(), if profile == small { 11_557 } else { 411 });
        for (index, child) in children.iter().enumerate() {
            assert_eq!(child.length, chunk as u64);
            let expected = Blake3::of(&bytes[index * chunk..][..chunk]);
            assert_eq!(child.link, FileLink::Flat(expected));
        }

        let offset = (3 * chunk + 4_096) as u64;
        let mut extents = Vec::new();
        file::locate(&*cas, profile, content, offset, 4_096, &mut |extent| {
            extents.push(extent);
            Ok(())
        })?;
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].chunk, children[3].link.as_flat().unwrap());
        assert_eq!(extents[0].range, 4_096..8_192);
        assert_eq!(extents[0].chunk_offset, (3 * chunk) as u64);
        assert_eq!(extents[0].chunk_len, chunk as u64);
        if profile == small {
            assert_eq!(manifest.len() as u64 + extents[0].chunk_len, 44_325);
        }
        tree.verify()?;
    }
    Ok(())
}

#[test]
fn timestamp_32k_index_level_transitions() -> Result<(), Box<dyn std::error::Error>> {
    use covalence_cas_vfs::file;

    let profile = Profile::TIMESTAMPS_32K;
    let cas = MemoryCas::default().into_dyn();
    let chunk = profile.chunk_size() as usize;
    for (size, nodes, offset) in [
        (chunk, 0, chunk - 1),
        (chunk + 1, 1, chunk),
        (
            chunk * profile.fanout() + 4096,
            2,
            chunk * profile.fanout() - 1,
        ),
    ] {
        let bytes = vec![1; size];
        let content = file::store(&*cas, profile, &bytes)?;
        assert_eq!(content.link.as_flat().is_some(), nodes == 0);
        assert_eq!(file::resolve(&*cas, profile, content.link)?, content);
        assert_eq!(
            file::read(&*cas, profile, content, offset as u64, 4)?,
            bytes[offset..(offset + 4).min(size)]
        );
    }
    Ok(())
}
