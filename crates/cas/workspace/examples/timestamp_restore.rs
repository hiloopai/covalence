//! Stage a timestamp receipt or restore it without any source workspace journal.

use std::{path::Path, sync::Arc};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_vfs::{Delta, Tree, closure};
use covalence_cas_workspace::{
    Basis, Durability, Outcome, SnapshotRequest, Store, WorkspaceId, receipt,
};

fn id(text: &str) -> WorkspaceId {
    WorkspaceId::from_hex(text).expect("workspace ID")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [op, state, workspace, request, output] if op == "snapshot" => {
            let store = Store::open(state, None)?;
            let workspace = store.open_workspace(id(workspace))?;
            assert!(workspace.profile().has_timestamps());
            let Outcome::Committed(receipt) = workspace.snapshot(SnapshotRequest {
                request_id: id(request).0,
                basis: Basis::Both,
                durability: Durability::Local,
            })? else { return Err("local receipt did not commit".into()) };
            println!("tree={} origin={:?} previous={:?}", receipt.tree, receipt.origin, receipt.previous);
            std::fs::write(output, receipt::encode(&receipt)?)?;
            workspace.close_clean()?;
        }
        [op, source, input, mode, state, workspace] if op == "restore" => {
            let receipt = receipt::decode(&std::fs::read(input)?)?;
            assert!(receipt.profile.has_timestamps());
            assert!(!Path::new(state).exists(), "fresh worker state must not exist");
            let source = Arc::new(SqliteCas::open(source)?);
            let target = Store::open(state, None)?;
            let cas = target.cas();
            let overlay = match mode.as_str() {
                "full" => None,
                "origin" => Some(receipt.origin.ok_or("no origin overlay")?),
                "previous" => Some(receipt.previous.ok_or("no previous overlay")?),
                _ => return Err("expected full, origin or previous".into()),
            };
            let tree = if let Some(overlay) = overlay {
                closure::copy(&*source, &**cas, [overlay.basis])?;
                closure::delta_transfer(&*source, &**cas, overlay.delta)?;
                let delta = Delta::load(&**cas, overlay.delta)?;
                Tree::open(cas.clone(), receipt.profile, overlay.basis).apply(&delta)?
            } else {
                closure::copy(&*source, &**cas, [receipt.tree])?;
                Tree::open(cas.clone(), receipt.profile, receipt.tree)
            };
            assert_eq!(tree.root(), receipt.tree);
            tree.verify()?;
            target.create(id(workspace), receipt.profile, tree.root(), true)?.close_clean()?;
            println!("restored {} via {mode}", receipt.tree);
        }
        _ => return Err("usage: timestamp_restore snapshot STATE ID REQUEST OUT | restore BLOCKS RECEIPT MODE STATE ID".into()),
    }
    Ok(())
}
