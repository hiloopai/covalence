use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Path, Profile, Tree, file};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Basis, Durability, Error, Kind, Outcome, ROOT, SnapshotRequest, Store,
    WorkspaceId,
};
use serde_json::Value;

const ID: WorkspaceId = WorkspaceId([15; 16]);
const PROFILE: Profile = Profile::CANDIDATE;

#[test]
fn borrowed_names_and_directory_links_follow_the_committed_revision() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let tree = Tree::empty(store.cas().clone(), PROFILE).unwrap();
    let ws = store.create(ID, PROFILE, tree.root(), true).unwrap();
    ws.configure_local_read_cache(true, 0).unwrap();
    for _ in 0..2 {
        assert!(matches!(ws.lookup(ROOT, b"child"), Err(Error::NotFound)));
        assert_eq!(ws.directory_link_count(ROOT).unwrap(), 2);
    }
    let child = ws
        .create(ROOT, b"child", Kind::Directory, None, None)
        .unwrap();
    for _ in 0..2 {
        assert_eq!(ws.lookup(ROOT, b"child").unwrap(), child);
        assert_eq!(ws.directory_link_count(ROOT).unwrap(), 3);
    }
    ws.unlink(ROOT, b"child", true).unwrap();
    assert!(matches!(ws.lookup(ROOT, b"child"), Err(Error::NotFound)));
    assert_eq!(ws.directory_link_count(ROOT).unwrap(), 2);
}

#[test]
fn observations_follow_the_lean_edit_cut_and_external_batch_trace() {
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/mount-cache.json"
    ))
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let path = Path::parse("f").unwrap();
    let tree = Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .write(&path, b"A", false)
        .unwrap();
    let ws = store.create(ID, PROFILE, tree.root(), true).unwrap();
    ws.configure_local_read_cache(true, 4096).unwrap();
    let external = ws.clone();
    let initial = ws.lookup(ROOT, b"f").unwrap().ino;
    ws.open(initial, false).unwrap();
    ws.forget(initial, 1);
    for (n, row) in rows.iter().enumerate() {
        let op = row["op"].as_str().unwrap();
        match op {
            "warm" | "warm-negative" => (),
            "unrelated edit" => {
                external
                    .create(ROOT, b"peer", Kind::Directory, None, None)
                    .unwrap();
            }
            "write" => assert_eq!(external.write(initial, 0, b"B").unwrap(), 1),
            "cut" => {
                let outcome = external
                    .snapshot(SnapshotRequest {
                        request_id: [1; 16],
                        basis: Basis::Both,
                        durability: Durability::Local,
                    })
                    .unwrap();
                let Outcome::Committed(receipt) = outcome else {
                    panic!("expected local cut")
                };
                let snapshot = Tree::open(store.cas().clone(), PROFILE, receipt.tree);
                assert_eq!(snapshot.read(&path).unwrap().as_ref(), b"B");
            }
            "remove" | "attach" => {
                let edit = if op == "remove" {
                    ApplyEdit::Remove { path: path.clone() }
                } else {
                    let content = file::store(store.cas().as_ref(), PROFILE, b"C").unwrap();
                    ApplyEdit::Attach {
                        path: path.clone(),
                        link: content.link.cid(),
                        executable: true,
                    }
                };
                external
                    .apply(ApplyRequest {
                        request_id: [n as u8 + 10; 16],
                        expected_revision: external.info().unwrap().revision,
                        edits: vec![edit],
                    })
                    .unwrap();
            }
            _ => panic!("unknown vector step {op}"),
        }
        for _ in 0..2 {
            match (row["expected"].as_str(), ws.lookup(ROOT, b"f")) {
                (Some(text), Ok(attr)) => {
                    assert!(ws.is_linked(attr.ino).unwrap());
                    assert_eq!(ws.getattr(attr.ino).unwrap(), attr);
                    assert_eq!(ws.read(attr.ino, 0, 8).unwrap().as_ref(), text.as_bytes());
                    ws.forget(attr.ino, 1);
                }
                (None, Err(Error::NotFound)) => assert!(!ws.is_linked(initial).unwrap()),
                other => panic!("{op}: {other:?}"),
            }
        }
    }
    assert_eq!(ws.read(initial, 0, 8).unwrap().as_ref(), b"B");
    ws.close(initial);
}

