//! Seeded random sequences of POSIX directory and file edits, edit-batch
//! removals, held and open handles, snapshots and reopens, checked step by
//! step against a model of the namespace.
//!
//! The model is a forest of inodes: the tree under the root, and detached
//! trees that an unlink, a replacing rename or an edit-batch removal cut
//! off. A held inode keeps its detached tree: it lists, reads and reports
//! its parent as it did, across snapshots, until a reopen drops every inode
//! no path reaches. Every step must match the model, every snapshot must
//! commit the model's tree, every reopen must succeed without repairs, the
//! journal must name no dropped inode, and every directory must report the
//! model's link count: two plus its subdirectories while a path reaches it,
//! zero once removed.
//!
//! `COVALENCE_MODEL_SEEDS` and `COVALENCE_MODEL_STEPS` raise the default
//! number of seeds and steps per seed.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use covalence_cas_vfs::{Entry, Path, Profile, Tree};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Basis, Durability, Error, Ino, Kind, Outcome as Snapshot, ROOT,
    Receipt, SnapshotRequest, Store, Workspace, WorkspaceId,
};
use covalence_lib_sqlite::Connection;

const ID: WorkspaceId = WorkspaceId([77; 16]);
const NAMES: [&[u8]; 3] = [b"a", b"b", b"c"];

/// SplitMix64: a small, seeded generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

#[derive(Clone, Debug)]
struct Node {
    parent: Option<Ino>,
    name: Vec<u8>,
    dir: bool,
    children: BTreeMap<Vec<u8>, Ino>,
    data: Vec<u8>,
}

/// The expected namespace, keyed by the workspace's inode numbers.
#[derive(Default)]
struct Model {
    nodes: HashMap<Ino, Node>,
    /// Lookup references taken by the test and not yet forgotten.
    held: BTreeMap<Ino, u64>,
    /// Open file handles.
    open: BTreeMap<Ino, u64>,
}

/// What an edit returned, as the model predicts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Ok,
    NotFound,
    Exists,
    NotEmpty,
    Invalid,
    NotADirectory,
    IsADirectory,
}

fn outcome<T>(result: Result<T, Error>) -> Outcome {
    match result {
        Ok(_) => Outcome::Ok,
        Err(Error::NotFound) => Outcome::NotFound,
        Err(Error::Exists) => Outcome::Exists,
        Err(Error::NotEmpty) => Outcome::NotEmpty,
        Err(Error::Invalid { .. }) => Outcome::Invalid,
        Err(Error::NotADirectory) => Outcome::NotADirectory,
        Err(Error::IsADirectory) => Outcome::IsADirectory,
        Err(error) => panic!("unexpected error: {error:?}"),
    }
}

impl Model {
    fn reachable(&self, mut ino: Ino) -> bool {
        loop {
            if ino == ROOT {
                return true;
            }
            match self.nodes[&ino].parent {
                Some(parent) => ino = parent,
                None => return false,
            }
        }
    }

    fn is_under(&self, mut ino: Ino, ancestor: Ino) -> bool {
        loop {
            if ino == ancestor {
                return true;
            }
            match self.nodes[&ino].parent {
                Some(parent) => ino = parent,
                None => return false,
            }
        }
    }

    fn child(&self, dir: Ino, name: &[u8]) -> Option<Ino> {
        self.nodes[&dir].children.get(name).copied()
    }

    fn detach(&mut self, dir: Ino, name: &[u8]) -> Ino {
        let ino = self
            .nodes
            .get_mut(&dir)
            .unwrap()
            .children
            .remove(name)
            .unwrap();
        self.nodes.get_mut(&ino).unwrap().parent = None;
        ino
    }

    fn attach(&mut self, dir: Ino, name: &[u8], ino: Ino) {
        self.nodes
            .get_mut(&dir)
            .unwrap()
            .children
            .insert(name.to_vec(), ino);
        let node = self.nodes.get_mut(&ino).unwrap();
        node.parent = Some(dir);
        node.name = name.to_vec();
    }

    fn create(&self, dir: Ino, name: &[u8]) -> Outcome {
        if !self.reachable(dir) {
            Outcome::NotFound
        } else if self.child(dir, name).is_some() {
            Outcome::Exists
        } else {
            Outcome::Ok
        }
    }

