//! The writer fence is checked against the journal before every edit and
//! replay; the spool directory is synced before a new spool file is
//! acknowledged; and a local receipt claims only the closure it has.

use std::sync::Arc;

use std::collections::BTreeMap;

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Get};
use covalence_cas_vfs::{Content, Delta, Entry, Path, Profile, Tree, apply, closure, file};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Basis, Closure, Commit, Cut, CutState, Durability, DurabilityClass,
    Error, Kind, LocalClosure, Outcome, ROOT, Receipt, SnapshotRequest, Store, Workspace,
    WorkspaceId,
    fault::{Action, Faults},
};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_sqlite::Connection;

const MIB: usize = 1 << 20;

fn local(id: u8) -> SnapshotRequest {
    SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    }
}

fn committed(outcome: Outcome) -> Receipt {
    match outcome {
        Outcome::Committed(receipt) => receipt,
        Outcome::Pending(cut) => panic!("pending {cut:?}"),
    }
}

/// An origin with small files and one file of several chunks.
fn origin(cas: Arc<dyn Cas>) -> Tree {
    let big: Vec<u8> = (0..3 * MIB + 77).map(|i| (i % 249) as u8).collect();
    Tree::empty(cas, Profile::CANDIDATE)
        .unwrap()
        .write(
            &Path::parse("src/main.rs").unwrap(),
            b"fn main() {}\n",
            false,
        )
        .unwrap()
        .write(&Path::parse("data/inherited.bin").unwrap(), &big, false)
        .unwrap()
}

/// Restore `receipt` from `store` alone: the full tree, then each overlay
/// on its basis, each onto a store that starts empty.
fn restore(store: &Store, receipt: &Receipt) -> Result<(), covalence_cas_vfs::Error> {
    let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
    closure::copy(&**store.cas(), &*fresh, [receipt.tree])?;
    Tree::open(fresh, receipt.profile, receipt.tree).verify()?;
    for overlay in [receipt.origin, receipt.previous].into_iter().flatten() {
        let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
        closure::copy(&**store.cas(), &*fresh, [overlay.basis])?;
        closure::delta_transfer(&**store.cas(), &*fresh, overlay.delta)?;
        let delta = Delta::load(&*fresh, overlay.delta)?;
        let basis = Tree::open(fresh.clone(), receipt.profile, overlay.basis);
        assert_eq!(apply(&basis, &delta)?.root(), receipt.tree);
    }
    Ok(())
}

/// Advance the persisted fence behind the workspace's back, as a newer
/// writer would.
fn advance_fence(workspace: &Workspace) {
    let db = Connection::open(workspace.dir().join("journal.sqlite")).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
    db.execute("UPDATE ws_state SET fence = fence + 1 WHERE id = 1", ())
        .unwrap();
}

#[test]
fn a_newer_fence_stops_edits_and_replays_without_changing_the_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    let file = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"one").unwrap();
    let receipt = committed(workspace.snapshot(local(1)).unwrap());
    let batch = ApplyRequest {
        request_id: [2; 16],
        expected_revision: workspace.info().unwrap().revision,
        edits: vec![ApplyEdit::Mkdir {
            path: Path::parse("d").unwrap(),
        }],
    };
    let revision = workspace.apply(batch.clone()).unwrap();
    // The fence the workspace read, then a newer writer.
    let info = workspace.info().unwrap();
    assert_eq!(workspace.check_fence().unwrap(), info.fence);
    advance_fence(&workspace);
    let fenced = |result: Result<(), Error>| {
        assert!(
            matches!(result, Err(Error::Fenced { fence }) if fence == info.fence),
            "{result:?}"
        );
    };
    fenced(workspace.check_fence().map(|_| ()));
    fenced(workspace.write(file.ino, 0, b"two").map(|_| ()));
    fenced(workspace.unlink(ROOT, b"f", false));
    fenced(workspace.snapshot(local(1)).map(|_| ()));
    fenced(workspace.snapshot(local(3)).map(|_| ()));
    fenced(workspace.apply(batch).map(|_| ()));
    fenced(workspace.commit(&[1; 16], Commit::Local).map(|_| ()));
    // Nothing moved: the revision, the content and the receipt.
    let db = Connection::open(workspace.dir().join("journal.sqlite")).unwrap();
    let persisted: i64 = db
        .query_one_with("SELECT revision FROM ws_state WHERE id = 1", (), |row| {
            row.column(0)
        })
        .unwrap();
    assert_eq!(persisted as u64, revision);
    assert_eq!(&workspace.read(file.ino, 0, 8).unwrap()[..], b"one");
    assert_eq!(
        workspace.cut(&[1; 16]).unwrap().unwrap().receipt,
        Some(receipt)
    );
    assert_eq!(workspace.cut(&[3; 16]).unwrap(), None);
}

