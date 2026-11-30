//! The filesystem acceptance fixture, driven through a workspace with ordinary file
//! operations, must give exactly the trees and deltas built directly by the filesystem crate.

mod common;

use std::{path::Path, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Delta, Tree, apply, closure, fixture::Scenario};
use covalence_cas_workspace::{DurabilityClass, Store, WorkspaceId};

use common::{apply_step, snapshot_both};

#[test]
fn acceptance_scenario_through_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let scenario = Scenario::acceptance();
    let json = scenario.json().clone();
    let model: serde_json::Value = serde_json::from_reader(
        std::fs::File::open(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../prototypes/cas-provider-laws/vectors/vfs.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let id = WorkspaceId::from_hex(model["fork"]["parentHex"].as_str().unwrap()).unwrap();
    let mut request = 100;

    let (built, receipt1) = {
        let store = Store::open(dir.path(), None).unwrap();
        let built = scenario.build(store.cas().clone()).unwrap();
        let origin = built.tree("origin").root();
        let workspace = store.create(id, built.profile, origin, true).unwrap();
        apply_step(&workspace, &built, &json, "edit", &mut request);
        // A restart between edits loses nothing.
        drop(workspace);
        let workspace = store.open_workspace(id).unwrap();
        apply_step(&workspace, &built, &json, "restructure", &mut request);
        let receipt1 = snapshot_both(&workspace, 1);
        (built, receipt1)
    };
    let snapshot1 = built.tree("snapshot1").root();
    assert_eq!(receipt1.tree, snapshot1);
    let origin = built.tree("origin").root();
    let origin1 = receipt1.origin.unwrap();
    let previous1 = receipt1.previous.unwrap();
    assert_eq!(origin1.basis, origin);
    assert_eq!(origin1.delta, built.delta("origin_to_snapshot1").0);
    // The first previous basis is the origin.
    assert_eq!(previous1, origin1);
    assert_eq!(previous1.delta, built.delta("previous_to_snapshot1").0);
    assert_eq!(receipt1.previous_version, 0);
    assert_eq!(receipt1.version, 1);
    assert_eq!(receipt1.durability, DurabilityClass::LocalJournal);

    // Daemon restart, then the full revert.
    let store = Store::open(dir.path(), None).unwrap();
    let workspace = store.open_workspace(id).unwrap();
    // A retry of the first request replays its receipt.
    assert_eq!(snapshot_both(&workspace, 1), receipt1);
    apply_step(&workspace, &built, &json, "revert", &mut request);
    let receipt2 = snapshot_both(&workspace, 2);
    assert_eq!(receipt2.tree, origin, "a full revert gives the origin CID");
    assert_eq!(receipt2.tree, built.tree("snapshot2").root());
    let origin2 = receipt2.origin.unwrap();
    let previous2 = receipt2.previous.unwrap();
    assert_eq!(origin2.basis, origin);
    assert_eq!(origin2.delta, built.delta("origin_to_snapshot2").0);
    assert_eq!(previous2.basis, snapshot1);
    assert_eq!(previous2.delta, built.delta("previous_to_snapshot2").0);
    assert_eq!((receipt2.previous_version, receipt2.version), (1, 2));
    let cas = store.cas().clone();
    // Bind logical roots A/B to the separately constructed source-profile CIDs.
    // The fixture includes an executable-bit-only edit and its reversal.
    let roots = [origin, snapshot1];
    for (receipt, row) in [&receipt1, &receipt2]
        .into_iter()
        .zip(model["cuts"].as_array().unwrap()[..2].iter())
    {
        assert_eq!(receipt.workspace, id);
        assert_eq!(row["version"], receipt.version);
        assert_eq!(receipt.tree, roots[row["full"].as_u64().unwrap() as usize]);
        assert_eq!(
            receipt.previous.unwrap().basis,
            roots[row["previous"].as_u64().unwrap() as usize]
        );
        for (overlay, field) in [
            (receipt.origin.unwrap(), "originEmpty"),
            (receipt.previous.unwrap(), "previousEmpty"),
        ] {
            assert_eq!(
                row[field],
                Delta::load(&*cas, overlay.delta).unwrap().is_empty()
            );
        }
    }

    // Each overlay replays on its basis, on a store that has only the
    // basis and the overlay's transfer.
    for (receipt, overlay) in [
        (&receipt1, origin1),
        (&receipt2, origin2),
        (&receipt2, previous2),
    ] {
        let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
        closure::copy(&*cas, &*fresh, [overlay.basis]).unwrap();
        closure::delta_transfer(&*cas, &*fresh, overlay.delta).unwrap();
        let delta = Delta::load(&*fresh, overlay.delta).unwrap();
        let basis = Tree::open(fresh.clone(), built.profile, overlay.basis);
        let result = apply(&basis, &delta).unwrap();
        assert_eq!(result.root(), receipt.tree);
        result.verify().unwrap();
    }
}