    fn unlink(&self, dir: Ino, name: &[u8], directory: bool) -> Outcome {
        let Some(ino) = self.child(dir, name) else {
            return Outcome::NotFound;
        };
        let node = &self.nodes[&ino];
        match (directory, node.dir) {
            (true, false) => Outcome::NotADirectory,
            (false, true) => Outcome::IsADirectory,
            (true, true) if !node.children.is_empty() => Outcome::NotEmpty,
            _ => Outcome::Ok,
        }
    }

    fn rename(&self, dir: Ino, name: &[u8], to_dir: Ino, to_name: &[u8]) -> Outcome {
        if !self.reachable(dir) || !self.reachable(to_dir) {
            return Outcome::NotFound;
        }
        let Some(source) = self.child(dir, name) else {
            return Outcome::NotFound;
        };
        if dir == to_dir && name == to_name {
            return Outcome::Ok;
        }
        let source_dir = self.nodes[&source].dir;
        if source_dir && self.is_under(to_dir, source) {
            return Outcome::Invalid;
        }
        if let Some(target) = self.child(to_dir, to_name) {
            let target = &self.nodes[&target];
            return match (source_dir, target.dir) {
                (true, false) => Outcome::NotADirectory,
                (false, true) => Outcome::IsADirectory,
                (true, true) if !target.children.is_empty() => Outcome::NotEmpty,
                _ => Outcome::Ok,
            };
        }
        Outcome::Ok
    }

    /// The inode at `path` from the root.
    fn resolve(&self, path: &[Vec<u8>]) -> Option<Ino> {
        let mut at = ROOT;
        for name in path {
            if !self.nodes[&at].dir {
                return None;
            }
            at = self.child(at, name)?;
        }
        Some(at)
    }

    fn path(&self, mut ino: Ino) -> Vec<Vec<u8>> {
        let mut names = Vec::new();
        while ino != ROOT {
            let node = &self.nodes[&ino];
            names.push(node.name.clone());
            ino = node.parent.unwrap();
        }
        names.reverse();
        names
    }

    /// Every reachable path, with its entry kind and file bytes.
    fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![(ROOT, String::new())];
        while let Some((ino, prefix)) = stack.pop() {
            for (name, &child) in &self.nodes[&ino].children {
                let path = format!("{prefix}{}", String::from_utf8_lossy(name));
                let node = &self.nodes[&child];
                if node.dir {
                    out.insert(path.clone(), None);
                    stack.push((child, format!("{path}/")));
                } else {
                    out.insert(path, Some(node.data.clone()));
                }
            }
        }
        out
    }

    /// The links of directory `ino`: two plus one per subdirectory while a
    /// path reaches it, none once it is unlinked.
    fn links(&self, ino: Ino) -> u32 {
        if !self.reachable(ino) {
            return 0;
        }
        let subdirectories = self.nodes[&ino]
            .children
            .values()
            .filter(|child| self.nodes[child].dir)
            .count();
        2 + subdirectories as u32
    }

    /// Every directory a path reaches.
    fn reachable_dirs(&self) -> Vec<Ino> {
        let mut dirs = vec![ROOT];
        let mut at = 0;
        while at < dirs.len() {
            let dir = dirs[at];
            at += 1;
            for &child in self.nodes[&dir].children.values() {
                if self.nodes[&child].dir {
                    dirs.push(child);
                }
            }
        }
        dirs
    }

    /// Drop every inode no path reaches, as a reopen does.
    fn reopen(&mut self) {
        self.held.clear();
        self.open.clear();
        let dead: Vec<Ino> = self
            .nodes
            .keys()
            .copied()
            .filter(|&ino| !self.reachable(ino))
            .collect();
        for ino in dead {
            self.nodes.remove(&ino);
        }
    }
}

/// A request ID unique to `n`.
fn request_id(n: u64) -> [u8; 16] {
    let mut id = [0x5a; 16];
    id[..8].copy_from_slice(&n.to_be_bytes());
    id
}

