mod common;

use std::time::SystemTime;

use covalence_cas_vfs::{Delta, InodeTimes, Path, Profile, Timestamp, Tree, closure};
use covalence_cas_workspace::{
    Basis, Commit, Durability, Error, Kind, ROOT, SnapshotRequest, Store, TimeUpdate, WorkspaceId,
    fault::{Action, Faults},
    receipt,
};
use covalence_lib_dasl::{DecodeProfile, Value};

fn assign(seconds: i64, nanos: u32) -> TimeUpdate {
    TimeUpdate::Explicit(Timestamp::new(seconds, nanos).unwrap())
}

#[test]
fn legacy_atime_follows_journal_mtime_but_resets_on_fresh_restore() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), None).unwrap();
    let profile = Profile::CANDIDATE;
    let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
    let id = WorkspaceId([1; 16]);
    let ws = store.create(id, profile, origin, true).unwrap();
    let dir = ws.create(ROOT, b"d", Kind::Directory, None, None).unwrap();
    let file = ws
        .create(dir.ino, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    for new in [dir, file] {
        assert!(new.atime > SystemTime::UNIX_EPOCH);
        assert_eq!((new.atime, new.mtime), (new.ctime, new.ctime));
    }
    ws.write(file.ino, 0, b"a").unwrap();
    let snapshot = common::snapshot_both(&ws, 1);
    ws.close_clean().unwrap();
    let reopened = store.open_workspace(id).unwrap();
    for old in [dir, file] {
        let new = reopened.getattr(old.ino).unwrap();
        assert!(new.mtime > old.mtime);
        assert_eq!(new.atime, new.mtime);
    }

    let fresh_state = tempfile::tempdir().unwrap();
    let fresh_store = Store::open(fresh_state.path(), None).unwrap();
    closure::copy(&**store.cas(), &**fresh_store.cas(), [snapshot.tree]).unwrap();
    let restored = fresh_store
        .create(id, profile, snapshot.tree, true)
        .unwrap();
    let root = restored.getattr(ROOT).unwrap();
    let dir = restored.lookup(ROOT, b"d").unwrap();
    let file = restored.lookup(dir.ino, b"f").unwrap();
    for base in [root, dir, file] {
        assert_eq!(
            [base.atime, base.mtime, base.ctime],
            [SystemTime::UNIX_EPOCH; 3]
        );
    }
    restored.write(file.ino, 0, b"b").unwrap();
    let edited = restored.getattr(file.ino).unwrap();
    assert!(edited.mtime > file.mtime);
    assert_eq!(edited.atime, edited.mtime);
    assert_eq!(edited.ctime, edited.mtime);
}

#[test]
fn timestamp_profile_can_report_epoch_atime_with_non_epoch_mtime() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), None).unwrap();
    let profile = Profile::TIMESTAMPS;
    let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
    let ws = store
        .create(WorkspaceId([1; 16]), profile, origin, true)
        .unwrap();
    let file = ws
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    ws.set_times(file.ino, Some(assign(0, 0)), None).unwrap();
    let attr = ws.getattr(file.ino).unwrap();
    assert_eq!(attr.atime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.mtime, file.mtime);
    assert_ne!(attr.atime, attr.mtime);
}

#[test]
fn the_first_edit_after_restore_uses_wall_time_even_at_max_ctime() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let profile = Profile::TIMESTAMPS;
    let maximum = Timestamp::new(i64::MAX, 999_999_999).unwrap();
    let path = Path::parse("f").unwrap();
    let tree = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&path, b"a", false)
        .unwrap();
    let entry = tree.lookup(&path).unwrap().unwrap();
    let root = tree
        .edit_with_times([(
            path,
            Some((
                entry,
                InodeTimes {
                    mtime: maximum,
                    ctime: maximum,
                    ..Default::default()
                },
            )),
        )])
        .unwrap()
        .root();
    let ws = store
        .create(WorkspaceId([4; 16]), profile, root, true)
        .unwrap();
    let attr = ws.lookup(ROOT, b"f").unwrap();
    assert_eq!(Timestamp::from_system_time(attr.ctime), maximum);
    let started = SystemTime::now();
    let set = ws.set_times(attr.ino, Some(TimeUpdate::Now), None).unwrap();
    assert_eq!(set.ctime, set.atime);
    assert!(started <= set.ctime && set.ctime <= SystemTime::now());
    assert_eq!(set.mtime, attr.mtime);
    let started = SystemTime::now();
    ws.write(attr.ino, 0, b"b").unwrap();
    let after = ws.getattr(attr.ino).unwrap();
    assert_eq!(after.mtime, after.ctime);
    assert!(started <= after.ctime && after.ctime <= SystemTime::now());
}

