//! Replay the Lean model's directory-link observations over basis and journal entries.

use covalence_cas_vfs::{Path, Profile, Tree};
use covalence_cas_workspace::{Kind, ROOT, Store, WorkspaceId};
use serde_json::Value;

#[test]
fn directory_links_match_the_lean_trace() {
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/directory-links.json"
    ))
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let profile = Profile::CANDIDATE;
    let path = |name| Path::parse(name).unwrap();
    let mut tree = Tree::empty(store.cas().clone(), profile).unwrap();
    for dir in [
        "left",
        "left/base",
        "left/base/nested",
        "left/move",
        "right",
    ] {
        tree = tree.make_directory(&path(dir)).unwrap();
    }
    let tree = tree
        .write(&path("left/file"), b"basis file", false)
        .unwrap();
    let ws = store
        .create(WorkspaceId::from_u64(1), profile, tree.root(), true)
        .unwrap();

    let left = ws.lookup(ROOT, b"left").unwrap().ino;
    let right = ws.lookup(ROOT, b"right").unwrap().ino;
    let base = ws.lookup(left, b"base").unwrap().ino;
    let parent_ino = |parent: &str| match parent {
        "" => ROOT,
        "left" => left,
        "right" => right,
        "left/base" => base,
        _ => panic!("unknown vector parent {parent}"),
    };
    for row in rows {
        let command = row["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap())
            .collect::<Vec<_>>();
        match command.as_slice() {
            ["stat"] => (),
            ["mkdir", parent, name] => {
                ws.create(
                    parent_ino(parent),
                    name.as_bytes(),
                    Kind::Directory,
                    None,
                    None,
                )
                .unwrap();
            }
            ["rmdir", parent, name] => {
                ws.unlink(parent_ino(parent), name.as_bytes(), true)
                    .unwrap();
            }
            ["rename", parent, name, dest, target] => {
                ws.rename(
                    parent_ino(parent),
                    name.as_bytes(),
                    parent_ino(dest),
                    target.as_bytes(),
                    false,
                )
                .unwrap();
            }
            _ => panic!("unknown vector command {command:?}"),
        }
        let seen = [ROOT, left, right, base].map(|ino| ws.directory_link_count(ino).unwrap());
        assert_eq!(serde_json::json!(seen), row["links"], "{command:?}");
    }
}
