#![cfg(target_os = "linux")]

use covalence_cas_mount::control::{Engine, FRAME_SIZE, GET_INFO, INFO_V2};
use covalence_cas_mount_workspace::Adapter;
use covalence_cas_vfs::{Profile, Tree};
use covalence_cas_workspace::{Store, WorkspaceId};
use std::sync::Arc;

#[test]
fn rolling_read_never_aliases_equal_low_halves() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let store = Store::open(tmp.path(), None)?;
    let root = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?.root();
    for id in [1u128, (1 << 120) | 1] {
        let ws = store.create(
            WorkspaceId(id.to_be_bytes()),
            Profile::CANDIDATE,
            root,
            true,
        )?;
        let engine = Engine::new(42, 1, Arc::new(Adapter::bind(ws)?));
        let mut request = [0u8; FRAME_SIZE];
        request[..4].copy_from_slice(&[2, 0, 0, 2]);
        let v2 = engine.dispatch(42, 1, INFO_V2, &request).unwrap();
        assert_eq!(&v2[192..208], &id.to_be_bytes());
        request[0] = 1;
        let v1 = engine.dispatch(42, 1, GET_INFO, &request);
        if id == 1 {
            assert_eq!(&v1.unwrap()[120..128], &1u64.to_le_bytes());
        } else {
            assert_eq!(v1.unwrap_err(), libc::EOVERFLOW);
        }
    }
    Ok(())
}
