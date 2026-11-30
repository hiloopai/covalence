#![cfg(target_os = "linux")]

use std::{io, sync::Arc};

use covalence_cas_mount::{
    backend::{
        Apply, Backend, Basis, ControlError, Durability, Edit, Outcome, Overlay, Receipt,
        Retention, SOURCE_PROFILE, Snapshot,
    },
    control::{Engine, FRAME_SIZE, SNAPSHOT},
};
use covalence_cas_mount_workspace::Adapter;
use covalence_cas_vfs::{Profile, Tree};
use covalence_cas_workspace::{ROOT, Store, Workspace, WorkspaceId};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn workspace(temp: &tempfile::TempDir) -> Result<Workspace> {
    let store = Store::open(temp.path(), None)?;
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?.root();
    Ok(store.create(WorkspaceId::from_u64(19), Profile::CANDIDATE, origin, true)?)
}

#[test]
fn a_fenced_adapter_does_not_invoke_the_hosted_handler() -> Result {
    let temp = tempfile::tempdir()?;
    let workspace = workspace(&temp)?;
    let id = workspace.info()?.id;
    let adapter = Adapter::bind_with_snapshot(workspace, |_, _| panic!("stale callback"))?;
    let db = covalence_lib_sqlite::Connection::open(
        temp.path()
            .join("workspaces")
            .join(id.to_hex())
            .join("journal.sqlite"),
    )?;
    assert_eq!(
        db.execute_changed("UPDATE ws_state SET fence = fence + 1 WHERE id = 1", ())?,
        1
    );
    let request = Snapshot {
        request_id: [51; 16],
        basis: Basis::Both,
        durability: Durability::Hosted,
    };
    assert!(matches!(
        adapter.snapshot(request),
        Err(ControlError::Fenced)
    ));
    Ok(())
}

#[test]
fn hosted_policy_has_no_local_fallback_and_shares_the_edit_journal() -> Result {
    let temp = tempfile::tempdir()?;
    let workspace = workspace(&temp)?;
    let request = Snapshot {
        request_id: [5; 16],
        basis: Basis::Origin,
        durability: Durability::Hosted,
    };
    let adapter = Adapter::bind_with_snapshot(workspace.clone(), move |bound, received| {
        assert_eq!(received.basis, request.basis);
        assert_eq!(received.request_id, request.request_id);
        let info = bound.info().map_err(io::Error::from)?;
        assert_eq!((info.id, info.revision), (WorkspaceId::from_u64(19), 1));
        match received.durability {
            Durability::Local | Durability::Synthetic => Err(ControlError::Unsupported),
            Durability::Hosted => Err(ControlError::Busy { pending: [9; 16] }),
        }
    })?;
    adapter.apply(Apply {
        request_id: [1; 16],
        expected_revision: 0,
        edits: &[Edit::Mkdir(b"from-apply")],
    })?;
    let dir = adapter.lookup(ROOT, b"from-apply")?;
    adapter.forget(dir.ino, 1);
    for durability in [Durability::Local, Durability::Synthetic] {
        assert!(matches!(
            adapter.snapshot(Snapshot {
                durability,
                ..request
            }),
            Err(ControlError::Unsupported)
        ));
    }
    assert!(
        matches!(adapter.snapshot(request), Err(ControlError::Busy { pending }) if pending == [9; 16])
    );
    assert!(workspace.cut(&request.request_id)?.is_none());
    assert_eq!(workspace.info()?.version, 0);
    Ok(())
}

#[test]
fn wire_preserves_handler_pin_and_achieved_durability() -> Result {
    use std::sync::atomic::{AtomicBool, Ordering};

    let temp = tempfile::tempdir()?;
    let workspace = workspace(&temp)?;
    let tree = Tree::open(
        workspace.cas().clone(),
        workspace.profile(),
        workspace.info()?.origin,
    );
    let root = tree.root().into();
    let delta = tree.diff(&tree)?.0.into();
    let pin = *b"0123456789abcdef";
    let first = AtomicBool::new(true);
    let injected = Adapter::bind_with_snapshot(workspace, move |_, request| {
        assert_eq!(
            request,
            Snapshot {
                request_id: [7; 16],
                basis: Basis::Previous,
                durability: Durability::Hosted,
            }
        );
        if first.swap(false, Ordering::Relaxed) {
            return Ok(Outcome::Pending {
                cut: 37,
                retry_before: u64::MAX,
            });
        }
        Ok(Outcome::Sealed(Box::new(Receipt {
            request_id: request.request_id,
            profile: SOURCE_PROFILE,
            previous_version: 13,
            version: 14,
            durability: Durability::Hosted,
            retention: Retention::Pin(pin),
            cut: 37,
            tree: root,
            origin: None,
            previous: Some(Overlay { basis: root, delta }),
        })))
    })?;
    let fence = injected.fence();
    let engine = Engine::new(65534, fence, Arc::new(injected));
    let mut frame = [0; FRAME_SIZE];
    frame[..2].copy_from_slice(&1u16.to_le_bytes());
    frame[2..4].copy_from_slice(&(FRAME_SIZE as u16).to_le_bytes());
    frame[8..24].fill(7);
    frame[32..36].copy_from_slice(&2u32.to_le_bytes());
    frame[36..40].copy_from_slice(&2u32.to_le_bytes());
    let dispatch = || {
        engine
            .dispatch(65534, fence, SNAPSHOT, &frame)
            .map_err(io::Error::from_raw_os_error)
    };
    let pending = dispatch()?;
    assert_eq!(&pending[40..44], &2u32.to_le_bytes());
    assert_eq!(&pending[376..384], &37u64.to_le_bytes());
    let reply = dispatch()?;
    assert_eq!(&reply[8..24], &[7; 16]);
    assert_eq!(&reply[40..44], &1u32.to_le_bytes());
    assert_eq!(&reply[48..56], &37u64.to_le_bytes());
    assert_eq!(&reply[376..384], &14u64.to_le_bytes());
    assert_eq!(&reply[396..400], &1u32.to_le_bytes());
    assert_eq!(&reply[400..416], &pin);
    assert_eq!(&reply[416..420], &2u32.to_le_bytes());
    Ok(())
}
