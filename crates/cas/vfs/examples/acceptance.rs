//! The acceptance scenario, end to end and in memory: what a mount and a
//! hosted store must reproduce.
//!
//! Builds the origin tree on store A, takes two snapshots (edits, then a full
//! revert) with both delta bases each, then rebuilds every result on stores
//! that start empty: each full tree, and each delta replayed on its basis.
//! Prints every CID, and exits with an error if a rebuilt root differs.
//!
//! ```sh
//! cargo run -p covalence-cas-vfs --example acceptance
//! ```

use std::process::ExitCode;

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{
    Error,
    fixture::{Built, Scenario},
};

fn snapshot(
    built: &Built,
    number: u32,
    tree: &str,
    overlays: [(&str, &str); 2],
) -> Result<(), Error> {
    println!("snapshot {number}");
    println!("  tree               {}", built.tree(tree).root());
    for (relative_to, name) in overlays {
        let (cid, delta) = built.delta(name);
        let edits = delta.edits(built.cas().clone())?.count();
        println!("  overlay vs {relative_to:<8}");
        println!("    basis tree       {}", delta.basis);
        println!("    overlay (delta)  {cid}");
        println!("    change map       {}  ({edits} edits)", delta.changes);
    }
    Ok(())
}

fn main() -> Result<ExitCode, Error> {
    let scenario = Scenario::acceptance();
    let built = scenario.build(MemoryCas::default().into_dyn())?;

    println!("profile              {}", built.profile);
    println!("origin tree          {}", built.tree("origin").root());
    snapshot(
        &built,
        1,
        "snapshot1",
        [
            ("origin", "origin_to_snapshot1"),
            ("previous", "previous_to_snapshot1"),
        ],
    )?;
    snapshot(
        &built,
        2,
        "snapshot2",
        [
            ("origin", "origin_to_snapshot2"),
            ("previous", "previous_to_snapshot2"),
        ],
    )?;

    println!("edits of snapshot 1, relative to the origin");
    let (_, delta) = built.delta("origin_to_snapshot1");
    for edit in delta.edits(built.cas().clone())? {
        let (path, edit) = edit?;
        println!("  {path}: {edit:?}");
    }

    println!("rebuilt on stores that start empty");
    let mut ok = true;
    for rebuilt in built.rebuild(&|| MemoryCas::default().into_dyn())? {
        let same = rebuilt.root == rebuilt.expected;
        ok &= same;
        println!("  {}", rebuilt.what);
        println!(
            "    {}  {}  ({} blocks, {} bytes copied)",
            rebuilt.root,
            if same { "ok" } else { "MISMATCH" },
            rebuilt.copied.blocks,
            rebuilt.copied.bytes,
        );
    }

    let reverted = built.tree("snapshot2").root() == built.tree("origin").root();
    let empty = built.delta("origin_to_snapshot2").1.is_empty();
    println!(
        "revert: tree is the origin: {reverted}; origin-relative change map is empty: {empty}"
    );
    Ok(if ok && reverted && empty {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