/// Take local snapshot `n`, with both bases.
fn snapshot(ws: &Workspace, n: u64) -> Receipt {
    let request = SnapshotRequest {
        request_id: request_id(n),
        basis: Basis::Both,
        durability: Durability::Local,
    };
    match ws.snapshot(request).unwrap() {
        Snapshot::Committed(receipt) => receipt,
        Snapshot::Pending(cut) => panic!("a local snapshot is pending: {cut:?}"),
    }
}

/// The tree under `root`, as the model lists it.
fn tree_of(tree: &Tree) -> BTreeMap<String, Option<Vec<u8>>> {
    tree.walk()
        .unwrap()
        .map(|item| {
            let (path, entry) = item.unwrap();
            let data = match entry {
                Entry::File { .. } => Some(tree.read(&path).unwrap().to_vec()),
                _ => None,
            };
            (path.to_string(), data)
        })
        .collect()
}

/// The reachable namespace of the workspace, read through it.
fn live_tree(ws: &Workspace) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(ROOT, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for (name, attr) in ws.readdir(dir, None, 64).unwrap() {
            let path = format!("{prefix}{}", String::from_utf8_lossy(&name));
            if attr.kind == Kind::Directory {
                out.insert(path.clone(), None);
                stack.push((attr.ino, format!("{path}/")));
            } else {
                let data = ws.read(attr.ino, 0, 1 << 16).unwrap().to_vec();
                out.insert(path, Some(data));
            }
        }
    }
    out
}

/// Fail if the journal names an inode it no longer has.
fn check_journal(ws: &Workspace) {
    let db = Connection::open(ws.dir().join("journal.sqlite")).unwrap();
    for (what, query) in [
        (
            "an entry of a dropped directory",
            "SELECT COUNT(*) FROM ws_dirent WHERE dir NOT IN (SELECT ino FROM ws_inode)",
        ),
        (
            "a binding of a dropped inode",
            "SELECT COUNT(*) FROM ws_dirent WHERE ino IS NOT NULL AND ino NOT IN (SELECT ino FROM ws_inode)",
        ),
        (
            "a numbered entry of or to a dropped inode",
            "SELECT COUNT(*) FROM ws_bind WHERE dir NOT IN (SELECT ino FROM ws_inode)
               OR ino NOT IN (SELECT ino FROM ws_inode)",
        ),
        (
            "a row whose parent was dropped",
            "SELECT COUNT(*) FROM ws_node AS n WHERE n.parent IS NOT NULL
               AND n.parent NOT IN (SELECT ino FROM ws_inode)
               AND n.layer = (SELECT MAX(layer) FROM ws_node WHERE ino = n.ino)",
        ),
        (
            "a row of a dropped inode",
            "SELECT COUNT(*) FROM ws_node WHERE ino NOT IN (SELECT ino FROM ws_inode)",
        ),
    ] {
        let count: i64 = db.query_one_with(query, (), |row| row.column(0)).unwrap();
        assert_eq!(count, 0, "the journal has {what}");
    }
}

/// Check every held and open inode against the model.
fn check_handles(ws: &Workspace, model: &Model) {
    let inos: BTreeSet<Ino> = model
        .held
        .keys()
        .chain(model.open.keys())
        .copied()
        .collect();
    for ino in inos {
        let node = &model.nodes[&ino];
        assert_eq!(
            ws.is_linked(ino).unwrap(),
            model.reachable(ino),
            "is_linked {ino}"
        );
        assert_eq!(ws.parent(ino).unwrap(), node.parent, "parent {ino}");
        let attr = ws.getattr(ino).unwrap();
        if node.dir {
            assert_eq!(attr.kind, Kind::Directory);
            assert_eq!(
                ws.directory_link_count(ino).unwrap(),
                model.links(ino),
                "links of {ino}"
            );
            let names: Vec<Vec<u8>> = ws
                .readdir(ino, None, 64)
                .unwrap()
                .into_iter()
                .map(|(name, attr)| {
                    assert_eq!(Some(attr.ino), node.children.get(name.as_ref()).copied());
                    name.to_vec()
                })
                .collect();
            let expected: Vec<Vec<u8>> = node.children.keys().cloned().collect();
            assert_eq!(names, expected, "listing of {ino}");
        } else {
            assert_eq!(attr.size, node.data.len() as u64, "size of {ino}");
            assert_eq!(ws.read(ino, 0, 1 << 16).unwrap().as_ref(), node.data);
        }
    }
}