#[test]
fn build_replay_rechecks_the_persisted_fence_built() {
    let dir = tempfile::tempdir().unwrap();
    let (workspace, cut) = built_hosted_cut(dir.path());
    let fence = workspace.check_fence().unwrap();
    advance_fence(&workspace);

    assert_fenced(workspace.check_fence(), fence);
    assert_fenced(workspace.snapshot(cut.request), fence);
    assert_fenced(workspace.build(&cut.request.request_id), fence);
    assert_eq!(workspace.pending().unwrap(), Some(cut));
    assert!(workspace.committed_since(0).unwrap().is_empty());
}

#[test]
fn build_replay_rechecks_the_persisted_fence_committed() {
    let dir = tempfile::tempdir().unwrap();
    let (workspace, built) = built_hosted_cut(dir.path());
    let request = built.request;
    let commit = Commit::Hosted {
        pin: "hosted-pin".into(),
        version: built.previous_version + 1,
    };
    let receipt = workspace
        .commit(&request.request_id, commit.clone())
        .unwrap();
    let cut = workspace.cut(&request.request_id).unwrap().unwrap();
    assert_eq!(cut.state, CutState::Committed);
    let fence = workspace.check_fence().unwrap();
    advance_fence(&workspace);

    assert_fenced(workspace.check_fence(), fence);
    assert_fenced(workspace.snapshot(request), fence);
    assert_fenced(workspace.commit(&request.request_id, commit), fence);
    assert_fenced(workspace.build(&request.request_id), fence);
    assert_eq!(workspace.cut(&request.request_id).unwrap(), Some(cut));
    assert_eq!(workspace.committed_since(0).unwrap(), [receipt]);
}

fn built_hosted_cut(dir: &std::path::Path) -> (Workspace, Cut) {
    let store = Store::open(dir, None).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    let Outcome::Pending(cut) = workspace.snapshot(request(1, Durability::Hosted)).unwrap() else {
        panic!("a hosted snapshot committed locally");
    };
    assert_eq!(cut.state, CutState::Built);
    (workspace, cut)
}

#[track_caller]
fn assert_fenced<T: std::fmt::Debug>(result: Result<T, Error>, expected: u64) {
    assert!(
        matches!(result, Err(Error::Fenced { fence }) if fence == expected),
        "{result:?}"
    );
}

#[test]
fn the_spool_directory_is_synced_before_a_new_file_is_acknowledged() {
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let store = Store::open_with(dir.path(), None, faults.clone()).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    let file = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    // No spool file yet: an fsync has no directory entry to sync.
    faults.set("spool.dir", Action::Fail);
    workspace.fsync(file.ino).unwrap();
    assert!(faults.armed("spool.dir"));
    // The first write creates the layer's spool file: the next fsync syncs
    // the directory, then the journal.
    workspace.write(file.ino, 0, b"new file").unwrap();
    assert!(matches!(
        workspace.fsync(file.ino),
        Err(Error::Injected { point: "spool.dir" })
    ));
    workspace.fsync(file.ino).unwrap();
    // The same holds for the cut that freezes a layer with a new file.
    let workspace = {
        drop(workspace);
        store.open_workspace(WorkspaceId::from_u64(1)).unwrap()
    };
    committed(workspace.snapshot(local(1)).unwrap());
    workspace.write(file.ino, 0, b"next layer").unwrap();
    faults.set("spool.dir", Action::Fail);
    assert!(matches!(
        workspace.snapshot(local(2)),
        Err(Error::Injected { point: "spool.dir" })
    ));
    let receipt = committed(workspace.snapshot(local(2)).unwrap());
    let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
    assert_eq!(tree.read(&Path::parse("f").unwrap()).unwrap(), "next layer");
}