#[test]
fn a_frozen_cut_excludes_later_explicit_times() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), None).unwrap();
    let p = Profile::TIMESTAMPS;
    let origin = Tree::empty(store.cas().clone(), p).unwrap().root();
    let ws = store.create(WorkspaceId([9; 16]), p, origin, true).unwrap();
    let file = ws
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    let old = ws.set_times(file.ino, Some(assign(-5, 123)), None).unwrap();
    let request = SnapshotRequest {
        request_id: [7; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    ws.capture(request).unwrap();
    let next = ws
        .set_times(file.ino, Some(assign(4_294_967_296, 456)), None)
        .unwrap();
    ws.build(&request.request_id).unwrap();
    let receipt = ws.commit(&request.request_id, Commit::Local).unwrap();
    let path = Path::parse("f").unwrap();
    let first = Tree::open(store.cas().clone(), p, receipt.tree);
    assert_eq!(
        first.lookup_with_times(&path).unwrap().unwrap().1.atime,
        Timestamp::from_system_time(old.atime)
    );
    assert_eq!(ws.getattr(file.ino).unwrap(), next);
    let second = common::snapshot_both(&ws, 8);
    let delta = Delta::load(&**store.cas(), second.previous.unwrap().delta).unwrap();
    let after = first.apply(&delta).unwrap();
    assert_eq!(after.root(), second.tree);
    assert_eq!(
        after.lookup_with_times(&path).unwrap().unwrap().1.atime,
        Timestamp::from_system_time(next.atime)
    );
}

#[test]
fn signed_times_survive_journal_and_fresh_full_and_both_overlay_restores() {
    check_signed_times_restore(Profile::TIMESTAMPS);
    check_signed_times_restore(Profile::TIMESTAMPS_32K);
}

fn check_signed_times_restore(profile: Profile) {
    let state = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let store = Store::open_with(&state, None, faults.clone()).unwrap();
    let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
    let id = WorkspaceId([1; 16]);
    let ws = store.create(id, profile, origin, true).unwrap();
    let dir = ws.create(ROOT, b"d", Kind::Directory, None, None).unwrap();
    let f = ws
        .create(dir.ino, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    let link = ws
        .create(dir.ino, b"link", Kind::Symlink, Some(b"f"), None)
        .unwrap();
    ws.write(f.ino, 0, b"contents").unwrap();
    let first = common::snapshot_both(&ws, 1);

    let revision = ws.info().unwrap().revision;
    let before = ws.getattr(f.ino).unwrap();
    assert_eq!(ws.set_times(f.ino, None, None).unwrap(), before);
    assert_eq!(ws.info().unwrap().revision, revision);
    faults.set("journal.edit", Action::Fail);
    assert!(matches!(
        ws.set_times(f.ino, Some(TimeUpdate::Now), None),
        Err(Error::Injected { .. })
    ));
    assert_eq!(ws.getattr(f.ino).unwrap(), before);
    assert_eq!(ws.info().unwrap().revision, revision);

    let now_atime = ws.set_times(f.ino, Some(TimeUpdate::Now), None).unwrap();
    assert_eq!(now_atime.mtime, before.mtime);
    let now_mtime = ws.set_times(f.ino, None, Some(TimeUpdate::Now)).unwrap();
    assert_eq!(now_mtime.atime, now_atime.atime);
    let now = ws
        .set_times(f.ino, Some(TimeUpdate::Now), Some(TimeUpdate::Now))
        .unwrap();
    assert_eq!(now.atime, now.mtime);
    let expected = ws
        .set_times(
            f.ino,
            Some(assign(i64::MIN, 17)),
            Some(assign(i64::MAX, 999_999_999)),
        )
        .unwrap();
    assert_eq!(
        Timestamp::from_system_time(expected.atime).parts(),
        (i64::MIN, 17)
    );
    assert_eq!(
        Timestamp::from_system_time(expected.mtime).parts(),
        (i64::MAX, 999_999_999)
    );
    assert!(expected.ctime <= SystemTime::now());
    let root = ws.set_times(ROOT, Some(assign(-2, 55)), None).unwrap();
    let dir = ws
        .set_times(dir.ino, None, Some(assign(4_294_967_296, 9)))
        .unwrap();
    let link = ws
        .set_times(link.ino, Some(assign(-5, 1)), Some(assign(-10, 99)))
        .unwrap();
    ws.close_clean().unwrap();
    let ws = store.open_workspace(id).unwrap();
    assert_eq!(ws.getattr(f.ino).unwrap(), expected);
    let second = common::snapshot_both(&ws, 2);
    assert_ne!(second.tree, first.tree);
    assert_eq!(second.origin.unwrap().basis, origin);
    assert_eq!(second.previous.unwrap().basis, first.tree);
    let encoded = receipt::encode(&second).unwrap();
    assert_eq!(receipt::decode(&encoded).unwrap(), second);
    assert!(Value::decode_with_profile(&encoded, DecodeProfile::Strict).is_err());
    let Value::Map(mut wrong) = Value::decode_with_profile(&encoded, DecodeProfile::Bdasl).unwrap()
    else {
        panic!()
    };
    let kind = if profile == Profile::TIMESTAMPS_32K {
        "vc.cov.ws.x2.receipt.c15.f10"
    } else {
        receipt::TIMESTAMP_RECEIPT_TYPE
    };
    assert_eq!(wrong["$type"], Value::String(kind.into()));
    let wrong_profile = if profile == Profile::TIMESTAMPS {
        Profile::TIMESTAMPS_32K
    } else {
        Profile::TIMESTAMPS
    };
    let mut wrong_kind = wrong.clone();
    wrong_kind.insert("$type".into(), Value::String(receipt::RECEIPT_TYPE.into()));
    assert!(receipt::decode(&Value::Map(wrong_kind).encode().unwrap()).is_err());
    wrong.insert("profile".into(), Value::String(wrong_profile.to_string()));
    assert!(receipt::decode(&Value::Map(wrong).encode().unwrap()).is_err());

    for overlay in [None, second.origin, second.previous] {
        let worker = tempfile::tempdir().unwrap();
        let fresh = Store::open(worker.path(), None).unwrap();
        let root_cid = if let Some(overlay) = overlay {
            closure::copy(&**store.cas(), &**fresh.cas(), [overlay.basis]).unwrap();
            closure::delta_transfer(&**store.cas(), &**fresh.cas(), overlay.delta).unwrap();
            let delta = Delta::load(&**fresh.cas(), overlay.delta).unwrap();
            Tree::open(fresh.cas().clone(), profile, overlay.basis)
                .apply(&delta)
                .unwrap()
                .root()
        } else {
            closure::copy(&**store.cas(), &**fresh.cas(), [second.tree]).unwrap();
            second.tree
        };
        assert_eq!(root_cid, second.tree);
        assert!(matches!(
            fresh.create(id, wrong_profile, root_cid, true),
            Err(Error::InvalidLink { .. })
        ));
        Tree::open(fresh.cas().clone(), profile, root_cid)
            .verify()
            .unwrap();
        let restored = fresh
            .create(WorkspaceId([5; 16]), profile, root_cid, true)
            .unwrap();
        let times = |attr: covalence_cas_workspace::Attr| (attr.atime, attr.mtime, attr.ctime);
        assert_eq!(times(restored.getattr(ROOT).unwrap()), times(root));
        if overlay == second.origin {
            let resumed = fresh
                .resume_hosted(
                    id,
                    profile,
                    origin,
                    covalence_cas_workspace::HostedCheckpoint {
                        tree: root_cid,
                        version: second.version,
                        revision: second.cut,
                        successor: 3,
                    },
                )
                .unwrap();
            assert_eq!(times(resumed.getattr(ROOT).unwrap()), times(root));
        }
        let d = restored.lookup(ROOT, b"d").unwrap();
        assert_eq!(times(d), times(dir));
        let found = restored.lookup(d.ino, b"f").unwrap();
        assert_eq!(times(found), times(expected));
        assert_eq!(times(restored.lookup(d.ino, b"link").unwrap()), times(link));
        assert_eq!(
            restored.read(found.ino, 0, 8).unwrap().as_ref(),
            b"contents"
        );
        restored.write(found.ino, 0, b"C").unwrap();
        let after = restored.getattr(found.ino).unwrap();
        assert!(after.mtime < expected.mtime);
        assert_eq!(after.ctime, after.mtime);
        assert_eq!(after.atime, expected.atime);
    }
}

#[test]
fn base_read_provider_is_bounded_to_unchanged_authenticated_content() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), None).unwrap();
    let profile = Profile::TIMESTAMPS_32K;
    let path = Path::parse("file").unwrap();
    let tree = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&path, b"example", false)
        .unwrap();
    let content = tree.content(&path).unwrap();
    let ws = store
        .create(WorkspaceId([7; 16]), profile, tree.root(), true)
        .unwrap();
    let file = ws.lookup(ROOT, b"file").unwrap().ino;
    let got = ws
        .read_with_base(file, 5, 4096, |claim, range| {
            assert_eq!(claim, content);
            assert_eq!(range, 5..7);
            Ok(Some(b"le".as_slice().into()))
        })
        .unwrap();
    assert_eq!(got.as_ref(), b"le");
    assert!(
        ws.read_with_base(file, 5, 4096, |_, _| Ok(Some(b"e".as_slice().into())))
            .is_err()
    );
    assert!(
        ws.read_with_base(file, 7, 4096, |_, _| panic!(
            "EOF must use the authenticated size"
        ))
        .unwrap()
        .is_empty()
    );
    ws.write(file, 0, b"E").unwrap();
    let got = ws
        .read_with_base(file, 0, 7, |_, _| panic!("modified files use the journal"))
        .unwrap();
    assert_eq!(got.as_ref(), b"Example");
}