/// A directory to edit in: usually reachable, sometimes a held one.
fn some_dir(rng: &mut Rng, model: &Model) -> Ino {
    let held: Vec<Ino> = model
        .held
        .keys()
        .copied()
        .filter(|ino| model.nodes[ino].dir)
        .collect();
    if !held.is_empty() && rng.below(4) == 0 {
        return rng.pick(&held);
    }
    let mut dirs: Vec<Ino> = vec![ROOT];
    let mut stack = vec![ROOT];
    while let Some(dir) = stack.pop() {
        for &child in model.nodes[&dir].children.values() {
            if model.nodes[&child].dir {
                dirs.push(child);
                stack.push(child);
            }
        }
    }
    dirs.sort_unstable();
    rng.pick(&dirs)
}

/// A directory and a name to remove: often a held inode, or one of its
/// ancestors, so that removals leave held inodes unlinked.
fn near_held(rng: &mut Rng, model: &Model) -> (Ino, Vec<u8>) {
    let held: Vec<Ino> = model
        .held
        .keys()
        .copied()
        .filter(|&ino| ino != ROOT && model.nodes[&ino].parent.is_some())
        .collect();
    if !held.is_empty() && rng.below(3) == 0 {
        let mut ino = rng.pick(&held);
        while rng.below(2) == 0 {
            match model.nodes[&ino].parent {
                Some(parent) if parent != ROOT && model.nodes[&parent].parent.is_some() => {
                    ino = parent
                }
                _ => break,
            }
        }
        let node = &model.nodes[&ino];
        return (node.parent.unwrap(), node.name.clone());
    }
    (some_dir(rng, model), rng.pick(&NAMES).to_vec())
}