/// An attach whose manifest root is present but whose chunk is not fails
/// before anything is recorded.
#[test]
fn an_attach_with_a_missing_child_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    // A file of three chunks stored elsewhere; copy only its index root.
    let elsewhere = MemoryCas::default();
    let bytes: Vec<u8> = (0..2 * MIB + 5).map(|i| (i % 7) as u8).collect();
    let content = file::store(&elsewhere, Profile::CANDIDATE, &bytes).unwrap();
    let root = content.link.cid();
    let key: covalence_lib_cid::Cid = root.into();
    let root_bytes = elsewhere.get(&key).unwrap().unwrap();
    store.cas().put(root_bytes).unwrap();
    let revision = workspace.info().unwrap().revision;
    let result = workspace.apply(ApplyRequest {
        request_id: [1; 16],
        expected_revision: revision,
        edits: vec![ApplyEdit::Attach {
            path: Path::parse("attached.bin").unwrap(),
            link: root,
            executable: false,
        }],
    });
    assert!(
        matches!(result, Err(Error::Incomplete { .. })),
        "{result:?}"
    );
    assert_eq!(workspace.info().unwrap().revision, revision);
    assert!(matches!(
        workspace.lookup(ROOT, b"attached.bin"),
        Err(Error::NotFound)
    ));
}

fn request(id: u8, durability: Durability) -> SnapshotRequest {
    SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability,
    }
}

/// A LOCAL request copies the origin's closure once and claims it whole: a
/// restore then needs no upstream at all.
#[test]
fn a_local_request_hydrates_once_and_restores_offline() {
    let dir = tempfile::tempdir().unwrap();
    let upstream: Arc<dyn Cas> = MemoryCas::default().into_dyn();
    let origin = origin(upstream.clone()).root();
    let attached = file::store(&*upstream, Profile::CANDIDATE, &vec![9u8; MIB + 3]).unwrap();
    let (first, second) = {
        let store = Store::open(dir.path(), Some(upstream.clone())).unwrap();
        let workspace = store
            .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
            .unwrap();
        assert_eq!(
            workspace.local_closure().unwrap(),
            LocalClosure {
                verified: false,
                upstream: true,
                retention: None
            }
        );
        let main = workspace
            .resolve(&Path::parse("src/main.rs").unwrap())
            .unwrap();
        workspace.write(main.ino, 0, b"fn main() { 1 }\n").unwrap();
        // An upstream-only object, attached: copied and checked locally.
        workspace
            .apply(ApplyRequest {
                request_id: [1; 16],
                expected_revision: workspace.info().unwrap().revision,
                edits: vec![ApplyEdit::Attach {
                    path: Path::parse("data/attached.bin").unwrap(),
                    link: attached.link.cid(),
                    executable: false,
                }],
            })
            .unwrap();
        let first = committed(workspace.snapshot(local(2)).unwrap());
        assert_eq!(first.durability, DurabilityClass::LocalJournal);
        let Closure::Local { copied_blocks, .. } = first.closure else {
            panic!("{:?}", first.closure);
        };
        assert!(copied_blocks > 0, "the inherited file was copied once");
        assert!(workspace.local_closure().unwrap().verified);
        workspace.write(main.ino, 0, b"fn main() { 2 }\n").unwrap();
        let second = committed(workspace.snapshot(local(3)).unwrap());
        assert_eq!(
            second.closure,
            Closure::Local {
                copied_blocks: 0,
                copied_bytes: 0
            }
        );
        (first, second)
    };
    // Lose the upstream: both receipts restore from this node alone.
    let store = Store::open(dir.path(), None).unwrap();
    restore(&store, &first).unwrap();
    restore(&store, &second).unwrap();
}