#[test]
fn only_checked_local_data_enters_the_range_cache() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let tree = Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .write(&Path::parse("f").unwrap(), b"basis-payload", false)
        .unwrap();
    let ws = store.create(ID, PROFILE, tree.root(), true).unwrap();
    ws.configure_local_read_cache(true, 4096).unwrap();
    let ino = ws.lookup(ROOT, b"f").unwrap().ino;
    let db = covalence_lib_sqlite::Connection::open(temp.path().join("blocks.sqlite")).unwrap();
    let expect_cold = || {
        assert_eq!(
            db.execute_changed(
                "UPDATE blobs SET data=x'ff' WHERE data=cast('basis-payload' as blob)",
                ()
            )
            .unwrap(),
            1
        );
        assert!(ws.read(ino, 0, 5).is_err());
        assert_eq!(
            db.execute_changed(
                "UPDATE blobs SET data=cast('basis-payload' as blob) WHERE data=x'ff'",
                ()
            )
            .unwrap(),
            1
        );
        // Repair and prime this exact key for the next boundary.
        assert_eq!(ws.read(ino, 0, 5).unwrap().as_ref(), b"basis");
    };
    let request = SnapshotRequest {
        request_id: [32; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    expect_cold();
    assert_eq!(
        db.execute_changed(
            "UPDATE blobs SET data=x'ff' WHERE data=cast('basis-payload' as blob)",
            (),
        )
        .unwrap(),
        1
    );
    ws.create(ROOT, b"peer", Kind::Directory, None, None)
        .unwrap();
    assert_eq!(ws.read(ino, 0, 5).unwrap().as_ref(), b"basis");
    assert!(ws.read(ino, 1, 5).is_err());
    assert_eq!(
        db.execute_changed(
            "UPDATE blobs SET data=cast('basis-payload' as blob) WHERE data=x'ff'",
            (),
        )
        .unwrap(),
        1
    );
    ws.capture(request).unwrap();
    expect_cold();
    assert!(matches!(
        ws.snapshot(request).unwrap(),
        Outcome::Committed(_)
    ));
    expect_cold();
    let remote_dir = tempfile::tempdir().unwrap();
    let upstream = MemoryCas::default().into_dyn();
    let root = Tree::empty(upstream.clone(), PROFILE).unwrap().root();
    let layered = Store::open(remote_dir.path(), Some(upstream))
        .unwrap()
        .create(ID, PROFILE, root, true)
        .unwrap();
    assert!(layered.configure_local_read_cache(true, 0).is_err());
    assert!(layered.configure_local_read_cache(false, 1).is_err());
}

#[test]
fn warm_bindings_and_ranges_follow_truncate_rename_and_unlink() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let tree = Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .write(&Path::parse("from").unwrap(), b"basis", false)
        .unwrap()
        .write(&Path::parse("to").unwrap(), b"destination", false)
        .unwrap();
    let ws = store.create(ID, PROFILE, tree.root(), true).unwrap();
    ws.configure_local_read_cache(true, 4096).unwrap();
    let from = ws.lookup(ROOT, b"from").unwrap().ino;
    let to = ws.lookup(ROOT, b"to").unwrap().ino;
    assert_eq!(ws.read(from, 0, 8).unwrap().as_ref(), b"basis");
    assert!(ws.is_linked(to).unwrap());

    ws.setattr(from, Some(2), None).unwrap();
    assert_eq!(ws.read(from, 0, 8).unwrap().as_ref(), b"ba");
    assert_eq!(ws.lookup(ROOT, b"from").unwrap().size, 2);
    ws.rename(ROOT, b"from", ROOT, b"to", false).unwrap();
    assert!(matches!(ws.lookup(ROOT, b"from"), Err(Error::NotFound)));
    assert_eq!(ws.lookup(ROOT, b"to").unwrap().ino, from);
    assert!(!ws.is_linked(to).unwrap());
    assert!(ws.is_linked(from).unwrap());
    ws.unlink(ROOT, b"to", false).unwrap();
    assert!(matches!(ws.lookup(ROOT, b"to"), Err(Error::NotFound)));
    assert!(!ws.is_linked(from).unwrap());
    assert_eq!(ws.read(from, 0, 8).unwrap().as_ref(), b"ba");
}