fn run(seed: u64, steps: usize, profile: Profile) -> Stats {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let origin = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&Path::parse("a/b/g").unwrap(), b"g0", false)
        .unwrap()
        .write(&Path::parse("a/f").unwrap(), b"f0", false)
        .unwrap()
        .write(&Path::parse("c/h").unwrap(), b"h0", false)
        .unwrap();
    let mut ws = store.create(ID, profile, origin.root(), true).unwrap();
    let mut model = Model::default();
    model.nodes.insert(
        ROOT,
        Node {
            parent: None,
            name: Vec::new(),
            dir: true,
            children: BTreeMap::new(),
            data: Vec::new(),
        },
    );
    // Number the origin's entries so the model knows their inodes.
    let mut stack = vec![ROOT];
    while let Some(dir) = stack.pop() {
        for (name, attr) in ws.readdir(dir, None, 64).unwrap() {
            let is_dir = attr.kind == Kind::Directory;
            let data = if is_dir {
                Vec::new()
            } else {
                ws.read(attr.ino, 0, 64).unwrap().to_vec()
            };
            model.nodes.insert(
                attr.ino,
                Node {
                    parent: Some(dir),
                    name: name.to_vec(),
                    dir: is_dir,
                    children: BTreeMap::new(),
                    data,
                },
            );
            model
                .nodes
                .get_mut(&dir)
                .unwrap()
                .children
                .insert(name.to_vec(), attr.ino);
            if is_dir {
                stack.push(attr.ino);
            }
        }
    }
    let mut rng = Rng(seed);
    let mut request = 0u64;
    let mut stats = Stats::default();
    for step in 0..steps {
        let what = rng.below(100);
        let context = format!("seed {seed} step {step} op {what}");
        match what {
            // Make a directory or a file.
            0..=21 => {
                let dir = some_dir(&mut rng, &model);
                let name = rng.pick(&NAMES);
                let directory = rng.below(3) != 0;
                let kind = if directory {
                    Kind::Directory
                } else {
                    Kind::File { executable: false }
                };
                let expected = model.create(dir, name);
                let (result, created) = match ws.create(dir, name, kind, None, None) {
                    Ok(attr) => (Ok(()), Some(attr)),
                    Err(error) => (Err(error), None),
                };
                assert_eq!(outcome(result), expected, "{context}");
                if let Some(attr) = created {
                    ws.forget(attr.ino, 1);
                    model.nodes.insert(
                        attr.ino,
                        Node {
                            parent: None,
                            name: Vec::new(),
                            dir: directory,
                            children: BTreeMap::new(),
                            data: Vec::new(),
                        },
                    );
                    model.attach(dir, name, attr.ino);
                }
            }
            // Remove a directory or a file.
            22..=35 => {
                let (dir, name) = near_held(&mut rng, &model);
                let name = &name[..];
                let directory = match model.child(dir, name) {
                    Some(ino) if rng.below(8) != 0 => model.nodes[&ino].dir,
                    _ => rng.below(2) == 0,
                };
                let expected = model.unlink(dir, name, directory);
                assert_eq!(
                    outcome(ws.unlink(dir, name, directory)),
                    expected,
                    "{context}"
                );
                if expected == Outcome::Ok {
                    model.detach(dir, name);
                }
            }
            // Rename.
            36..=45 => {
                let dir = some_dir(&mut rng, &model);
                let to_dir = some_dir(&mut rng, &model);
                let (name, to_name) = (rng.pick(&NAMES), rng.pick(&NAMES));
                let expected = model.rename(dir, name, to_dir, to_name);
                let result = ws.rename(dir, name, to_dir, to_name, false);
                assert_eq!(outcome(result), expected, "{context}");
                if expected == Outcome::Ok && (dir, name) != (to_dir, to_name) {
                    if model.child(to_dir, to_name).is_some() {
                        model.detach(to_dir, to_name);
                    }
                    let source = model.detach(dir, name);
                    model.attach(to_dir, to_name, source);
                }
            }
            // Remove a subtree with an edit batch.
            46..=53 => {
                let (dir, name) = near_held(&mut rng, &model);
                if !model.reachable(dir) {
                    continue;
                }
                let mut names = model.path(dir);
                names.push(name);
                let path = Path::from_names(names.iter().map(|n| &n[..])).unwrap();
                request += 1;
                let result = ws.apply(ApplyRequest {
                    request_id: request_id(request),
                    expected_revision: ws.info().unwrap().revision,
                    edits: vec![ApplyEdit::Remove { path }],
                });
                let expected = match model.resolve(&names) {
                    Some(_) => Outcome::Ok,
                    None => Outcome::NotFound,
                };
                assert_eq!(outcome(result), expected, "{context}");
                if expected == Outcome::Ok {
                    let dir = model.resolve(&names[..names.len() - 1]).unwrap();
                    model.detach(dir, names.last().unwrap());
                }
            }
            // Hold an inode a path reaches.
            54..=65 => {
                let dir = some_dir(&mut rng, &model);
                let name = rng.pick(&NAMES);
                match ws.lookup(dir, name) {
                    Ok(attr) => {
                        assert_eq!(model.child(dir, name), Some(attr.ino), "{context}");
                        *model.held.entry(attr.ino).or_default() += 1;
                    }
                    Err(Error::NotFound) => assert_eq!(model.child(dir, name), None, "{context}"),
                    Err(error) => panic!("{context}: {error:?}"),
                }
            }
            // Release a held inode.
            66..=69 => {
                let held: Vec<Ino> = model.held.keys().copied().collect();
                if held.is_empty() {
                    continue;
                }
                let ino = rng.pick(&held);
                ws.forget(ino, 1);
                let count = model.held.get_mut(&ino).unwrap();
                *count -= 1;
                if *count == 0 {
                    model.held.remove(&ino);
                }
            }
            // Open a held file, or close an open one.
            70..=75 => {
                let files: Vec<Ino> = model
                    .held
                    .keys()
                    .copied()
                    .filter(|ino| !model.nodes[ino].dir)
                    .collect();
                if rng.below(2) == 0 && !files.is_empty() {
                    let ino = rng.pick(&files);
                    ws.open(ino, true).unwrap();
                    *model.open.entry(ino).or_default() += 1;
                } else if let Some((&ino, _)) =
                    model.open.iter().nth(rng.below(model.open.len().max(1)))
                {
                    ws.close(ino);
                    let count = model.open.get_mut(&ino).unwrap();
                    *count -= 1;
                    if *count == 0 {
                        model.open.remove(&ino);
                    }
                }
            }
            // Write to an open file, linked or not.
            76..=81 => {
                let open: Vec<Ino> = model.open.keys().copied().collect();
                if open.is_empty() {
                    continue;
                }
                let ino = rng.pick(&open);
                let byte = b'0' + rng.below(10) as u8;
                let data = &mut model.nodes.get_mut(&ino).unwrap().data;
                let offset = rng.below(data.len() + 2);
                ws.write(ino, offset as u64, &[byte, byte]).unwrap();
                if data.len() < offset + 2 {
                    data.resize(offset + 2, 0);
                }
                data[offset..offset + 2].copy_from_slice(&[byte, byte]);
            }
            // Snapshot.
            82..=95 => {
                request += 1;
                let receipt = snapshot(&ws, request);
                let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
                assert_eq!(tree_of(&tree), model.tree(), "{context}: snapshot");
                check_journal(&ws);
                stats.snapshots += 1;
                stats.held_unlinked += model
                    .held
                    .keys()
                    .filter(|&&ino| !model.reachable(ino))
                    .count();
            }
            // Reopen, cleanly or as after a crash.
            _ => {
                let journal = ws.dir().join("journal.sqlite");
                if rng.below(2) == 0 {
                    ws.close_clean().unwrap();
                } else {
                    drop(ws);
                }
                // Sometimes as if another writer had opened the journal in
                // between, so the open checks its links and must find nothing.
                if rng.below(2) == 0 {
                    Connection::open(&journal)
                        .unwrap()
                        .execute("UPDATE ws_state SET fence = fence + 1 WHERE id = 1", ())
                        .unwrap();
                }
                let (reopened, recovery) = store.open_workspace_reporting(ID).unwrap();
                assert_eq!(recovery.repaired, 0, "{context}");
                assert_eq!(recovery.dropped_writes, 0, "{context}");
                ws = reopened;
                model.reopen();
                stats.reopens += 1;
                for ino in model.nodes.keys() {
                    ws.getattr(*ino).unwrap();
                }
                check_journal(&ws);
            }
        }
        check_handles(&ws, &model);
        if step % 16 == 0 {
            assert_eq!(live_tree(&ws), model.tree(), "{context}: live tree");
            for dir in model.reachable_dirs() {
                let links = ws.directory_link_count(dir).unwrap();
                assert_eq!(links, model.links(dir), "{context}: links of {dir}");
            }
        }
    }
    request += 1;
    let receipt = snapshot(&ws, request);
    let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
    assert_eq!(tree_of(&tree), model.tree(), "seed {seed}: last snapshot");
    ws.close_clean().unwrap();
    let ws = store.open_workspace(ID).unwrap();
    assert_eq!(
        live_tree(&ws),
        model.tree(),
        "seed {seed}: after the last reopen"
    );
    check_journal(&ws);
    stats
}

/// How much of the interesting ground a run covered.
#[derive(Debug, Default)]
struct Stats {
    snapshots: usize,
    reopens: usize,
    /// Held inodes no path reached, summed over snapshots.
    held_unlinked: usize,
}

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn random_edits_handles_snapshots_and_reopens_match_the_model() {
    let seeds = setting("COVALENCE_MODEL_SEEDS", 12) as u64;
    let steps = setting("COVALENCE_MODEL_STEPS", 400);
    let mut total = Stats::default();
    for seed in 0..seeds {
        let profile = if seed % 2 == 0 {
            Profile::CANDIDATE
        } else {
            Profile::TIMESTAMPS
        };
        let stats = run(0x108 + seed, steps, profile);
        total.snapshots += stats.snapshots;
        total.reopens += stats.reopens;
        total.held_unlinked += stats.held_unlinked;
    }
    eprintln!("{seeds} seeds x {steps} steps: {total:?}");
    assert!(
        total.held_unlinked > 0,
        "no snapshot saw a held unlinked inode"
    );
}