/// The lazy class is one the caller asks for: it names the claim and copies
/// nothing, and a LOCAL request on the same workspace still claims, and
/// makes, a whole local closure.
#[test]
fn a_retained_basis_receipt_is_a_class_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let upstream: Arc<dyn Cas> = MemoryCas::default().into_dyn();
    let origin = origin(upstream.clone()).root();
    let store = Store::open(dir.path(), Some(upstream.clone())).unwrap();
    // Without a claim, the lazy class is refused before any cut.
    let plain = store
        .create(WorkspaceId::from_u64(2), Profile::CANDIDATE, origin, true)
        .unwrap();
    assert!(matches!(
        plain.snapshot(request(1, Durability::LocalDeltaOnRetainedBasis)),
        Err(Error::Invalid { .. })
    ));
    assert_eq!(plain.pending().unwrap(), None);
    let workspace = store
        .create_with(
            WorkspaceId::from_u64(1),
            Profile::CANDIDATE,
            origin,
            true,
            Some("seal:origin-1".into()),
        )
        .unwrap();
    assert_eq!(
        workspace.local_closure().unwrap(),
        LocalClosure {
            verified: false,
            upstream: true,
            retention: Some("seal:origin-1".into())
        }
    );
    let main = workspace
        .resolve(&Path::parse("src/main.rs").unwrap())
        .unwrap();
    workspace.write(main.ino, 0, b"fn main() { 1 }\n").unwrap();
    let lazy = committed(
        workspace
            .snapshot(request(1, Durability::LocalDeltaOnRetainedBasis))
            .unwrap(),
    );
    assert_eq!(lazy.durability, DurabilityClass::LocalDeltaOnRetainedBasis);
    assert_eq!(
        lazy.closure,
        Closure::RetainedBasis {
            claim: "seal:origin-1".into()
        }
    );
    assert!(!workspace.local_closure().unwrap().verified);
    // The inherited file is only upstream: a restore from this node alone
    // fails, and a check that copies nothing fails and changes nothing.
    let offline = Store::open(dir.path(), None).unwrap();
    assert!(restore(&offline, &lazy).is_err());
    assert!(matches!(
        workspace.verify_closure(false),
        Err(Error::Incomplete { .. })
    ));
    assert!(!workspace.local_closure().unwrap().verified);
    // A LOCAL request never comes back as the lazy class: it copies.
    workspace.write(main.ino, 0, b"fn main() { 2 }\n").unwrap();
    let whole = committed(workspace.snapshot(local(2)).unwrap());
    assert_eq!(whole.durability, DurabilityClass::LocalJournal);
    let Closure::Local { copied_blocks, .. } = whole.closure else {
        panic!("{:?}", whole.closure);
    };
    assert!(copied_blocks > 0);
    assert!(workspace.local_closure().unwrap().verified);
    restore(&offline, &whole).unwrap();
}

/// A closure whose blocks are all present but whose structure lies gets no
/// LOCAL receipt, and an attach of such a file is refused.
#[test]
fn a_complete_but_malformed_closure_gets_no_local_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    // A file entry that claims ten bytes of a three-byte block.
    let lie = Content {
        link: file::store(&**store.cas(), Profile::CANDIDATE, b"abc")
            .unwrap()
            .link,
        size: 10,
    };
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .insert(&Path::parse("lie.txt").unwrap(), Entry::file(lie))
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    let error = workspace.snapshot(local(1)).unwrap_err();
    assert!(matches!(error, Error::Fs { .. }), "{error:?}");
    assert_eq!(workspace.pending().unwrap(), None, "no cut was taken");
    assert_eq!(workspace.info().unwrap().version, 0);
    assert!(!workspace.local_closure().unwrap().verified);

    // An index whose children's lengths lie: every block present.
    let chunk = |byte: u8| {
        file::store(&**store.cas(), Profile::CANDIDATE, &[byte; 10])
            .unwrap()
            .link
            .cid()
    };
    let record = Value::Map(BTreeMap::from([
        (
            "$type".to_owned(),
            Value::String("vc.cov.fs.x1.file".to_owned()),
        ),
        (
            "children".to_owned(),
            Value::List(vec![
                Value::List(vec![Value::Integer(MIB as i64), Value::Link(chunk(1))]),
                Value::List(vec![Value::Integer(MIB as i64), Value::Link(chunk(2))]),
            ]),
        ),
    ]));
    let bytes = record.encode().unwrap();
    let index = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    store.cas().put(bytes.into()).unwrap();
    let healthy = store
        .create(
            WorkspaceId::from_u64(2),
            Profile::CANDIDATE,
            Tree::empty(store.cas().clone(), Profile::CANDIDATE)
                .unwrap()
                .root(),
            true,
        )
        .unwrap();
    let revision = healthy.info().unwrap().revision;
    let result = healthy.apply(ApplyRequest {
        request_id: [1; 16],
        expected_revision: revision,
        edits: vec![ApplyEdit::Attach {
            path: Path::parse("lying.bin").unwrap(),
            link: index,
            executable: false,
        }],
    });
    assert!(result.is_err(), "{result:?}");
    assert_eq!(healthy.info().unwrap().revision, revision);
}
