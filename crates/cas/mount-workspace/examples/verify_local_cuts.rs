//! Offline companion to `tests/mounted_fork.py`. Open only after the worker exits.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;
    use covalence_cas_vfs::{Delta, Tree, closure};
    use covalence_cas_workspace::{Store, WorkspaceId};
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [state, left, right] = args.as_slice() else {
        return Err("expected STATE LEFT RIGHT".into());
    };
    let store = Store::open(state, None)?;
    for (label, id) in [("left", left), ("right", right)] {
        let workspace = store.open_workspace(WorkspaceId::from_hex(id).ok_or("invalid id")?)?;
        let info = workspace.info()?;
        let receipts = workspace.committed_since(0)?;
        assert_eq!(receipts.len(), 2);
        for (index, r) in receipts.iter().enumerate() {
            assert_eq!(
                (r.previous_version, r.version),
                (index as u64, index as u64 + 1)
            );
            let cas = store.cas();
            let full = Tree::open(cas.clone(), r.profile, r.tree);
            full.verify()?;
            let origin = r.origin.ok_or("missing origin")?;
            let previous = r.previous.ok_or("missing previous")?;
            assert_eq!(origin.basis, info.origin);
            assert_eq!(
                previous.basis,
                if index == 0 {
                    info.origin
                } else {
                    receipts[index - 1].tree
                }
            );
            for pair in [origin, previous] {
                let fresh = MemoryCas::default().into_dyn();
                closure::copy(cas.as_ref(), fresh.as_ref(), [pair.basis])?;
                closure::delta_transfer(cas.as_ref(), fresh.as_ref(), pair.delta)?;
                let delta = Delta::load(fresh.as_ref(), pair.delta)?;
                let restored = Tree::open(fresh, r.profile, pair.basis).apply(&delta)?;
                restored.verify()?;
                assert_eq!(restored.root(), full.root());
            }
            if label == "right" && index == 1 {
                assert_eq!(r.tree, info.origin);
                assert_ne!(r.tree, previous.basis);
                assert!(Delta::load(cas.as_ref(), origin.delta)?.is_empty());
                assert!(!Delta::load(cas.as_ref(), previous.delta)?.is_empty());
            }
        }
        println!("{label}: verified two full roots and four basis-labelled replays");
    }
    println!("right: A->B->A has empty origin changes; previous delta undoes B");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("requires local Linux journal");
}
