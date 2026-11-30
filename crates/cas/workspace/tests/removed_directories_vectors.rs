//! Replays the Lean model's removed-directory traces
//! (`prototypes/cas-provider-laws/vectors/removed-directories.json`) on a
//! real workspace: every step's result, the reachable directories, and what
//! each held directory reports (link, listing and link count), including
//! after snapshots and reopens.

mod common;

use std::collections::BTreeMap;

use common::snapshot_both;
use covalence_cas_vfs::{Entry, Path, Profile, Tree};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Error, Ino, Kind, ROOT, Store, Workspace, WorkspaceId,
};
use serde_json::Value;

const ID: WorkspaceId = WorkspaceId([109; 16]);
const VECTORS: &str =
    include_str!("../../../../prototypes/cas-provider-laws/vectors/removed-directories.json");

fn errno<T>(result: Result<T, Error>) -> &'static str {
    match result {
        Ok(_) => "ok",
        Err(Error::NotFound) => "ENOENT",
        Err(Error::Exists) => "EEXIST",
        Err(Error::NotEmpty) => "ENOTEMPTY",
        Err(Error::Invalid { .. }) => "EINVAL",
        Err(Error::NotADirectory) => "ENOTDIR",
        Err(error) => panic!("unexpected error: {error:?}"),
    }
}

fn names(path: &str) -> Vec<&[u8]> {
    path.split('/').map(str::as_bytes).collect()
}

/// The directory at the names, by lookups that are forgotten again.
fn resolve(ws: &Workspace, names: &[&[u8]]) -> Result<Ino, Error> {
    let mut at = ROOT;
    for name in names {
        let found = ws.lookup(at, name)?.ino;
        ws.forget(found, 1);
        at = found;
    }
    Ok(at)
}

/// The directory holding the last name of `path`, and that name.
fn parent<'p>(ws: &Workspace, path: &'p str) -> Result<(Ino, &'p [u8]), Error> {
    let names = names(path);
    let (last, init) = names.split_last().unwrap();
    Ok((resolve(ws, init)?, last))
}

/// Every directory path a path from the root reaches, sorted.
fn reachable(ws: &Workspace) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(ROOT, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for (name, attr) in ws.readdir(dir, None, 64).unwrap() {
            assert_eq!(attr.kind, Kind::Directory);
            let path = format!("{prefix}{}", String::from_utf8_lossy(&name));
            out.push(path.clone());
            stack.push((attr.ino, format!("{path}/")));
        }
    }
    out.sort();
    out
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

fn replay(trace: &Value, profile: Profile) {
    let name = trace["name"].as_str().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let empty = Tree::empty(store.cas().clone(), profile).unwrap();
    let mut origin = empty.clone();
    for path in strings(&trace["origin"]) {
        origin = origin
            .insert(&Path::parse(&path).unwrap(), Entry::directory(empty.root()))
            .unwrap();
    }
    let mut ws = store.create(ID, profile, origin.root(), true).unwrap();
    let mut handles: BTreeMap<u64, Ino> = BTreeMap::new();
    let mut request = 0u8;
    for (index, step) in trace["steps"].as_array().unwrap().iter().enumerate() {
        let context = format!("{name} ({profile:?}) step {index}: {step}");
        let op = step["op"].as_str().unwrap();
        let path = || step["path"].as_str().unwrap();
        let handle = || handles[&step["handle"].as_u64().unwrap()];
        let new_name = || step["name"].as_str().unwrap().as_bytes();
        let result = match op {
            "mkdir" => errno(parent(&ws, path()).and_then(|(dir, name)| {
                let ino = ws.create(dir, name, Kind::Directory, None, None)?.ino;
                ws.forget(ino, 1);
                Ok(())
            })),
            "rmdir" => {
                errno(parent(&ws, path()).and_then(|(dir, name)| ws.unlink(dir, name, true)))
            }
            "rename" => {
                let (from, to) = (step["from"].as_str().unwrap(), step["to"].as_str().unwrap());
                errno(parent(&ws, from).and_then(|(dir, name)| {
                    let (to_dir, to_name) = parent(&ws, to)?;
                    ws.rename(dir, name, to_dir, to_name, false)
                }))
            }
            "remove" => {
                request = request.wrapping_add(1);
                errno(ws.apply(ApplyRequest {
                    request_id: [request; 16],
                    expected_revision: ws.info().unwrap().revision,
                    edits: vec![ApplyEdit::Remove {
                        path: Path::parse(path()).unwrap(),
                    }],
                }))
            }
            "hold" => errno(parent(&ws, path()).and_then(|(dir, name)| {
                let ino = ws.lookup(dir, name)?.ino;
                handles.insert(step["handle"].as_u64().unwrap(), ino);
                Ok(())
            })),
            "release" => {
                ws.forget(handle(), 1);
                handles.remove(&step["handle"].as_u64().unwrap());
                "ok"
            }
            "mkdir_in" => errno(
                ws.create(handle(), new_name(), Kind::Directory, None, None)
                    .map(|attr| ws.forget(attr.ino, 1)),
            ),
            "rmdir_in" => errno(ws.unlink(handle(), new_name(), true)),
            "snapshot" => {
                request = request.wrapping_add(1);
                let receipt = snapshot_both(&ws, request);
                let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
                let mut dirs: Vec<String> = tree
                    .walk()
                    .unwrap()
                    .map(|item| item.unwrap().0.to_string())
                    .collect();
                dirs.sort();
                assert_eq!(dirs, strings(&step["tree"]), "{context}: snapshot tree");
                "ok"
            }
            "reopen" => {
                ws.close_clean().unwrap();
                let (reopened, recovery) = store.open_workspace_reporting(ID).unwrap();
                assert_eq!(recovery.repaired, 0, "{context}");
                ws = reopened;
                handles.clear();
                "ok"
            }
            other => panic!("{context}: unknown op {other}"),
        };
        assert_eq!(result, step["result"].as_str().unwrap(), "{context}");
        assert_eq!(reachable(&ws), strings(&step["tree"]), "{context}: tree");
        let held = step["held"].as_array().unwrap();
        assert_eq!(held.len(), handles.len(), "{context}: handles");
        for expected in held {
            let ino = handles[&expected["handle"].as_u64().unwrap()];
            let linked = expected["linked"].as_bool().unwrap();
            assert_eq!(ws.is_linked(ino).unwrap(), linked, "{context}: linked");
            ws.parent(ino).unwrap();
            assert_eq!(ws.getattr(ino).unwrap().kind, Kind::Directory);
            let listed: Vec<String> = ws
                .readdir(ino, None, 64)
                .unwrap()
                .into_iter()
                .map(|(name, _)| String::from_utf8_lossy(&name).into_owned())
                .collect();
            assert_eq!(listed, strings(&expected["names"]), "{context}: names");
            assert_eq!(
                u64::from(ws.directory_link_count(ino).unwrap()),
                expected["nlink"].as_u64().unwrap(),
                "{context}: nlink"
            );
        }
    }
}

#[test]
fn the_lean_removed_directory_traces_replay_on_a_workspace() {
    let document: Value = serde_json::from_str(VECTORS).unwrap();
    let traces = document["traces"].as_array().unwrap();
    assert!(
        traces.len() >= 3,
        "the removal regressions and the reference walks"
    );
    for trace in traces {
        for profile in [Profile::CANDIDATE, Profile::TIMESTAMPS] {
            replay(trace, profile);
        }
    }
}
