//! Regression vectors for directory-root admission in no-op diff and apply.

use std::fmt::Debug;

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::{self as prolly, Map};
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Delta, Error, Path, Profile, Tree, apply, diff, file};
use covalence_lib_cid::{Bdasl, Cid, Cid32};

fn file_manifest_root() -> Tree {
    let cas = MemoryCas::default().into_dyn();
    let profile = Profile::new(4, 2).unwrap();
    let content = file::store(&*cas, profile, b"more than a chunk").unwrap();
    let manifest = content.link.as_manifest().unwrap();
    Tree::open(cas, profile, manifest.cid())
}

fn assert_malformed_root<T: Debug>(result: Result<T, Error>, root: Cid<Bdasl>) {
    let error = result.expect_err("a file manifest must not be admitted as a directory root");
    match error {
        Error::Malformed { cid, .. }
        | Error::Map {
            source: prolly::Error::Malformed { cid },
        } => assert_eq!(cid, root),
        other => panic!("expected malformed directory root {root}, got {other:?}"),
    }
}

fn empty_delta(tree: &Tree) -> Delta {
    Delta {
        profile: tree.profile(),
        basis: tree.root(),
        result: tree.root(),
        changes: Map::empty(tree.cas().clone()).unwrap().root(),
    }
}

#[test]
fn noop_diff_rejects_file_manifest_root() {
    let basis = file_manifest_root();
    let result = Tree::open(basis.cas().clone(), basis.profile(), basis.root());
    assert_malformed_root(diff(&basis, &result), basis.root());
}

#[test]
fn noop_apply_rejects_file_manifest_root() {
    let basis = file_manifest_root();
    assert_malformed_root(apply(&basis, &empty_delta(&basis)), basis.root());
}

#[test]
fn noop_diff_and_apply_check_the_directory_root_but_not_its_closure() {
    let source = MemoryCas::default().into_dyn();
    let profile = Profile::new(4, 2).unwrap();
    let directory = Tree::empty(source.clone(), profile)
        .unwrap()
        .write(&Path::parse("note").unwrap(), b"more than a chunk", false)
        .unwrap();
    let replica = MemoryCas::default().into_dyn();
    let root = directory.root();
    let basis = Tree::open(replica.clone(), profile, root);
    let result = Tree::open(replica.clone(), profile, root);
    let delta = empty_delta(&basis);
    assert_eq!(
        diff(&basis, &result).unwrap_err().missing_block(),
        Some(root)
    );
    assert_eq!(
        apply(&basis, &delta).unwrap_err().missing_block(),
        Some(root)
    );

    let root_bytes = source.get(&root.into()).unwrap().unwrap();
    let _: Cid32 = replica.put(root_bytes).unwrap();
    assert_eq!(diff(&basis, &result).unwrap().1, delta);
    let replayed = apply(&basis, &delta).unwrap();
    assert_eq!(replayed.root(), root);
    let file = directory.content(&Path::parse("note").unwrap()).unwrap();
    assert_eq!(
        replayed.verify().unwrap_err().missing_block(),
        Some(file.link.cid())
    );
}
