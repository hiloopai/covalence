#![cfg(target_os = "linux")]

use covalence_cas_memory::MemoryCas;
use covalence_cas_mount::backend::{
    Apply, Backend, Basis, ControlError, Durability, Edit, Outcome, Snapshot,
};
use covalence_cas_mount_workspace::Adapter;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Delta, Path, Profile, Tree, file};
use covalence_cas_workspace::{Store, WorkspaceId};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn request() -> Snapshot {
    Snapshot {
        request_id: [47; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    }
}

#[test]
fn absent_attached_manifest_chunks_do_not_earn_local_receipts() -> Result {
    let temp = tempfile::tempdir()?;
    let store = Store::open(temp.path(), None)?;
    let profile = Profile::CANDIDATE;
    let origin = Tree::empty(store.cas().clone(), profile)?.root();
    let workspace = store.create(WorkspaceId::from_u64(1), profile, origin, true)?;
    let adapter = Adapter::bind(workspace.clone())?;
    let staging = MemoryCas::default().into_dyn();
    let bytes = vec![0x5a; profile.chunk_size() as usize + 1];
    let manifest = file::store(staging.as_ref(), profile, &bytes)?.link.cid();
    store.cas().put(staging.get(&manifest.into())?.unwrap())?;
    let attach = adapter.apply(Apply {
        request_id: [46; 16],
        expected_revision: 0,
        edits: &[Edit::Attach(b"attached", manifest.into(), false)],
    });
    match attach {
        Ok(1) => assert!(
            matches!(adapter.snapshot(request()), Err(ControlError::Io(error)) if error.raw_os_error() == Some(libc::EIO))
        ),
        Err(ControlError::InvalidLink(link)) => assert_eq!(link, manifest.into()),
        Err(ControlError::Io(error)) => {
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            assert_eq!(workspace.info()?.revision, 0);
        }
        other => panic!("unexpected attach result: {other:?}"),
    }
    assert_eq!(workspace.info()?.version, 0);
    assert!(workspace.committed_since(0)?.is_empty());
    Ok(())
}

fn restore_after_losing_upstream(attach: bool, retention: Option<&str>) -> Result {
    let temp = tempfile::tempdir()?;
    let profile = Profile::CANDIDATE;
    let id = WorkspaceId::from_u64(1);
    let name: &[u8] = if attach { b"attached" } else { b"inherited" };
    let path = Path::parse(name)?;
    let bytes = vec![0x7c; profile.chunk_size() as usize + 1];
    let receipt = {
        let upstream = MemoryCas::default().into_dyn();
        let store = Store::open(temp.path(), Some(upstream.clone()))?;
        let (basis, edit) = if attach {
            let manifest = file::store(upstream.as_ref(), profile, &bytes)?.link.cid();
            (
                Tree::empty(store.cas().clone(), profile)?,
                Edit::Attach(b"attached", manifest.into(), false),
            )
        } else {
            (
                Tree::empty(upstream.clone(), profile)?.write(&path, &bytes, false)?,
                Edit::Mkdir(b"new"),
            )
        };
        let workspace = store.create_with(
            id,
            profile,
            basis.root(),
            true,
            retention.map(str::to_owned),
        )?;
        let adapter = Adapter::bind(workspace)?;
        adapter.apply(Apply {
            request_id: [46; 16],
            expected_revision: 0,
            edits: &[edit],
        })?;
        let Outcome::Sealed(receipt) = adapter.snapshot(request())? else {
            panic!("pending LOCAL snapshot");
        };
        receipt
    };
    let offline = Store::open(temp.path(), None)?;
    let tree = Tree::open(offline.cas().clone(), profile, receipt.tree.cast()?);
    assert_eq!(tree.read(&path)?.as_ref(), bytes);
    for overlay in [receipt.origin.unwrap(), receipt.previous.unwrap()] {
        let basis = Tree::open(offline.cas().clone(), profile, overlay.basis.cast()?);
        let delta = Delta::load(offline.cas().as_ref(), overlay.delta.cast()?)?;
        let rebuilt = basis.apply(&delta)?;
        assert_eq!(rebuilt.root(), tree.root());
        rebuilt.verify()?;
    }
    let reopened = Adapter::bind(offline.open_workspace(id)?)?;
    assert_eq!(reopened.snapshot(request())?, Outcome::Sealed(receipt));
    Ok(())
}

#[test]
fn local_receipt_restores_inherited_tree_and_both_overlays_without_upstream() -> Result {
    restore_after_losing_upstream(false, None)
}

#[test]
fn local_receipt_restores_attached_manifest_and_both_overlays_without_upstream() -> Result {
    restore_after_losing_upstream(true, None)
}

#[test]
fn wire_local_hydrates_even_with_a_retained_basis() -> Result {
    restore_after_losing_upstream(false, Some("retained-origin"))
}

#[test]
fn a_lazy_receipt_cannot_replay_as_wire_local() -> Result {
    let temp = tempfile::tempdir()?;
    let profile = Profile::CANDIDATE;
    let upstream = MemoryCas::default().into_dyn();
    let basis = Tree::empty(upstream.clone(), profile)?;
    let store = Store::open(temp.path(), Some(upstream))?;
    let workspace = store.create_with(
        WorkspaceId::from_u64(1),
        profile,
        basis.root(),
        true,
        Some("retained-origin".into()),
    )?;
    let adapter = Adapter::bind(workspace.clone())?;
    let conditional = Snapshot {
        request_id: [48; 16],
        ..request()
    };
    let prior = workspace.snapshot(covalence_cas_workspace::SnapshotRequest {
        request_id: conditional.request_id,
        basis: covalence_cas_workspace::Basis::Both,
        durability: covalence_cas_workspace::Durability::LocalDeltaOnRetainedBasis,
    })?;
    assert!(
        matches!(prior, covalence_cas_workspace::Outcome::Committed(receipt) if matches!(receipt.closure, covalence_cas_workspace::Closure::RetainedBasis { .. }))
    );
    assert!(!workspace.local_closure()?.verified);
    assert!(matches!(
        adapter.snapshot(conditional),
        Err(ControlError::RequestMismatch)
    ));
    assert_eq!(workspace.info()?.version, 1);
    assert!(matches!(adapter.snapshot(request())?, Outcome::Sealed(_)));
    assert!(workspace.local_closure()?.verified);
    assert_eq!(workspace.info()?.version, 2);
    Ok(())
}

#[test]
fn unavailable_retained_origin_gets_no_wire_local_cut() -> Result {
    let temp = tempfile::tempdir()?;
    let id = WorkspaceId::from_u64(1);
    let profile = Profile::CANDIDATE;
    {
        let upstream = MemoryCas::default().into_dyn();
        let basis = Tree::empty(upstream.clone(), profile)?.write(
            &Path::parse("inherited")?,
            b"upstream only",
            false,
        )?;
        let store = Store::open(temp.path(), Some(upstream))?;
        store.create_with(
            id,
            profile,
            basis.root(),
            true,
            Some("retained-origin".into()),
        )?;
    }
    let offline = Store::open(temp.path(), None)?;
    let workspace = offline.open_workspace(id)?;
    let adapter = Adapter::bind(workspace.clone())?;
    assert!(adapter.snapshot(request()).is_err());
    assert!(workspace.cut(&request().request_id)?.is_none());
    assert_eq!(workspace.info()?.version, 0);
    assert!(workspace.committed_since(0)?.is_empty());
    Ok(())
}
