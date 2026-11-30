//! Helpers shared by the tests and examples: driving the filesystem acceptance
//! scenario through a workspace with ordinary file operations.
#![allow(dead_code)]

use covalence_cas_vfs::{Path, fixture::Built};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Attr, Basis, Durability, Error, Ino, Kind, Outcome, ROOT, Receipt,
    SnapshotRequest, Workspace,
};
use serde_json::Value as Json;

/// The bytes of hex `text`.
pub fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

/// The path bytes of a scenario item: `path`, `from`, `to` or their `_hex`.
pub fn path_bytes(item: &Json, field: &str) -> Vec<u8> {
    match (item.get(field), item.get(format!("{field}_hex"))) {
        (Some(Json::String(text)), _) => text.as_bytes().to_vec(),
        (_, Some(Json::String(hex))) => unhex(hex),
        _ => panic!("no {field} in {item}"),
    }
}

/// The content bytes of a scenario item.
pub fn content(item: &Json) -> Vec<u8> {
    match (item.get("text"), item.get("hex"), item.get("generator")) {
        (Some(Json::String(text)), None, None) => text.as_bytes().to_vec(),
        (None, Some(Json::String(hex)), None) => unhex(hex),
        (None, None, Some(Json::String(name))) if name == "counter32be" => {
            covalence_cas_vfs::fixture::counter32be(item["size"].as_u64().unwrap() as usize)
        }
        _ => panic!("no content in {item}"),
    }
}

/// The inode at slash-separated `path`, or `None`.
pub fn find(workspace: &Workspace, path: &[u8]) -> Option<Attr> {
    let mut at = ROOT;
    let mut attr = None;
    for name in path.split(|&byte| byte == b'/') {
        match workspace.lookup(at, name) {
            Ok(found) => {
                at = found.ino;
                attr = Some(found);
            }
            Err(Error::NotFound) => return None,
            Err(error) => panic!("lookup {name:?}: {error}"),
        }
    }
    attr
}

/// The parent directory of slash-separated `path` and its last name.
pub fn parent(workspace: &Workspace, path: &[u8]) -> (Ino, Vec<u8>) {
    match path.iter().rposition(|&byte| byte == b'/') {
        None => (ROOT, path.to_vec()),
        Some(at) => (
            find(workspace, &path[..at]).expect("the parent exists").ino,
            path[at + 1..].to_vec(),
        ),
    }
}

/// Replace the whole content of file `ino`.
pub fn rewrite(workspace: &Workspace, ino: Ino, bytes: &[u8]) {
    workspace.setattr(ino, Some(0), None).unwrap();
    for (index, chunk) in bytes.chunks(128 * 1024).enumerate() {
        workspace
            .write(ino, (index * 128 * 1024) as u64, chunk)
            .unwrap();
    }
}

/// Read the whole file `ino`.
pub fn read_all(workspace: &Workspace, ino: Ino) -> Vec<u8> {
    let size = workspace.getattr(ino).unwrap().size;
    let mut out = Vec::new();
    while (out.len() as u64) < size {
        let bytes = workspace.read(ino, out.len() as u64, 1 << 20).unwrap();
        assert!(!bytes.is_empty(), "short read");
        out.extend_from_slice(&bytes);
    }
    out
}

/// Apply one scenario step operation through file operations, and an edit
/// batch for `attach`.
pub fn apply_op(workspace: &Workspace, built: &Built, op: &Json, request: &mut u8) {
    match op["op"].as_str().unwrap() {
        "put" => {
            let path = path_bytes(op, "path");
            let executable = op["kind"] == "executable";
            match find(workspace, &path) {
                Some(attr) if matches!(attr.kind, Kind::File { .. }) => {
                    let bytes = content(op);
                    if read_all(workspace, attr.ino) != bytes {
                        rewrite(workspace, attr.ino, &bytes);
                    }
                    workspace.setattr(attr.ino, None, Some(executable)).unwrap();
                }
                Some(_) => panic!("put over a non-file"),
                None => {
                    let (dir, name) = parent(workspace, &path);
                    let attr = workspace
                        .create(dir, &name, Kind::File { executable }, None, Some(true))
                        .unwrap();
                    rewrite(workspace, attr.ino, &content(op));
                    workspace.close(attr.ino);
                }
            }
        }
        "patch" => {
            let attr = find(workspace, &path_bytes(op, "path")).expect("patched file");
            let offset = op["offset"].as_u64().unwrap();
            workspace.write(attr.ino, offset, &content(op)).unwrap();
        }
        "rename" => {
            let (from_dir, from_name) = parent(workspace, &path_bytes(op, "from"));
            let (to_dir, to_name) = parent(workspace, &path_bytes(op, "to"));
            workspace
                .rename(from_dir, &from_name, to_dir, &to_name, false)
                .unwrap();
        }
        "remove" => {
            let path = path_bytes(op, "path");
            let attr = find(workspace, &path).expect("removed entry");
            let (dir, name) = parent(workspace, &path);
            workspace
                .unlink(dir, &name, attr.kind == Kind::Directory)
                .unwrap();
        }
        "attach" => {
            let source = &op["content_of"];
            let tree = built.tree(source["tree"].as_str().unwrap());
            let from = Path::from_names(path_bytes(source, "path").split(|&b| b == b'/')).unwrap();
            let link = tree.content(&from).unwrap().link.cid();
            let to = Path::from_names(path_bytes(op, "path").split(|&b| b == b'/')).unwrap();
            *request += 1;
            let revision = workspace.info().unwrap().revision;
            workspace
                .apply(ApplyRequest {
                    request_id: [*request; 16],
                    expected_revision: revision,
                    edits: vec![ApplyEdit::Attach {
                        path: to,
                        link,
                        executable: op["kind"] == "executable",
                    }],
                })
                .unwrap();
        }
        other => panic!("unknown op {other}"),
    }
}

/// Apply every operation of the scenario's step `step`.
pub fn apply_step(
    workspace: &Workspace,
    built: &Built,
    scenario: &Json,
    step: &str,
    request: &mut u8,
) {
    for op in scenario["steps"][step].as_array().unwrap() {
        apply_op(workspace, built, op, request);
    }
}

/// Take a local BOTH snapshot with request ID `[id; 16]`.
pub fn snapshot_both(workspace: &Workspace, id: u8) -> Receipt {
    match workspace
        .snapshot(SnapshotRequest {
            request_id: [id; 16],
            basis: Basis::Both,
            durability: Durability::Local,
        })
        .unwrap()
    {
        Outcome::Committed(receipt) => receipt,
        Outcome::Pending(cut) => panic!("a local snapshot is pending: {cut:?}"),
    }
}
