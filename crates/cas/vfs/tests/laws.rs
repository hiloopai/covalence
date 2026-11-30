//! The laws of `SPEC.md` section 9, tested on encoded trees and deltas, with
//! what the laws rest on: closures and copies (section 11), the two names of
//! a file's content (section 4.4), and what a destination can hold of a tree
//! (section 5.3 and the documentation of `project`).
//!
//! Two things here are written from the specification alone and share no
//! code with the crate, so that what the crate produces is compared with
//! what the specification prescribes, not with another output of the crate:
//!
//! - a *model* of trees: nested maps of names, with the lookup of section 7,
//!   the canonical changes of section 8.3, the rejections of section 8.4,
//!   the links and closures of section 11, the layouts of section 4.1, and
//!   the refusals of a destination;
//! - an *encoder*, [`Spec`]: the blocks and CIDs that sections 1, 4, 5 and 8
//!   prescribe for a model tree, a change map and a delta record. It uses the
//!   DRISL and CID crates, and of this crate only the data types of entries
//!   and content links.
//!
//! [`Shelf`] is a store of this file's own, which finds blocks by their
//! hash as the stores of the workspace do, and shows what was read from it
//! and put on it: that is how "reads nothing" and "stores nothing" are
//! tested.
//!
//! Each property names the section or the law it tests. Cases come from a
//! fixed seed, see [`config`], so every run tests the same ones;
//! [`zz_stats`] checks that the kinds of case the properties are about do
//! come up.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_cas_vfs::{
    Content, Delta, Edit, Entry, Error, FileLink, Invalid, MAX_NAME, MAX_TARGET, ManifestCid, Path,
    Profile, Tree, apply,
    closure::{self, Copied, Edge, Kind},
    compose, diff, file, is_name,
    project::{self, Destination},
};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Cid32, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use proptest::{
    prelude::*,
    sample::{Index, select},
    test_runner::RngSeed,
};

// The model.

/// A name, as bytes.
type Name = Vec<u8>;

/// A path as the model has it: its names. The order of lists of byte
/// strings is depth-first order by definition, with no key involved: a
/// directory before what is under it, siblings in bytewise name order.
type Names = Vec<Name>;

/// What the model has under a name. A directory holds what is under it, so
/// two nodes are equal exactly when the path views under them are (SPEC 6).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    File { executable: bool, bytes: Vec<u8> },
    Symlink(Vec<u8>),
    Dir(Dir),
}

/// A directory of the model. A tree is its root directory.
type Dir = BTreeMap<Name, Node>;

/// An edit of a change map: `None` removes the path.
type Change = (Names, Option<Node>);

/// The edits of a change map, by path.
type Changes = BTreeMap<Names, Option<Node>>;

fn empty() -> Node {
    Node::Dir(Dir::new())
}

fn is_dir(node: Option<&Node>) -> bool {
    matches!(node, Some(Node::Dir(_)))
}

/// SPEC 7, lookup: one directory per name. A path is absent when a
/// directory lacks the name, or a name on the way is not a directory. The
/// root path is not looked up.
fn lookup<'a>(dir: &'a Dir, path: &[Name]) -> Option<&'a Node> {
    let (first, rest) = path.split_first()?;
    match (dir.get(first)?, rest) {
        (node, []) => Some(node),
        (Node::Dir(dir), rest) => lookup(dir, rest),
        _ => None,
    }
}

/// SPEC 6, the path view: every path below the root with what is there,
/// depth first.
fn view(dir: &Dir) -> Vec<(Names, &Node)> {
    fn walk<'a>(dir: &'a Dir, prefix: &[Name], view: &mut Vec<(Names, &'a Node)>) {
        for (name, node) in dir {
            let path = [prefix, std::slice::from_ref(name)].concat();
            view.push((path.clone(), node));
            if let Node::Dir(dir) = node {
                walk(dir, &path, view);
            }
        }
    }
    let mut all = Vec::new();
    walk(dir, &[], &mut all);
    all
}

fn paths(dir: &Dir) -> Vec<Names> {
    view(dir).into_iter().map(|(path, _)| path).collect()
}

/// The entries that imply the rest of the tree: files, links and empty
/// directories.
fn leaves(dir: &Dir) -> Vec<(Names, &Node)> {
    let all = view(dir).into_iter();
    all.filter(|(_, node)| !matches!(node, Node::Dir(dir) if !dir.is_empty()))
        .collect()
}

/// Whether `path` lies under `ancestor`, and is not `ancestor` itself.
fn under(path: &[Name], ancestor: &[Name]) -> bool {
    path.len() > ancestor.len() && path.starts_with(ancestor)
}

/// The file or link on the way to `path` that keeps it from existing.
fn blocker(dir: &Dir, path: &[Name]) -> Option<Names> {
    let mut parents = (1..path.len()).map(|depth| &path[..depth]);
    let found = parents.find(|parent| lookup(dir, parent).is_some_and(|node| !is_dir(Some(node))));
    found.map(<[Name]>::to_vec)
}

/// Set `node` at `path`: it replaces what is there, with everything under
/// it, and the directories on the way are made, in place of whatever is not
/// one.
fn put(dir: &mut Dir, path: &[Name], node: Node) {
    let (first, rest) = path.split_first().expect("a path below the root");
    if rest.is_empty() {
        dir.insert(first.clone(), node);
        return;
    }
    let child = dir.entry(first.clone()).or_insert_with(empty);
    if !is_dir(Some(child)) {
        *child = empty();
    }
    let Node::Dir(child) = child else {
        unreachable!()
    };
    put(child, rest, node)
}

/// Remove what is at `path`, with everything under it.
fn take(dir: &mut Dir, path: &[Name]) -> Option<Node> {
    let (first, rest) = path.split_first()?;
    if rest.is_empty() {
        return dir.remove(first);
    }
    match dir.get_mut(first)? {
        Node::Dir(child) => take(child, rest),
        _ => None,
    }
}

/// SPEC 8.3: the edits that `changes(B, R, root path)` emits, in the order
/// it emits them.
fn changes(basis: &Dir, result: &Dir) -> Vec<Change> {
    fn emit(b: &Dir, r: &Dir, p: &[Name], edits: &mut Vec<Change>) {
        let names: BTreeSet<&Name> = b.keys().chain(r.keys()).collect();
        for n in names {
            let (eb, er) = (b.get(n), r.get(n));
            let path = [p, std::slice::from_ref(n)].concat();
            match (eb, er) {
                _ if eb == er => {}
                (Some(Node::Dir(b)), Some(Node::Dir(r))) => emit(b, r, &path, edits),
                (_, None) => edits.push((path, None)),
                (_, Some(er)) => edits.push((path, Some(er.clone()))),
            }
        }
    }
    let mut edits = Vec::new();
    emit(basis, result, &[], &mut edits);
    edits
}

/// SPEC 8.4, step 2: `basis` with the entries that `edits` name replaced or
/// removed, every other entry as it is, and directories that become empty
/// kept.
fn patched<'a>(basis: &Dir, edits: impl IntoIterator<Item = (&'a Names, &'a Option<Node>)>) -> Dir {
    let mut dir = basis.clone();
    for (path, edit) in edits {
        match edit {
            Some(node) => put(&mut dir, path, node.clone()),
            None => drop(take(&mut dir, path)),
        }
    }
    dir
}

/// SPEC 8.4: every reason to reject `edits` as the changes for `basis`,
/// each with the path of the edit at fault. There is none exactly when the
/// edits are canonical for `basis`.
fn violations(basis: &Dir, edits: &Changes) -> Vec<(Names, Invalid)> {
    let mut found = Vec::new();
    for (path, edit) in edits {
        let mut fault = |reason| found.push((path.clone(), reason));
        for parent in (1..path.len()).map(|depth| &path[..depth]) {
            if edits.contains_key(parent) {
                fault(Invalid::EditBelowEdit);
            }
            match lookup(basis, parent) {
                Some(Node::Dir(_)) => {}
                Some(_) => fault(Invalid::ParentNotDirectory),
                None => fault(Invalid::MissingParent),
            }
        }
        match (lookup(basis, path), edit) {
            (None, None) => fault(Invalid::RemoveAbsent),
            (Some(old), Some(new)) => {
                if old == new {
                    fault(Invalid::SetEqual);
                }
                if is_dir(Some(old)) && is_dir(Some(new)) {
                    fault(Invalid::SetDirectoryOverDirectory);
                }
            }
            _ => {}
        }
    }
    found
}

// The encoder.

/// The parameters of a profile (SPEC 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
    chunk_bits: u8,
    fanout_bits: u8,
}

/// 16-byte chunks under index nodes of 4: files of a few hundred bytes have
/// indexes of several levels.
const SMALL: Params = Params {
    chunk_bits: 4,
    fanout_bits: 2,
};

/// The candidate profile.
const CANDIDATE: Params = Params {
    chunk_bits: 20,
    fanout_bits: 10,
};

/// The least profile: one byte per chunk, two children per index node.
const LEAST: Params = Params {
    chunk_bits: 0,
    fanout_bits: 1,
};

impl Params {
    /// SPEC 2: the profile ID.
    fn id(self) -> String {
        let Params {
            chunk_bits,
            fanout_bits,
        } = self;
        format!("vc.cov.fs.x1.source.c{chunk_bits}.f{fanout_bits}")
    }

    fn profile(self) -> Profile {
        Profile::new(self.chunk_bits, self.fanout_bits).unwrap()
    }
}

/// SPEC 3: the key of a path, its names joined by `0x00`.
fn key(path: &[Name]) -> Vec<u8> {
    path.join(&0)
}

/// SPEC 4.4: the flat CID of a byte stream, `01 55 1e 20 ‖ BLAKE3(bytes)`.
/// It names the bytes, whatever the profile.
fn flat_cid(bytes: &[u8]) -> Blake3 {
    let digest = HashFn::Blake3.digest(bytes);
    Blake3::from_bytes(&[&[0x01, 0x55, 0x1e, 0x20][..], &digest[..]].concat()).unwrap()
}

/// SPEC 5.2: whether an item with `key` ends a node of `level` that holds
/// at least two items.
fn ends(level: u8, key: &[u8]) -> bool {
    let digest = HashFn::Blake3.digest(&[&[level], key].concat());
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) < 0x0400_0000
}

/// SPEC 5.1: the encoding of an entry.
fn value(entry: &Entry) -> Value {
    Value::List(match entry {
        Entry::File {
            executable,
            content,
        } => vec![
            Value::Integer(i64::from(*executable)),
            Value::Link(content.link.cid()),
            Value::Integer(content.size as i64),
        ],
        Entry::Symlink { target } => vec![Value::Integer(2), Value::Bytes(target.clone())],
        Entry::Directory { root } => vec![Value::Integer(3), Value::Link(*root)],
    })
}

/// SPEC 8.2: the encoding of an edit.
fn edit_value(edit: Option<&Entry>) -> Value {
    edit.map_or(Value::Null, value)
}

/// A writer of the format that follows the specification and nothing else.
/// It keeps every block it writes.
struct Spec {
    params: Params,
    /// The blocks, by CID.
    blocks: BTreeMap<Cid<Bdasl>, Vec<u8>>,
    /// Those of the blocks that are nodes of Prolly maps.
    nodes: BTreeSet<Cid<Bdasl>>,
}

impl Spec {
    fn new(params: Params) -> Self {
        Spec {
            params,
            blocks: BTreeMap::new(),
            nodes: BTreeSet::new(),
        }
    }

    /// SPEC 1.1: a block, named by the BLAKE3 hash of its bytes.
    fn block(&mut self, codec: Codec, bytes: Vec<u8>) -> Cid<Bdasl> {
        let cid = Cid::<Bdasl>::of(codec, HashFn::Blake3, &bytes);
        self.blocks.insert(cid, bytes);
        cid
    }

    fn raw(&mut self, bytes: &[u8]) -> Cid<Bdasl> {
        self.block(Codec::Raw, bytes.to_vec())
    }

    /// SPEC 1.2: a record of `kind` with `fields`, in DRISL.
    fn record<const N: usize>(&mut self, kind: &str, fields: [(&str, Value); N]) -> Cid<Bdasl> {
        let kind = [("$type", Value::String(kind.to_owned()))];
        let fields = kind.into_iter().chain(fields);
        let record = fields.map(|(field, value)| (field.to_owned(), value));
        let bytes = Value::Map(record.collect()).encode().unwrap();
        self.block(Codec::Drisl, bytes)
    }

    /// SPEC 4.1 and 4.4: the content link of a file. It is the flat CID of
    /// the bytes when they fit in a chunk, and otherwise the manifest: the
    /// record CID of the root of the index.
    fn content(&mut self, bytes: &[u8]) -> FileLink {
        let chunk = 1usize << self.params.chunk_bits;
        let fanout = 1usize << self.params.fanout_bits;
        if bytes.len() <= chunk {
            let flat = flat_cid(bytes);
            assert_eq!(self.raw(bytes), Cid::<Bdasl>::from(flat));
            return FileLink::Flat(flat);
        }
        let chunks = bytes.chunks(chunk);
        let mut items: Vec<(i64, Cid<Bdasl>)> = chunks
            .map(|chunk| (chunk.len() as i64, self.raw(chunk)))
            .collect();
        while items.len() > 1 {
            let groups = items.chunks(fanout);
            items = groups
                .map(|group| {
                    let child = |&(length, link)| {
                        Value::List(vec![Value::Integer(length), Value::Link(link)])
                    };
                    let children = Value::List(group.iter().map(child).collect());
                    let length = group.iter().map(|&(length, _)| length).sum();
                    let node = self.record("vc.cov.fs.x1.file", [("children", children)]);
                    (length, node)
                })
                .collect();
        }
        FileLink::Manifest(ManifestCid::new(items[0].1).unwrap())
    }

    /// SPEC 5.1: the entry of a node, after writing what it links to.
    fn entry(&mut self, node: &Node) -> Entry {
        match node {
            Node::File { executable, bytes } => Entry::File {
                executable: *executable,
                content: Content {
                    link: self.content(bytes),
                    size: bytes.len() as u64,
                },
            },
            Node::Symlink(target) => Entry::symlink(target.clone()),
            Node::Dir(dir) => Entry::directory(self.root(dir)),
        }
    }

    /// SPEC 5.2: the root of the Prolly map of `entries`, which come in key
    /// order.
    fn map(&mut self, entries: impl IntoIterator<Item = (Vec<u8>, Value)>) -> Cid<Bdasl> {
        // The items of a level: each with its key, the number of entries
        // under it, and what the node that holds it lists.
        let leaf = |(key, value): (Vec<u8>, Value)| {
            let item = Value::List(vec![Value::Bytes(key.clone().into()), value]);
            (key, 1, item)
        };
        let mut items: Vec<(Vec<u8>, i64, Value)> = entries.into_iter().map(leaf).collect();
        for level in 0u8.. {
            let mut nodes = vec![Vec::new()];
            for item in items {
                let boundary = ends(level, &item.0);
                let node = nodes.last_mut().unwrap();
                node.push(item);
                if node.len() == 1024 || (node.len() >= 2 && boundary) {
                    nodes.push(Vec::new());
                }
            }
            // The last node ends where the items do. Only the empty map has
            // a node without items.
            if nodes.len() > 1 && nodes.last().is_some_and(Vec::is_empty) {
                nodes.pop();
            }
            let (kind, field) = match level {
                0 => ("vc.cov.prolly.leaf", "entries"),
                _ => ("vc.cov.prolly.branch", "children"),
            };
            let mut cids = Vec::new();
            items = Vec::new();
            for node in nodes {
                let first = node.first().map(|item| item.0.clone()).unwrap_or_default();
                let count = node.iter().map(|item| item.1).sum();
                let listed = node.into_iter().map(|item| item.2).collect();
                let cid = self.record(kind, [(field, Value::List(listed))]);
                self.nodes.insert(cid);
                cids.push(cid);
                let child = vec![
                    Value::Bytes(first.clone().into()),
                    Value::Integer(count),
                    Value::Link(cid),
                ];
                items.push((first, count, Value::List(child)));
            }
            if let [root] = cids[..] {
                return root;
            }
        }
        unreachable!("a level of one node is the root")
    }

    /// SPEC 5.2 and 6: the root of a directory, and so of a tree.
    fn root(&mut self, dir: &Dir) -> Cid<Bdasl> {
        let entries: Vec<_> = dir
            .iter()
            .map(|(name, node)| (name.clone(), value(&self.entry(node))))
            .collect();
        self.map(entries)
    }

    /// SPEC 8.2: the root of the change map that holds `edits`, which come
    /// in path order.
    fn changes<'a>(
        &mut self,
        edits: impl IntoIterator<Item = (&'a Names, &'a Option<Node>)>,
    ) -> Cid<Bdasl> {
        let entries: Vec<_> = edits
            .into_iter()
            .map(|(path, edit)| {
                let entry = edit.as_ref().map(|node| self.entry(node));
                (key(path), edit_value(entry.as_ref()))
            })
            .collect();
        self.map(entries)
    }

    /// SPEC 8.1 and 11: the record of the delta between the trees with
    /// these roots, whose change map holds `edits`, and its CID. This writes
    /// what a delta brings to a store that has the basis: the change map,
    /// what its entries link to, and the record.
    fn seal(
        &mut self,
        basis: Cid<Bdasl>,
        result: Cid<Bdasl>,
        edits: &[Change],
    ) -> (Cid<Bdasl>, Delta) {
        let changes = self.changes(edits.iter().map(|(path, edit)| (path, edit)));
        let fields = [
            ("profile", Value::String(self.params.id())),
            ("basisTree", Value::Link(basis)),
            ("resultTree", Value::Link(result)),
            ("changes", Value::Link(changes)),
        ];
        let cid = self.record("vc.cov.fs.x1.delta", fields);
        let profile = self.params.profile();
        let delta = Delta {
            profile,
            basis,
            result,
            changes,
        };
        (cid, delta)
    }

    /// SPEC 8.3: the delta from one tree to another, and its CID, after
    /// writing both trees.
    fn delta(&mut self, basis: &Dir, result: &Dir) -> (Cid<Bdasl>, Delta) {
        let (from, to) = (self.root(basis), self.root(result));
        self.seal(from, to, &changes(basis, result))
    }

    /// The root that the specification gives the tree `dir`.
    fn root_of(params: Params, dir: &Dir) -> Cid<Bdasl> {
        Spec::new(params).root(dir)
    }

    /// The path view of `dir` as the crate shows it: each path with its
    /// entry, depth first.
    fn view_of(params: Params, dir: &Dir) -> Vec<(Path, Entry)> {
        let mut spec = Spec::new(params);
        let all = view(dir).into_iter();
        all.map(|(names, node)| (path(&names), spec.entry(node)))
            .collect()
    }

    /// Edits of the model as the crate shows them: each path with its
    /// edit, in the order given.
    fn edits_of(params: Params, edits: &[Change]) -> Vec<(Path, Edit)> {
        let mut spec = Spec::new(params);
        let shown = edits.iter().map(|(names, edit)| match edit {
            Some(node) => (path(names), Edit::Set(spec.entry(node))),
            None => (path(names), Edit::Remove),
        });
        shown.collect()
    }

    /// Store every block on `cas`, as a writer of another make would.
    fn stock(&self, cas: &dyn Cas) {
        for (cid, bytes) in &self.blocks {
            let stored: Cid32 = cas.put(bytes.clone().into()).unwrap();
            assert!(stored.same_multihash(&(*cid).into()));
        }
    }
}

fn path(names: &[Name]) -> Path {
    Path::from_names(names).unwrap()
}

fn names(path: &Path) -> Names {
    path.names().map(<[u8]>::to_vec).collect()
}

// Edits of a model tree, chosen with the tree in view.

/// A path chosen with a tree in view: one the tree has, one under or beside
/// one it has, or any.
#[derive(Clone, Debug)]
enum Spot {
    At(Index),
    Near(Index, Name),
    Free(Names),
}

fn pick(index: &Index, among: &[Names]) -> Option<Names> {
    (!among.is_empty()).then(|| index.get(among).clone())
}

impl Spot {
    fn path(&self, dir: &Dir) -> Names {
        let all = paths(dir);
        let pick = |index| pick(index, &all).unwrap_or_default();
        match self {
            Spot::At(index) => match pick(index) {
                root if root.is_empty() => vec![b"a".to_vec()],
                path => path,
            },
            Spot::Near(index, name) => {
                let mut path = pick(index);
                // Under a directory, and beside anything else.
                if !path.is_empty() && !is_dir(lookup(dir, &path)) {
                    path.pop();
                }
                path.push(name.clone());
                path
            }
            Spot::Free(path) => path.clone(),
        }
    }
}

/// An edit of a tree.
#[derive(Clone, Debug)]
enum Op {
    /// Set a file, a link or an empty directory.
    Put(Spot, Node),
    /// Remove a path, with what is under it.
    Remove(Spot),
    /// Move an entry, with what is under it.
    Move(Index, Spot),
    /// Change only the executable bit of a file.
    Chmod(Index),
    /// Put a directory where a file or a link is, holding it under a name;
    /// or a file, a link or an empty directory where a directory is.
    Swap(Index, Name, Node),
    /// Empty a directory, and keep it.
    Clear(Index),
    /// Remove an entry, and put the same back.
    Recreate(Index),
    /// Change every entry of a directory whose position divides by a step.
    Churn(Index, usize),
}

fn files(dir: &Dir) -> Vec<Names> {
    let all = view(dir).into_iter();
    all.filter(|(_, node)| matches!(node, Node::File { .. }))
        .map(|(path, _)| path)
        .collect()
}

/// The paths of the directories, the root first.
fn directories(dir: &Dir) -> Vec<Names> {
    let below = view(dir).into_iter().filter(|(_, node)| is_dir(Some(node)));
    let below = below.map(|(path, _)| path);
    [Names::new()].into_iter().chain(below).collect()
}

/// The directory at `path`, which may be the root path.
fn directory<'a>(dir: &'a Dir, path: &[Name]) -> &'a Dir {
    match lookup(dir, path) {
        None if path.is_empty() => dir,
        Some(Node::Dir(dir)) => dir,
        other => panic!("{path:?} is {other:?}, not a directory"),
    }
}

/// Whether the entry at `from` can move to `to`: neither is under the
/// other, and no file or link is on the way.
fn movable(dir: &Dir, from: &[Name], to: &[Name]) -> bool {
    from != to && !under(from, to) && !under(to, from) && blocker(dir, to).is_none()
}

/// The entries of `dir` that [`Op::Churn`] changes, as they are afterwards:
/// files change their executable bit and links their target.
fn churned(dir: &Dir, step: usize) -> Vec<(Name, Node)> {
    let picked = dir.iter().step_by(step);
    let changed = picked.filter_map(|(name, node)| {
        let node = match node {
            Node::File { executable, bytes } => Node::File {
                executable: !executable,
                bytes: bytes.clone(),
            },
            Node::Symlink(target) if target.len() < MAX_TARGET => {
                Node::Symlink([&target[..], b"!"].concat())
            }
            Node::Symlink(_) => Node::Symlink(b"!".to_vec()),
            Node::Dir(_) => return None,
        };
        Some((name.clone(), node))
    });
    changed.collect()
}

/// What `op` makes of a tree. Where it cannot be done, it does nothing.
fn step(dir: &mut Dir, op: &Op) {
    match op {
        Op::Put(spot, node) => put(dir, &spot.path(dir), node.clone()),
        Op::Remove(spot) => drop(take(dir, &spot.path(dir))),
        Op::Move(from, to) => {
            let (from, to) = (pick(from, &paths(dir)), to.path(dir));
            if let Some(from) = from.filter(|from| movable(dir, from, &to)) {
                let node = take(dir, &from).unwrap();
                put(dir, &to, node);
            }
        }
        Op::Chmod(at) => {
            if let Some(at) = pick(at, &files(dir)) {
                let Some(Node::File { executable, bytes }) = take(dir, &at) else {
                    unreachable!()
                };
                let executable = !executable;
                put(dir, &at, Node::File { executable, bytes });
            }
        }
        Op::Swap(at, name, leaf) => {
            if let Some(at) = pick(at, &paths(dir)) {
                let new = match take(dir, &at).unwrap() {
                    Node::Dir(_) => leaf.clone(),
                    old => Node::Dir(Dir::from([(name.clone(), old)])),
                };
                put(dir, &at, new);
            }
        }
        Op::Clear(at) => match pick(at, &directories(dir)).unwrap() {
            root if root.is_empty() => dir.clear(),
            at => put(dir, &at, empty()),
        },
        Op::Recreate(_) => {}
        Op::Churn(at, step) => {
            let at = pick(at, &directories(dir)).unwrap();
            for (name, node) in churned(directory(dir, &at), *step) {
                put(dir, &[&at[..], &[name]].concat(), node);
            }
        }
    }
}

fn evolved(dir: &Dir, ops: &[Op]) -> Dir {
    let mut dir = dir.clone();
    ops.iter().for_each(|op| step(&mut dir, op));
    dir
}

/// Names that tie knots in a directory's map: with these thirteen entries
/// the chunking rule of SPEC 5.2 cuts a node after every second item at
/// three levels, so that the map has four levels of nodes, where a
/// directory of thousands of arbitrary names has three. `k0x`, `k20`,
/// `kc8`, `kde`, `kez` and `kmp` end leaves; `k2`, `kcx` and `kjd` end
/// nodes of level 1, and `k6e` one of level 2.
const KNOTS: &[&str] = &[
    "k0a", "k0x", "k2", "k20", "k6e", "kc8", "kcx", "kde", "kdf", "kez", "kjd", "kmp", "kmq",
];

/// The directory of [`KNOTS`], without the names in `but`: a small file
/// under each name.
fn knotted(but: &[&str]) -> Dir {
    let names = KNOTS.iter().filter(|name| !but.contains(name));
    let entry = |name: &&str| (name.as_bytes().to_vec(), file(name.as_bytes()[1], 2));
    names.map(entry).collect()
}

/// The generators. They are nasty on purpose.
mod arb {
    use proptest::{collection::SizeRange, collection::vec, option};

    use super::*;

    /// Names that sort in surprising ways. Next to a directory `a`, whose
    /// entries have keys that start with `a` and `0x00`:
    ///
    /// - `a\x01` is the first name that sorts after all of them;
    /// - `a-b` and `a.b` sort after them, though `-` and `.` sort before
    ///   the `/` that paths are printed with, and `a0` after;
    /// - `ab` and `a\xff` are plain longer names.
    ///
    /// The rest are the least and the greatest names, names of dots that
    /// are not `.` or `..`, and names that are not UTF-8.
    const NAMES: &[&[u8]] = &[
        b"a",
        b"b",
        b"ab",
        b"a.b",
        b"a-b",
        b"a0",
        b"a\x01",
        b"a\xff",
        b"\x01",
        b"\xff",
        b"-",
        b"0",
        b"...",
        b".a",
        b"a.",
        b"\xc3\x28",
        b"\xff\xfe",
        b"caf\xe9",
    ];

    /// The bytes of the other names: the least byte a name holds, the
    /// neighbours of `/`, two letters, and the greatest byte.
    const ALPHABET: &[u8] = &[0x01, b'-', b'.', b'0', b'a', b'b', 0xff];

    pub fn name() -> impl Strategy<Value = Name> {
        let short = vec(select(ALPHABET), 1..4).prop_map(|name| match &name[..] {
            b"." | b".." => b"...".to_vec(),
            _ => name,
        });
        // The longest names. They differ in their last byte only.
        let long = select(ALPHABET).prop_map(|last| {
            let mut name = std::vec![b'a'; MAX_NAME];
            name[MAX_NAME - 1] = last;
            name
        });
        prop_oneof![
            12 => select(NAMES).prop_map(<[u8]>::to_vec),
            4 => short,
            1 => long,
        ]
    }

    /// A path below the root, up to four names deep.
    pub fn path() -> impl Strategy<Value = Names> {
        vec(name(), 1..=4)
    }

    /// Sizes at the edges of the chunks and index nodes of [`SMALL`].
    const SIZES: &[usize] = &[16, 17, 32, 33, 64, 65, 256, 257];

    /// `size` bytes of few distinct values, so that files, chunks and index
    /// nodes repeat.
    pub fn filled(size: usize, seed: u8, pattern: u8) -> Vec<u8> {
        let byte = |i: usize| match pattern {
            // One byte throughout: every full chunk is the same block.
            0 => seed,
            // One chunk throughout.
            1 => seed ^ (i % 16) as u8,
            _ => seed ^ (i as u8).wrapping_mul(7),
        };
        (0..size).map(byte).collect()
    }

    /// The content of a file: often empty or shorter than a chunk, and of
    /// few distinct bytes, so that files, chunks and index nodes repeat.
    pub fn content() -> impl Strategy<Value = Vec<u8>> {
        let size = prop_oneof![
            3 => Just(0usize),
            6 => 1..16usize,
            4 => select(SIZES),
            2 => 17..300usize,
        ];
        (size, 0..3u8, 0..3u8).prop_map(|(size, seed, pattern)| filled(size, seed, pattern))
    }

    /// A small profile: chunks of 1 to 64 bytes under index nodes of 2 to
    /// 8, so that files of a few hundred bytes have indexes of any height.
    pub fn small() -> impl Strategy<Value = Params> {
        let parts = (select(&[0u8, 2, 3, 4, 5, 6][..]), 1..=3u8);
        parts.prop_map(|(chunk_bits, fanout_bits)| Params {
            chunk_bits,
            fanout_bits,
        })
    }

    /// Two different small profiles. Often they have the same chunks and
    /// another fan-out, and then a file of few chunks has one index under
    /// both; or the same fan-out and other chunks.
    pub fn profiles() -> impl Strategy<Value = (Params, Params)> {
        let two = (small(), small(), 0..4u8).prop_map(|(ours, mut theirs, alike)| {
            match alike {
                0 => theirs.chunk_bits = ours.chunk_bits,
                1 => theirs.fanout_bits = ours.fanout_bits,
                _ => {}
            }
            (ours, theirs)
        });
        two.prop_filter("one profile, not two", |(ours, theirs)| ours != theirs)
    }

    /// The targets of links: paths, bytes that are not UTF-8, and the
    /// longest.
    const TARGETS: &[&[u8]] = &[
        b"a",
        b"../a",
        b"/",
        b"a/b",
        b".",
        b"\xff\xfe",
        b"\x01",
        b"a b\n",
    ];

    /// A file, a link or an empty directory.
    pub fn leaf() -> impl Strategy<Value = Node> {
        let file = (any::<bool>(), content());
        let target = prop_oneof![
            8 => select(TARGETS).prop_map(<[u8]>::to_vec),
            1 => Just(std::vec![b't'; MAX_TARGET]),
        ];
        prop_oneof![
            6 => file.prop_map(|(executable, bytes)| Node::File { executable, bytes }),
            2 => target.prop_map(Node::Symlink),
            2 => Just(empty()),
        ]
    }

    /// A directory of so many entries that its map has several nodes, with
    /// where to put it. Two of them differ in most entries, or in none.
    fn wide() -> impl Strategy<Value = (Names, Dir)> {
        let at = prop_oneof![
            Just(std::vec![b"wide".to_vec()]),
            Just(std::vec![b"a".to_vec(), b"wide".to_vec()]),
        ];
        (at, 70..260usize, 0..3u8).prop_map(|(at, width, seed)| {
            let entry = |i: usize| {
                let node = match i % 13 {
                    0 => empty(),
                    1 => Node::Symlink(std::vec![b't', b'0' + seed]),
                    _ => Node::File {
                        executable: i.is_multiple_of(5),
                        bytes: std::vec![b'0' + seed, (i % 7) as u8],
                    },
                };
                (format!("w{i:03}").into_bytes(), node)
            };
            (at, (0..width).map(entry).collect())
        })
    }

    /// A directory of the names of [`KNOTS`], each left out now and then,
    /// with where to put it. Its map has up to four levels of nodes of a
    /// few items each, cut at other names when a name is left out, so that
    /// an edit of an entry or two rebuilds nodes at several levels.
    fn knotty() -> impl Strategy<Value = (Names, Dir)> {
        let at = prop_oneof![
            Just(std::vec![b"knot".to_vec()]),
            Just(std::vec![b"a".to_vec(), b"knot".to_vec()]),
        ];
        let kept = vec(prop::bool::weighted(0.85), KNOTS.len());
        (at, kept).prop_map(|(at, kept)| {
            let left_out = KNOTS.iter().zip(kept).filter(|(_, kept)| !kept);
            let left_out: Vec<&str> = left_out.map(|(name, _)| *name).collect();
            (at, knotted(&left_out))
        })
    }

    /// A tree: leaves at paths that collide, so that later ones replace
    /// earlier ones and make directories of files; and now and then a wide
    /// directory, or a knotty one.
    pub fn tree() -> impl Strategy<Value = Dir> {
        let entries = prop_oneof![
            8 => vec((path(), leaf()), 0..24),
            1 => vec((path(), leaf()), 24..64),
        ];
        let large = (
            option::weighted(0.15, wide()),
            option::weighted(0.15, knotty()),
        );
        (entries, large).prop_map(|(entries, (wide, knotty))| {
            let mut dir = Dir::new();
            for (path, node) in entries {
                put(&mut dir, &path, node);
            }
            for (path, large) in wide.into_iter().chain(knotty) {
                put(&mut dir, &path, Node::Dir(large));
            }
            dir
        })
    }

    pub fn spot() -> impl Strategy<Value = Spot> {
        prop_oneof![
            3 => any::<Index>().prop_map(Spot::At),
            3 => (any::<Index>(), name()).prop_map(|(at, name)| Spot::Near(at, name)),
            2 => path().prop_map(Spot::Free),
        ]
    }

    pub fn op() -> impl Strategy<Value = Op> {
        let index = any::<Index>;
        prop_oneof![
            4 => (spot(), leaf()).prop_map(|(at, node)| Op::Put(at, node)),
            3 => spot().prop_map(Op::Remove),
            3 => (index(), spot()).prop_map(|(from, to)| Op::Move(from, to)),
            2 => index().prop_map(Op::Chmod),
            2 => (index(), name(), leaf()).prop_map(|(at, name, node)| Op::Swap(at, name, node)),
            1 => index().prop_map(Op::Clear),
            1 => index().prop_map(Op::Recreate),
            1 => (index(), 1..4usize).prop_map(|(at, step)| Op::Churn(at, step)),
        ]
    }

    pub fn ops(size: impl Into<SizeRange>) -> impl Strategy<Value = Vec<Op>> {
        vec(op(), size)
    }

    /// Two trees: mostly the second is the first with a few edits, so that
    /// they share most of what they hold.
    pub fn pair() -> impl Strategy<Value = (Dir, Dir)> {
        let related = (tree(), ops(1..6)).prop_map(|(basis, ops)| {
            let result = evolved(&basis, &ops);
            (basis, result)
        });
        prop_oneof![4 => related, 1 => (tree(), tree())]
    }

    /// Three trees: a history, two edits of one tree, or unrelated trees.
    pub fn triple() -> impl Strategy<Value = (Dir, Dir, Dir)> {
        let edits = || (tree(), ops(1..5), ops(1..5));
        let history = edits().prop_map(|(origin, first, second)| {
            let previous = evolved(&origin, &first);
            let current = evolved(&previous, &second);
            (origin, previous, current)
        });
        let fork = edits().prop_map(|(previous, first, second)| {
            (
                evolved(&previous, &first),
                previous.clone(),
                evolved(&previous, &second),
            )
        });
        prop_oneof![4 => history, 2 => fork, 1 => (tree(), tree(), tree())]
    }

    pub fn params() -> impl Strategy<Value = Params> {
        prop_oneof![6 => Just(SMALL), 2 => Just(CANDIDATE), 1 => Just(LEAST)]
    }
}

/// A fixed seed and no file of past failures, so that every run tests the
/// same cases and writes nothing. To look further, set `PROPTEST_RNG_SEED`
/// to another seed, or `PROPTEST_CASES` to a number of cases per property.
fn config(cases: u32) -> ProptestConfig {
    let env = ProptestConfig::default();
    ProptestConfig {
        cases: match std::env::var_os("PROPTEST_CASES") {
            Some(_) => env.cases,
            None => cases,
        },
        rng_seed: match env.rng_seed {
            RngSeed::Random => RngSeed::Fixed(0x00c0_7a1e_ce00_f500),
            seed => seed,
        },
        failure_persistence: None,
        ..env
    }
}

/// A small deterministic shuffle, seeded by the test case.
fn shuffle<T>(items: &mut [T], mut seed: u64) {
    for i in (1..items.len()).rev() {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        items.swap(i, (seed >> 33) as usize % (i + 1));
    }
}

// Trees on stores.

/// A store, and the profile its trees are read under.
#[derive(Clone)]
struct Host {
    cas: Arc<dyn Cas>,
    params: Params,
}

fn walk(tree: &Tree) -> Result<Vec<(Path, Entry)>, Error> {
    tree.walk()?.collect()
}

impl Host {
    fn new(params: Params) -> Self {
        let cas = MemoryCas::default().into_dyn();
        Host { cas, params }
    }

    fn profile(&self) -> Profile {
        self.params.profile()
    }

    fn open(&self, root: Cid<Bdasl>) -> Tree {
        Tree::open(self.cas.clone(), self.profile(), root)
    }

    fn has(&self, cid: Cid<Bdasl>) -> bool {
        self.cas.has(&cid.into()).unwrap()
    }

    /// The entry of `node`, after storing what it links to with the crate:
    /// a file's content, and a directory as a tree of its own.
    fn entry(&self, node: &Node) -> Entry {
        match node {
            Node::File { executable, bytes } => Entry::File {
                executable: *executable,
                content: file::store(&*self.cas, self.profile(), bytes).unwrap(),
            },
            Node::Symlink(target) => Entry::symlink(target.clone()),
            Node::Dir(dir) => Entry::directory(self.tree(dir).root()),
        }
    }

    /// The tree of `dir`, built from its files, links and empty directories.
    /// Its root is the one the specification gives it.
    fn tree(&self, dir: &Dir) -> Tree {
        let entries = leaves(dir).into_iter();
        let entries: Vec<_> = entries
            .map(|(names, node)| (path(&names), self.entry(node)))
            .collect();
        let tree = Tree::build(self.cas.clone(), self.profile(), entries).unwrap();
        assert_eq!(tree.root(), Spec::root_of(self.params, dir));
        tree
    }

    /// Property 7: `tree` holds `dir` as before, whatever failed since.
    fn intact(&self, tree: &Tree, dir: &Dir) {
        assert_eq!(tree.root(), Spec::root_of(self.params, dir));
        tree.verify().unwrap();
        let reopened = self.open(tree.root());
        reopened.verify().unwrap();
        assert_eq!(walk(&reopened).unwrap(), Spec::view_of(self.params, dir));
    }
}

/// The entries of the directory at `at`, read page by page.
fn pages(tree: &Tree, at: &Path, limit: usize) -> Vec<(Bytes, Entry)> {
    let (mut all, mut after) = (Vec::new(), None::<Bytes>);
    loop {
        let page = tree.list(at, after.as_deref(), limit).unwrap();
        assert!(page.len() <= limit);
        // A page shorter than the limit is the last.
        let last = page.len() < limit;
        after = page.last().map(|(name, _)| name.clone()).or(after);
        all.extend(page);
        if last {
            return all;
        }
    }
}

/// SPEC 6 and 7: every read of `tree` gives what the model `dir` has.
/// `probes` are more paths to look up and names to list from; `limit` is a
/// page size.
fn check_reads(host: &Host, tree: &Tree, dir: &Dir, probes: &[Names], limit: usize) {
    let (params, profile) = (host.params, host.profile());
    let mut spec = Spec::new(params);
    assert_eq!(tree.root(), spec.root(dir));
    assert_eq!(tree.is_empty(), dir.is_empty());
    tree.verify().unwrap();

    // The walk is the path view, in the order of `Path`.
    let want = Spec::view_of(params, dir);
    let got = walk(tree).unwrap();
    assert_eq!(got, want);
    assert!(got.is_sorted_by(|a, b| a.0 < b.0));

    // Lookup finds every path of the view, and the tree at the root path.
    let root = Entry::directory(tree.root());
    assert_eq!(tree.lookup(&Path::root()).unwrap(), Some(root));
    for (at, entry) in &want {
        assert_eq!(tree.lookup(at).unwrap().as_ref(), Some(entry));
        // SPEC 5.1: the entry is encoded as the table says, and read back.
        assert_eq!(entry.to_value(), value(entry));
        assert_eq!(&Entry::from_value(profile, &value(entry)).unwrap(), entry);
    }

    // Lookup of paths around those of the view, most of them absent: under
    // each, also through files and links, and beside each.
    let around = view(dir).into_iter().flat_map(|(names, _)| {
        let (last, parent) = names.split_last().unwrap();
        let beside = |name: Name| [parent, &[name]].concat();
        [
            [&names[..], &[b"a".to_vec()]].concat(),
            [&names[..], &[b"a".to_vec(), b"b".to_vec()]].concat(),
            beside([&last[..], b"\x01"].concat()),
            beside(last[..last.len() - 1].to_vec()),
        ]
    });
    let around = around.chain(probes.iter().cloned());
    for names in around.filter(|names| names.iter().all(|name| is_name(name))) {
        let want = lookup(dir, &names).map(|node| spec.entry(node));
        assert_eq!(tree.lookup(&path(&names)).unwrap(), want, "{names:?}");
    }

    // Files read back, and nothing else reads as a file.
    for (names, node) in view(dir) {
        let at = path(&names);
        match node {
            Node::File { bytes, .. } => {
                assert_eq!(tree.read(&at).unwrap(), &bytes[..]);
                let (from, len) = (bytes.len() / 3, limit * 5);
                let to = bytes.len().min(from + len);
                let part = tree.read_at(&at, from as u64, len as u64).unwrap();
                assert_eq!(part, &bytes[from..to]);
            }
            _ => assert!(matches!(tree.read(&at), Err(Error::NotAFile { path }) if path == at)),
        }
    }

    // Listing: the pages of a directory make up its entries in name order,
    // whatever the page size. A directory is a tree (SPEC 6).
    for names in directories(dir) {
        let (at, listed) = (path(&names), directory(dir, &names));
        let entry = |(name, node): (&Name, &Node)| (Bytes::from(name.clone()), spec.entry(node));
        let want: Vec<(Bytes, Entry)> = listed.iter().map(entry).collect();
        for limit in [1, 2, limit, 1000] {
            assert_eq!(pages(tree, &at, limit), want, "{at} by {limit}");
        }
        assert_eq!(tree.list(&at, None, 0).unwrap(), []);
        for after in probes.iter().filter_map(|probe| probe.first()) {
            let rest: Vec<_> = want
                .iter()
                .filter(|(name, _)| name > after)
                .cloned()
                .collect();
            assert_eq!(tree.list(&at, Some(after), 1000).unwrap(), rest);
        }
        let subtree = tree.subtree(&at).unwrap();
        assert_eq!(subtree.root(), Spec::root_of(params, listed));
        assert_eq!(walk(&subtree).unwrap(), Spec::view_of(params, listed));
    }
    for names in paths(dir)
        .into_iter()
        .filter(|names| !is_dir(lookup(dir, names)))
    {
        let at = path(&names);
        let listed = tree.list(&at, None, 1);
        assert!(matches!(listed, Err(Error::NotADirectory { path }) if path == at));
        let subtree = tree.subtree(&at);
        assert!(matches!(subtree, Err(Error::NotADirectory { path }) if path == at));
    }
    for names in probes.iter().filter(|names| lookup(dir, names).is_none()) {
        let at = path(names);
        let listed = tree.list(&at, None, 1);
        assert!(matches!(listed, Err(Error::NotFound { path }) if path == at));
    }
}

/// The next bit of a stream seeded by the test case.
fn coin(seed: &mut u64) -> bool {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *seed >> 63 == 0
}

/// Other ways to make the tree of a model than [`Host::tree`]. Law 6 gives
/// them all one root.
impl Host {
    fn empty(&self) -> Tree {
        Tree::empty(self.cas.clone(), self.profile()).unwrap()
    }

    /// `Tree::build` from the same entries in another order.
    fn shuffled(&self, dir: &Dir, seed: u64) -> Tree {
        let entries = leaves(dir).into_iter();
        let mut entries: Vec<_> = entries
            .map(|(names, node)| (path(&names), self.entry(node)))
            .collect();
        shuffle(&mut entries, seed);
        Tree::build(self.cas.clone(), self.profile(), entries).unwrap()
    }

    /// One edit at a time from the empty tree, in any order.
    fn grown(&self, dir: &Dir, seed: u64) -> Tree {
        let mut all = leaves(dir);
        shuffle(&mut all, seed);
        all.into_iter().fold(self.empty(), |tree, (names, node)| {
            let at = path(&names);
            let next = match node {
                Node::File { executable, bytes } => tree.write(&at, bytes, *executable),
                Node::Dir(_) => tree.make_directory(&at),
                node => tree.insert(&at, self.entry(node)),
            };
            next.unwrap()
        })
    }

    /// `Tree::build` with some directories built on their own first, and
    /// listed as one entry each.
    fn grafted(&self, dir: &Dir, mut seed: u64) -> Tree {
        fn list(host: &Host, dir: &Dir, prefix: &[Name], seed: &mut u64) -> Vec<(Path, Entry)> {
            let mut entries = Vec::new();
            for (name, node) in dir {
                let names = [prefix, std::slice::from_ref(name)].concat();
                match node {
                    Node::Dir(below) if !below.is_empty() && coin(seed) => {
                        entries.extend(list(host, below, &names, seed));
                    }
                    node => entries.push((path(&names), host.entry(node))),
                }
            }
            entries
        }
        let entries = list(self, dir, &[], &mut seed);
        Tree::build(self.cas.clone(), self.profile(), entries).unwrap()
    }

    /// The tree of another model, edited at once with the changes that
    /// SPEC 8.3 lists.
    fn edited(&self, tree: &Tree, from: &Dir, to: &Dir) -> Tree {
        let edits = changes(from, to).into_iter();
        let edits: Vec<_> = edits
            .map(|(names, edit)| (path(&names), edit.map(|node| self.entry(&node))))
            .collect();
        tree.edit(edits).unwrap()
    }

    /// The tree of another model, edited a path at a time: what changes
    /// goes first, then every file, link and empty directory is set.
    fn reworked(&self, tree: &Tree, from: &Dir, to: &Dir, seed: u64) -> Tree {
        let mut gone: Vec<Names> = changes(from, to).into_iter().map(|edit| edit.0).collect();
        shuffle(&mut gone, seed);
        let cleared = gone.into_iter().fold(tree.clone(), |tree, names| {
            tree.remove(&path(&names)).unwrap()
        });
        let mut all = leaves(to);
        shuffle(&mut all, !seed);
        all.into_iter().fold(cleared, |tree, (names, node)| {
            tree.insert(&path(&names), self.entry(node)).unwrap()
        })
    }

    /// `tree`, which holds `dir`, with `node` at `names`, as [`put`] sets
    /// it. A file or a link on the way stops the edit, which is tried, and
    /// has to go first.
    fn put(&self, tree: &Tree, dir: &Dir, names: &[Name], node: &Node) -> Tree {
        let (at, entry) = (path(names), self.entry(node));
        let mut tree = tree.clone();
        if let Some(blocker) = blocker(dir, names) {
            let blocker = path(&blocker);
            let stopped = tree.insert(&at, entry.clone());
            let refused =
                matches!(&stopped, Err(Error::NotADirectory { path }) if *path == blocker);
            assert!(refused, "{stopped:?}");
            tree = tree.remove(&blocker).unwrap();
        }
        let set = match node {
            Node::File { executable, bytes } => tree.write(&at, bytes, *executable),
            Node::Dir(dir) if dir.is_empty() => tree.make_directory(&at),
            _ => tree.insert(&at, entry),
        };
        set.unwrap()
    }

    /// `tree`, which holds `dir`, after `op`, made with the editing methods
    /// as [`step`] makes it on the model. Edits that the documentation says
    /// fail are tried, and must fail.
    fn step(&self, tree: &Tree, dir: &Dir, op: &Op) -> Tree {
        let below =
            |names: &[Name], name: &Name| path(&[names, std::slice::from_ref(name)].concat());
        match op {
            Op::Put(spot, node) => self.put(tree, dir, &spot.path(dir), node),
            Op::Remove(spot) => {
                let names = spot.path(dir);
                let removed = tree.remove(&path(&names));
                let Some(blocker) = blocker(dir, &names) else {
                    return removed.unwrap();
                };
                let blocker = path(&blocker);
                let refused =
                    matches!(&removed, Err(Error::NotADirectory { path }) if *path == blocker);
                assert!(refused, "{removed:?}");
                tree.clone()
            }
            Op::Move(from, to) => {
                let Some(from) = pick(from, &paths(dir)) else {
                    return tree.clone();
                };
                let to = to.path(dir);
                let moved = tree.rename(&path(&from), &path(&to));
                if under(&to, &from) || under(&from, &to) {
                    assert!(matches!(moved, Err(Error::Conflict { .. })), "{moved:?}");
                    return tree.clone();
                }
                let Some(blocker) = blocker(dir, &to) else {
                    return moved.unwrap();
                };
                let blocker = path(&blocker);
                let refused =
                    matches!(&moved, Err(Error::NotADirectory { path }) if *path == blocker);
                assert!(refused, "{moved:?}");
                tree.clone()
            }
            Op::Chmod(at) => {
                let Some(names) = pick(at, &files(dir)) else {
                    return tree.clone();
                };
                let at = path(&names);
                let Some(Entry::File {
                    executable,
                    content,
                }) = tree.lookup(&at).unwrap()
                else {
                    panic!("{at} is not a file");
                };
                // The content is attached again by its link, with the other
                // bit.
                tree.attach(&at, content.link, !executable).unwrap()
            }
            Op::Swap(at, name, leaf) => {
                let Some(names) = pick(at, &paths(dir)) else {
                    return tree.clone();
                };
                let at = path(&names);
                let old = tree.lookup(&at).unwrap().unwrap();
                if old.is_directory() {
                    return self.put(tree, dir, &names, leaf);
                }
                // Nothing goes under a file or a link. It becomes a
                // directory first.
                let inside = below(&names, name);
                let stopped = tree.insert(&inside, old.clone());
                let refused = matches!(&stopped, Err(Error::NotADirectory { path }) if *path == at);
                assert!(refused, "{stopped:?}");
                let made = tree.make_directory(&at).unwrap();
                made.insert(&inside, old).unwrap()
            }
            Op::Clear(at) => {
                let names = pick(at, &directories(dir)).unwrap();
                let listed = directory(dir, &names);
                // Entry by entry, which keeps the directory; or, for some,
                // with an empty directory in its place.
                if names.is_empty() || listed.len().is_multiple_of(2) {
                    let edits: Vec<_> = listed
                        .keys()
                        .map(|name| (below(&names, name), None))
                        .collect();
                    tree.edit(edits).unwrap()
                } else {
                    tree.make_directory(&path(&names)).unwrap()
                }
            }
            Op::Recreate(at) => {
                let Some(names) = pick(at, &paths(dir)) else {
                    return tree.clone();
                };
                let at = path(&names);
                let entry = tree.lookup(&at).unwrap().unwrap();
                let removed = tree.remove(&at).unwrap();
                assert_ne!(removed.root(), tree.root());
                removed.insert(&at, entry).unwrap()
            }
            Op::Churn(at, step) => {
                let names = pick(at, &directories(dir)).unwrap();
                let edits = churned(directory(dir, &names), *step).into_iter();
                let edits: Vec<_> = edits
                    .map(|(name, node)| (below(&names, &name), Some(self.entry(&node))))
                    .collect();
                tree.edit(edits).unwrap()
            }
        }
    }

    /// A delta of `basis` built by hand: a change map of `changes`, which
    /// come in key order, and a declared `result`.
    fn delta(&self, basis: &Tree, changes: Vec<(Vec<u8>, Value)>, result: Cid<Bdasl>) -> Delta {
        let changes = changes.into_iter();
        let changes = changes.map(|(key, value)| (Bytes::from(key), value));
        let map = Map::build(self.cas.clone(), changes).unwrap();
        Delta {
            profile: self.profile(),
            basis: basis.root(),
            result,
            changes: map.root(),
        }
    }
}

/// The entries of a change map with `edits`, which come in path order: a
/// key for each path, and an entry written from the specification. What
/// the entries link to is stored with the crate, so that the tree a replay
/// makes can be read.
fn encoded<'a>(
    host: &Host,
    edits: impl IntoIterator<Item = (&'a Names, &'a Option<Node>)>,
) -> Vec<(Vec<u8>, Value)> {
    let mut spec = Spec::new(host.params);
    let mut entry = |node: &Node| {
        let entry = spec.entry(node);
        assert_eq!(host.entry(node), entry);
        entry
    };
    let edits = edits.into_iter();
    edits
        .map(|(names, edit)| {
            let entry = edit.as_ref().map(&mut entry);
            (key(names), edit_value(entry.as_ref()))
        })
        .collect()
}

/// A change to a canonical change map. It leaves the map canonical for
/// another result, or breaks rules of SPEC 8.4.
#[derive(Clone, Debug)]
enum Mutation {
    /// Leave an edit out.
    Drop(Index),
    /// Remove a path.
    Remove(Spot),
    /// Set a file, a link or an empty directory.
    Set(Spot, Node),
    /// Set a path to what the basis has there already.
    Keep(Index),
    /// Set a directory as the result has it, in place of the edits under
    /// it.
    Collapse(Index),
    /// Set the entries of an added directory one by one, with the directory
    /// or in its place.
    Expand(Index, bool),
}

fn mutate(edits: &mut Changes, basis: &Dir, result: &Dir, mutation: &Mutation) {
    let listed: Vec<Names> = edits.keys().cloned().collect();
    match mutation {
        Mutation::Drop(at) => {
            pick(at, &listed).and_then(|at| edits.remove(&at));
        }
        Mutation::Remove(spot) => {
            edits.insert(spot.path(basis), None);
        }
        Mutation::Set(spot, node) => {
            edits.insert(spot.path(basis), Some(node.clone()));
        }
        Mutation::Keep(at) => {
            if let Some(at) = pick(at, &paths(basis)) {
                let node = lookup(basis, &at).cloned();
                edits.insert(at, node);
            }
        }
        Mutation::Collapse(at) => {
            let Some(at) = pick(at, &listed) else { return };
            let parent = &at[..at.len() - 1];
            if let Some(node) = lookup(result, parent) {
                edits.retain(|path, _| !under(path, parent));
                edits.insert(parent.to_vec(), Some(node.clone()));
            }
        }
        Mutation::Expand(at, keep) => {
            let Some(at) = pick(at, &listed) else { return };
            let Some(Some(Node::Dir(dir))) = edits.get(&at).cloned() else {
                return;
            };
            if !keep {
                edits.remove(&at);
            }
            for (name, node) in dir {
                edits.insert([&at[..], &[name]].concat(), Some(node));
            }
        }
    }
}

fn mutation() -> impl Strategy<Value = Mutation> {
    let index = any::<Index>;
    prop_oneof![
        2 => index().prop_map(Mutation::Drop),
        3 => arb::spot().prop_map(Mutation::Remove),
        4 => (arb::spot(), arb::leaf()).prop_map(|(at, node)| Mutation::Set(at, node)),
        1 => index().prop_map(Mutation::Keep),
        1 => index().prop_map(Mutation::Collapse),
        1 => (index(), any::<bool>()).prop_map(|(at, keep)| Mutation::Expand(at, keep)),
    ]
}

fn file(byte: u8, len: usize) -> Node {
    Node::File {
        executable: false,
        bytes: vec![byte; len],
    }
}

/// A directory with one entry of each kind, for the cases of [`broken`].
/// The file has an index under [`SMALL`].
fn fixture() -> Dir {
    let sub = Dir::from([(b"leaf".to_vec(), file(b'l', 3))]);
    let dir = Dir::from([
        (b"file".to_vec(), file(b'd', 17)),
        (b"sub".to_vec(), Node::Dir(sub)),
    ]);
    let executable = Node::File {
        executable: true,
        bytes: (0..40).collect(),
    };
    Dir::from([
        (b"dir".to_vec(), Node::Dir(dir)),
        (b"empty".to_vec(), empty()),
        (b"file".to_vec(), executable),
        (b"link".to_vec(), Node::Symlink(b"dir/file".to_vec())),
    ])
}

/// Edits of a tree that has [`fixture`] at `spot`, which SPEC 8.4 rejects:
/// each case with the path of the one edit at fault, and the rules that
/// edit breaks. No other edit of a case breaks a rule.
fn broken(spot: &[Name]) -> Vec<(Vec<Change>, Names, Vec<Invalid>)> {
    use Invalid::*;
    let fixture = fixture();
    let split = |rest: &str| -> Names {
        rest.split('/')
            .map(|name| name.as_bytes().to_vec())
            .collect()
    };
    let at = |rest: &str| [spot, &split(rest)].concat();
    let had = |rest: &str| lookup(&fixture, &split(rest)).cloned();
    let new = || Some(file(b'n', 1));
    let full = Some(Node::Dir(Dir::from([(b"x".to_vec(), file(b'x', 2))])));
    let case = |edits: &[(&str, Option<Node>)], reasons: &[Invalid]| {
        let edits: Vec<Change> = edits
            .iter()
            .map(|(rest, edit)| (at(rest), edit.clone()))
            .collect();
        let fault = edits.last().unwrap().0.clone();
        (edits, fault, reasons.to_vec())
    };
    vec![
        // An edit that sets what the basis has.
        case(&[("file", had("file"))], &[SetEqual]),
        case(&[("link", had("link"))], &[SetEqual]),
        case(&[("dir/sub/leaf", had("dir/sub/leaf"))], &[SetEqual]),
        case(
            &[("dir", had("dir"))],
            &[SetEqual, SetDirectoryOverDirectory],
        ),
        case(
            &[("empty", had("empty"))],
            &[SetEqual, SetDirectoryOverDirectory],
        ),
        // A removal of what the basis lacks.
        case(&[("absent", None)], &[RemoveAbsent]),
        case(&[("empty/absent", None)], &[RemoveAbsent]),
        // A directory over a directory, where the changes under it should
        // be listed.
        case(&[("dir", Some(empty()))], &[SetDirectoryOverDirectory]),
        case(&[("dir", full.clone())], &[SetDirectoryOverDirectory]),
        case(&[("empty", full.clone())], &[SetDirectoryOverDirectory]),
        case(&[("dir/sub", Some(empty()))], &[SetDirectoryOverDirectory]),
        // An edit below a removed or replaced entry. Each is fine alone.
        case(&[("dir", None), ("dir/file", None)], &[EditBelowEdit]),
        case(&[("dir", new()), ("dir/new", new())], &[EditBelowEdit]),
        case(&[("dir", None), ("dir/sub/leaf", new())], &[EditBelowEdit]),
        case(
            &[("dir/sub", new()), ("dir/sub/leaf", None)],
            &[EditBelowEdit],
        ),
        // An edit whose parent the basis lacks.
        case(&[("absent/x", new())], &[MissingParent]),
        case(&[("empty/x/y", new())], &[MissingParent]),
        case(&[("dir/sub/x/y/z", Some(empty()))], &[MissingParent]),
        // An edit whose parent is a file or a link.
        case(&[("file/x", new())], &[ParentNotDirectory]),
        case(&[("link/x", Some(empty()))], &[ParentNotDirectory]),
        case(&[("dir/file/x", new())], &[ParentNotDirectory]),
        // Edits that break two rules, and are rejected for either.
        case(&[("absent/x", None)], &[MissingParent, RemoveAbsent]),
        case(&[("file/x", None)], &[ParentNotDirectory, RemoveAbsent]),
        case(&[("file/x/y", new())], &[ParentNotDirectory, MissingParent]),
        case(
            &[("new", full), ("new/x", new())],
            &[EditBelowEdit, MissingParent],
        ),
    ]
}

/// Keys that are not the key of a path below the root (SPEC 3 and 8.2). No
/// generated name starts with `q`, so none of them extends another key.
fn bad_keys() -> Vec<Vec<u8>> {
    let long = [b'q'; MAX_NAME + 1];
    vec![
        // The root path, whose key is reserved.
        b"".to_vec(),
        // An empty name: first, last, or in the middle.
        b"\0q".to_vec(),
        b"q\0".to_vec(),
        b"q\0\0x".to_vec(),
        b"\0".to_vec(),
        // `.` and `..`.
        b".".to_vec(),
        b"..".to_vec(),
        b"q\0.".to_vec(),
        b"q\0..\0x".to_vec(),
        // A name with `/`.
        b"q/x".to_vec(),
        b"q\0/".to_vec(),
        // A name of 256 bytes.
        long.to_vec(),
        [b"q\0", &long[..]].concat(),
    ]
}

/// Values that are neither `null` nor an entry of the profile (SPEC 5.1
/// and 8.2).
fn bad_values(params: Params) -> Vec<Value> {
    let chunk = 1i64 << params.chunk_bits;
    let int = Value::Integer;
    let bytes = |bytes: &[u8]| Value::Bytes(Bytes::copy_from_slice(bytes));
    let list = |items: &[Value]| Value::List(items.to_vec());
    let raw = Value::Link(Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"raw"));
    let record = Value::Link(Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"record"));
    let sha = |codec| Value::Link(Cid::<Bdasl>::of(codec, HashFn::Sha256, b"sha"));
    vec![
        // Not a list.
        Value::Bool(false),
        int(0),
        bytes(b"x"),
        Value::String("x".to_owned()),
        Value::Map(BTreeMap::new()),
        raw.clone(),
        // Not a kind, or no kind.
        list(&[]),
        list(&[int(4), record.clone()]),
        list(&[int(-1), raw.clone(), int(1)]),
        list(&[Value::Null]),
        list(&[Value::String("0".to_owned()), raw.clone(), int(1)]),
        // Items missing, or too many.
        list(&[int(0)]),
        list(&[int(0), raw.clone()]),
        list(&[int(1), raw.clone(), int(1), int(1)]),
        list(&[int(2)]),
        list(&[int(2), bytes(b"t"), bytes(b"t")]),
        list(&[int(3)]),
        list(&[int(3), record.clone(), int(0)]),
        // Items of another type.
        list(&[int(0), bytes(b"link"), int(1)]),
        list(&[int(0), raw.clone(), raw.clone()]),
        list(&[int(2), Value::String("t".to_owned())]),
        list(&[int(3), bytes(b"link")]),
        // A link of the wrong kind: a record for a file that fits in a
        // chunk, a raw block for a longer one or for a directory, and
        // other hashes.
        list(&[int(0), record.clone(), int(chunk)]),
        list(&[int(1), record.clone(), int(0)]),
        list(&[int(0), raw.clone(), int(chunk + 1)]),
        list(&[int(3), raw.clone()]),
        list(&[int(0), sha(Codec::Raw), int(1)]),
        list(&[int(0), sha(Codec::Drisl), int(chunk + 1)]),
        list(&[int(3), sha(Codec::Drisl)]),
        // An empty file that links to another raw block than the empty one
        // (SPEC 4.3 and 5.1): no block need be read to know it is wrong.
        list(&[int(0), raw.clone(), int(0)]),
        list(&[int(1), raw.clone(), int(0)]),
        // A size below zero.
        list(&[int(0), raw.clone(), int(-1)]),
        // A target that is empty, too long, or holds a zero byte.
        list(&[int(2), bytes(b"")]),
        list(&[int(2), bytes(&[b't'; MAX_TARGET + 1])]),
        list(&[int(2), bytes(b"a\0b")]),
    ]
}

/// The edits of a delta, as they are read back.
fn edits(host: &Host, delta: &Delta) -> Vec<(Path, Edit)> {
    let edits = delta.edits(host.cas.clone()).unwrap();
    edits.map(Result::unwrap).collect()
}

/// The root of the empty map: the empty directory, and the changes of a
/// tree to itself (SPEC 5.2 and 8.3).
fn empty_map() -> Cid<Bdasl> {
    Spec::new(SMALL).map([])
}

proptest! {
    #![proptest_config(config(64))]

    /// Refinement (SPEC 6 and 7): a tree built from a model reads as the
    /// model, and so does the tree that another writer stored.
    #[test]
    fn reads_refine_the_path_view(
        dir in arb::tree(),
        params in arb::params(),
        probes in prop::collection::vec(arb::path(), 0..6),
        limit in 3..12usize,
    ) {
        let host = Host::new(params);
        let tree = host.tree(&dir);
        check_reads(&host, &tree, &dir, &probes, limit);

        // A tree written from the specification alone, on its own store.
        let (other, mut spec) = (Host::new(params), Spec::new(params));
        let root = spec.root(&dir);
        spec.stock(&*other.cas);
        prop_assert_eq!(root, tree.root());
        check_reads(&other, &other.open(root), &dir, &probes, limit);
    }

    /// Canonicity (law 6, SPEC 5.2 and 6): the root is the one the
    /// specification gives the path view, however the tree is made: built
    /// from entries in any order, with directories listed whole, grown one
    /// edit at a time, made from another tree by edits, or replayed from a
    /// delta. Trees with other path views have other roots.
    #[test]
    fn the_root_depends_only_on_the_path_view(
        (other, dir) in arb::pair(),
        params in arb::params(),
        seed in any::<u64>(),
    ) {
        let host = Host::new(params);
        let (want, tree) = (Spec::root_of(params, &dir), host.tree(&dir));
        prop_assert_eq!(tree.root(), want);
        prop_assert_eq!(host.shuffled(&dir, seed).root(), want);
        prop_assert_eq!(host.grafted(&dir, seed).root(), want);
        prop_assert_eq!(host.grown(&dir, seed).root(), want);

        let start = host.tree(&other);
        prop_assert_eq!(start.root() == want, other == dir);
        prop_assert_eq!(host.edited(&start, &other, &dir).root(), want);
        prop_assert_eq!(host.reworked(&start, &other, &dir, seed).root(), want);
        let (_, delta) = diff(&start, &tree).unwrap();
        prop_assert_eq!(apply(&start, &delta).unwrap().root(), want);
    }

    /// Canonicity (law 6) along a history of edits: after each, the root is
    /// the one the specification gives the edited model. Edits that must
    /// fail do, and change nothing (property 7).
    #[test]
    fn edits_keep_the_root_canonical(
        start in arb::tree(),
        ops in arb::ops(1..10),
        params in arb::params(),
    ) {
        let host = Host::new(params);
        let (mut tree, mut dir) = (host.tree(&start), start.clone());
        for op in &ops {
            let next = host.step(&tree, &dir, op);
            step(&mut dir, op);
            prop_assert_eq!(next.root(), Spec::root_of(params, &dir), "after {:?}", op);
            tree = next;
        }
        host.intact(&tree, &dir);
        // The tree before the edits is a value: it is still there.
        host.intact(&host.open(Spec::root_of(params, &start)), &start);
    }

    /// Replay (law 1, SPEC 8.1 to 8.4): `apply(T, diff(T, U)) = U`, and the
    /// delta is the one the specification prescribes: the edits that
    /// `changes(T, U)` emits, in that order, in the change map and under the
    /// record CID that an independent writer gives them.
    #[test]
    fn replay_gives_the_result((basis, result) in arb::pair(), params in arb::params()) {
        let host = Host::new(params);
        let (t, u) = (host.tree(&basis), host.tree(&result));
        let (cid, delta) = diff(&t, &u).unwrap();

        // The model's canonical changes turn the basis into the result,
        // and break none of the rules of SPEC 8.4.
        let want = changes(&basis, &result);
        prop_assert_eq!(&patched(&basis, want.iter().map(|(path, edit)| (path, edit))), &result);
        let by_path: Changes = want.iter().cloned().collect();
        prop_assert_eq!(by_path.len(), want.len());
        prop_assert_eq!(violations(&basis, &by_path), []);

        // The edits read back are those, in that order.
        let mut spec = Spec::new(params);
        let listed: Vec<(Path, Edit)> = want
            .iter()
            .map(|(names, edit)| match edit {
                Some(node) => (path(names), Edit::Set(spec.entry(node))),
                None => (path(names), Edit::Remove),
            })
            .collect();
        prop_assert_eq!(edits(&host, &delta), listed);

        // The record and its CID are those of an independent writer.
        prop_assert_eq!(spec.delta(&basis, &result), (cid, delta));
        prop_assert_eq!(delta.cid(), cid);
        prop_assert_eq!(Delta::decode(&delta.encode()).unwrap(), delta);
        prop_assert_eq!(Delta::load(&*host.cas, cid).unwrap(), delta);
        prop_assert_eq!(t.diff(&u).unwrap(), (cid, delta));

        // Law 1.
        let replayed = apply(&t, &delta).unwrap();
        prop_assert_eq!(replayed.root(), u.root());
        prop_assert_eq!(t.apply(&delta).unwrap().root(), u.root());
        host.intact(&replayed, &result);
        host.intact(&t, &basis);

        // The delta does not depend on where the trees are kept: `diff`
        // reads each tree from its own store.
        let elsewhere = Host::new(params);
        prop_assert_eq!(diff(&t, &elsewhere.tree(&result)).unwrap(), (cid, delta));
    }

    /// Identity (law 2) and revert (law 4): a tree changes to itself by the
    /// empty change map, which all such deltas share; a delta is empty only
    /// then; and `apply(P, diff(P, O)) = O`.
    #[test]
    fn identity_and_revert((origin, previous) in arb::pair(), params in arb::params()) {
        let host = Host::new(params);
        let (o, p) = (host.tree(&origin), host.tree(&previous));
        for tree in [&o, &p] {
            let (_, delta) = diff(tree, tree).unwrap();
            prop_assert!(delta.is_empty());
            prop_assert_eq!(delta.changes, empty_map());
            prop_assert_eq!((delta.basis, delta.result), (tree.root(), tree.root()));
            prop_assert_eq!(edits(&host, &delta), []);
            prop_assert_eq!(apply(tree, &delta).unwrap().root(), tree.root());
        }

        // SPEC 6: equal roots exactly for equal path views. SPEC 8.3: no
        // changes exactly then.
        let (_, forth) = diff(&o, &p).unwrap();
        prop_assert_eq!(o.root() == p.root(), origin == previous);
        prop_assert_eq!(forth.is_empty(), origin == previous);
        prop_assert_eq!(edits(&host, &forth).is_empty(), origin == previous);

        // Law 4: back to the origin, from which nothing has changed then.
        let (_, back) = diff(&p, &o).unwrap();
        let reverted = apply(&p, &back).unwrap();
        prop_assert_eq!(reverted.root(), o.root());
        prop_assert!(diff(&o, &reverted).unwrap().1.is_empty());
        host.intact(&reverted, &origin);

        // The same by edits: the origin built again from the previous tree
        // is the origin.
        let rebuilt = host.edited(&p, &previous, &origin);
        prop_assert_eq!(rebuilt.root(), o.root());
        prop_assert_eq!(diff(&o, &rebuilt).unwrap().1.changes, empty_map());
    }

    /// Successive snapshots (law 3) and composition (law 5, SPEC 8.5): two
    /// deltas in turn give what the direct delta gives, and they compose to
    /// that delta, the same record.
    #[test]
    fn snapshots_compose(
        (origin, previous, current) in arb::triple(),
        params in arb::params(),
    ) {
        let host = Host::new(params);
        let cas = || host.cas.clone();
        let (o, p, q) = (host.tree(&origin), host.tree(&previous), host.tree(&current));
        let (op, pq, oq) = (diff(&o, &p).unwrap(), diff(&p, &q).unwrap(), diff(&o, &q).unwrap());

        // Law 3.
        let stepwise = apply(&apply(&o, &op.1).unwrap(), &pq.1).unwrap();
        let direct = apply(&o, &oq.1).unwrap();
        prop_assert_eq!(stepwise.root(), direct.root());
        prop_assert_eq!(direct.root(), q.root());

        // Law 5: the same record, which an independent writer gives too.
        let composed = compose(cas(), &op.1, &pq.1).unwrap();
        prop_assert_eq!(composed, oq);
        prop_assert_eq!(composed, Spec::new(params).delta(&origin, &current));
        prop_assert_eq!(apply(&o, &composed.1).unwrap().root(), q.root());

        // The delta of a tree to itself is a unit on both sides, and a
        // delta composes with the one back to it.
        let (oo, pp, po) = (diff(&o, &o).unwrap(), diff(&p, &p).unwrap(), diff(&p, &o).unwrap());
        prop_assert_eq!(compose(cas(), &oo.1, &op.1).unwrap(), op);
        prop_assert_eq!(compose(cas(), &op.1, &pp.1).unwrap(), op);
        prop_assert_eq!(compose(cas(), &op.1, &po.1).unwrap(), oo);
        prop_assert_eq!(compose(cas(), &po.1, &op.1).unwrap(), pp);

        // Composition is associative: here, all the way round.
        let qo = diff(&q, &o).unwrap();
        let left = compose(cas(), &composed.1, &qo.1).unwrap();
        let right = compose(cas(), &op.1, &compose(cas(), &pq.1, &qo.1).unwrap().1).unwrap();
        prop_assert_eq!(left, right);
        prop_assert_eq!(left, oo);

        // SPEC 8.5: deltas compose only when the second starts where the
        // first ends, in one profile.
        if o.root() != p.root() {
            let apart = compose(cas(), &op.1, &op.1);
            let refused = matches!(
                apart,
                Err(Error::BasisMismatch { expected, found }) if (expected, found) == (p.root(), o.root())
            );
            prop_assert!(refused, "{:?}", apart);
        }
        let other = if params == SMALL { CANDIDATE } else { SMALL };
        let foreign = Delta { profile: other.profile(), ..pq.1 };
        let mixed = compose(cas(), &op.1, &foreign);
        let refused = matches!(
            mixed,
            Err(Error::ProfileMismatch { expected, found })
                if (expected, found) == (params.profile(), other.profile())
        );
        prop_assert!(refused, "{:?}", mixed);
    }
}

/// Names that no generator makes, for what a property adds to a tree.
const FRESH: &[&[u8]] = &[b"m", b"a\x02", b"\x02", b"\xfe"];

fn fresh() -> impl Strategy<Value = Names> {
    prop::collection::vec(select(FRESH).prop_map(<[u8]>::to_vec), 1..3)
}

/// Another profile than `params`.
fn other_than(params: Params) -> Params {
    if params == SMALL { CANDIDATE } else { SMALL }
}

proptest! {
    #![proptest_config(config(48))]

    /// Strictness (SPEC 8.4): a change map with one edit that breaks a
    /// rule, among edits that are canonical, is rejected for that rule at
    /// that edit, and the basis is as before (property 7). The declared
    /// result is the tree that the edits would make if they were taken as
    /// they come, so only the rule is at stake.
    #[test]
    fn apply_rejects_each_broken_rule(
        (mut basis, mut result) in arb::pair(),
        spot in fresh(),
        params in arb::params(),
    ) {
        put(&mut basis, &spot, Node::Dir(fixture()));
        put(&mut result, &spot, Node::Dir(fixture()));
        let host = Host::new(params);
        let tree = host.tree(&basis);
        let canonical: Changes = changes(&basis, &result).into_iter().collect();
        for (extra, fault, reasons) in broken(&spot) {
            let mut edits = canonical.clone();
            edits.extend(extra);
            // The model finds these faults, and no other.
            let found = violations(&basis, &edits);
            prop_assert!(found.iter().all(|(at, reason)| *at == fault && reasons.contains(reason)));
            prop_assert!(reasons.iter().all(|reason| found.contains(&(fault.clone(), *reason))));

            let declared = Spec::root_of(params, &patched(&basis, &edits));
            let delta = host.delta(&tree, encoded(&host, &edits), declared);
            let outcome = apply(&tree, &delta);
            let rejected = matches!(
                &outcome,
                Err(Error::InvalidDelta { path: at, reason })
                    if *at == path(&fault) && reasons.contains(reason)
            );
            prop_assert!(rejected, "{:?}, not {:?} at {:?}", outcome, reasons, fault);
        }
        host.intact(&tree, &basis);
    }

    /// Uniqueness (law 7, SPEC 8.4): `apply` accepts a change map built by
    /// hand exactly when the map breaks no rule. Then it makes the tree
    /// that the edits describe, and the map is the one `diff` gives for
    /// that tree, block for block. When it rejects, it is for a rule that
    /// the map breaks, at an edit that breaks it.
    #[test]
    fn apply_accepts_only_canonical_changes(
        (basis, result) in arb::pair(),
        mutations in prop::collection::vec(mutation(), 0..4),
        params in arb::params(),
    ) {
        let host = Host::new(params);
        let tree = host.tree(&basis);
        let mut edits: Changes = changes(&basis, &result).into_iter().collect();
        for mutation in &mutations {
            mutate(&mut edits, &basis, &result, mutation);
        }
        let made = patched(&basis, &edits);
        let delta = host.delta(&tree, encoded(&host, &edits), Spec::root_of(params, &made));
        let faults = violations(&basis, &edits);
        match apply(&tree, &delta) {
            Ok(applied) => {
                prop_assert_eq!(&faults, &[]);
                prop_assert_eq!(applied.root(), delta.result);
                host.intact(&applied, &made);
                prop_assert_eq!(diff(&tree, &applied).unwrap().1, delta);
                prop_assert_eq!(edits.into_iter().collect::<Vec<_>>(), changes(&basis, &made));
            }
            Err(Error::InvalidDelta { path, reason }) => {
                let fault = (names(&path), reason);
                prop_assert!(faults.contains(&fault), "{:?} is not among {:?}", fault, faults);
            }
            Err(other) => prop_assert!(false, "{:?}, with faults {:?}", other, faults),
        }
        host.intact(&tree, &basis);
    }

    /// SPEC 8.4, the first rule: a key that is not the key of a path below
    /// the root, or a value that is neither `null` nor an entry, is
    /// rejected as malformed, among edits that are canonical. The basis is
    /// as before (property 7).
    #[test]
    fn apply_rejects_malformed_changes(
        (basis, result) in arb::pair(),
        params in arb::params(),
    ) {
        let host = Host::new(params);
        let (tree, declared) = (host.tree(&basis), Spec::root_of(params, &result));
        let canonical = changes(&basis, &result);
        let canonical = encoded(&host, canonical.iter().map(|(path, edit)| (path, edit)));
        let canonical: BTreeMap<Vec<u8>, Value> = canonical.into_iter().collect();
        let entry = value(&host.entry(&file(b'q', 1)));
        let keys = bad_keys().into_iter().enumerate().map(|(i, key)| match i % 2 {
            0 => (key, Value::Null),
            _ => (key, entry.clone()),
        });
        let values = bad_values(params).into_iter().map(|value| (b"q".to_vec(), value));
        for (key, value) in keys.chain(values) {
            let mut changes = canonical.clone();
            changes.insert(key.clone(), value.clone());
            let delta = host.delta(&tree, changes.into_iter().collect(), declared);
            let outcome = apply(&tree, &delta);
            let rejected = matches!(
                &outcome,
                Err(Error::MalformedChange { changes, key: at, .. })
                    if *changes == delta.changes && at[..] == key[..]
            );
            prop_assert!(rejected, "{:?} for {:?}: {:?}", outcome, key, value);
            // Its edits cannot be listed either.
            let listed: Result<Vec<_>, Error> = delta.edits(host.cas.clone()).unwrap().collect();
            prop_assert!(matches!(listed, Err(Error::MalformedChange { .. })), "{:?}", listed);
        }
        host.intact(&tree, &basis);
    }

    /// SPEC 8.4, steps 1 and 3: the profile and the basis are checked
    /// before the change map is read, and the root that the replay built
    /// against the declared result. The basis is as before (property 7).
    #[test]
    fn apply_checks_the_profile_the_basis_and_the_result(
        (basis, result) in arb::pair(),
        other in arb::tree(),
        params in arb::params(),
    ) {
        let host = Host::new(params);
        let (t, u, v) = (host.tree(&basis), host.tree(&result), host.tree(&other));
        let (_, delta) = diff(&t, &u).unwrap();
        let unstored = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"not stored");
        prop_assert!(!host.has(unstored));

        // Another basis: also when the change map is not there to read.
        if v.root() != t.root() {
            for delta in [delta, Delta { changes: unstored, ..delta }] {
                let outcome = apply(&v, &delta);
                let rejected = matches!(
                    outcome,
                    Err(Error::BasisMismatch { expected, found })
                        if (expected, found) == (v.root(), t.root())
                );
                prop_assert!(rejected, "{:?}", outcome);
            }
        }

        // Another profile: of the tree, or of the delta.
        let (ours, theirs) = (params.profile(), other_than(params).profile());
        let foreign = Tree::open(host.cas.clone(), theirs, t.root());
        let cases = [
            (&foreign, delta, theirs, ours),
            (&foreign, Delta { changes: unstored, ..delta }, theirs, ours),
            (&t, Delta { profile: theirs, ..delta }, ours, theirs),
            (&t, Delta { profile: theirs, changes: unstored, ..delta }, ours, theirs),
        ];
        for (tree, delta, of_tree, of_delta) in cases {
            let outcome = apply(tree, &delta);
            let rejected = matches!(
                outcome,
                Err(Error::ProfileMismatch { expected, found })
                    if (expected, found) == (of_tree, of_delta)
            );
            prop_assert!(rejected, "{:?}", outcome);
        }
        let mixed = diff(&foreign, &u);
        prop_assert!(matches!(mixed, Err(Error::ProfileMismatch { .. })), "{:?}", mixed);

        // Another result than the replay builds.
        for declared in [t.root(), v.root(), unstored] {
            let outcome = apply(&t, &Delta { result: declared, ..delta });
            if declared == u.root() {
                prop_assert_eq!(outcome.unwrap().root(), u.root());
                continue;
            }
            let rejected = matches!(
                outcome,
                Err(Error::ResultMismatch { expected, found })
                    if (expected, found) == (declared, u.root())
            );
            prop_assert!(rejected, "{:?}", outcome);
        }
        // No changes, where the delta declares some.
        if t.root() != u.root() {
            let outcome = apply(&t, &Delta { changes: empty_map(), ..delta });
            let rejected = matches!(
                outcome,
                Err(Error::ResultMismatch { expected, found })
                    if (expected, found) == (u.root(), t.root())
            );
            prop_assert!(rejected, "{:?}", outcome);
        }

        // A change map that is not there is reported as the missing block.
        let outcome = apply(&t, &Delta { changes: unstored, ..delta });
        prop_assert_eq!(outcome.unwrap_err().missing_block(), Some(unstored));
        host.intact(&t, &basis);
    }
}

/// A change to a batch of edits, for which `Tree::edit` must refuse the
/// batch.
#[derive(Clone, Debug)]
enum Flaw {
    /// A second edit of a path.
    Twice(Index, Option<Node>),
    /// An edit under the path of another.
    Below(Index, Name, Option<Node>),
    /// An edit of the root path.
    Root(Option<Node>),
    /// An entry that cannot be written.
    Unwritable(Spot, Index),
}

fn flaw() -> impl Strategy<Value = Flaw> {
    let (index, edit) = (any::<Index>, || prop::option::of(arb::leaf()));
    prop_oneof![
        (index(), edit()).prop_map(|(at, edit)| Flaw::Twice(at, edit)),
        (index(), arb::name(), edit()).prop_map(|(at, name, edit)| Flaw::Below(at, name, edit)),
        edit().prop_map(Flaw::Root),
        (arb::spot(), index()).prop_map(|(at, which)| Flaw::Unwritable(at, which)),
    ]
}

/// Entries that `Entry::check` refuses under `params` (SPEC 5.1).
///
/// A content link under another hash function is not among them: it is not
/// a [`FileLink`] at all, see [`foreign_links_are_not_content_links`].
fn unwritable(params: Params) -> Vec<Entry> {
    let chunk = 1u64 << params.chunk_bits;
    let raw = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"raw");
    let flat = FileLink::Flat(flat_cid(b"raw"));
    let record = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"record");
    let manifest = FileLink::Manifest(ManifestCid::new(record).unwrap());
    let sha = |codec| Cid::<Bdasl>::of(codec, HashFn::Sha256, b"sha");
    let content = |link, size| Content { link, size };
    vec![
        Entry::symlink(Bytes::new()),
        Entry::symlink(vec![b't'; MAX_TARGET + 1]),
        Entry::symlink(&b"a\0b"[..]),
        // A manifest for a file that fits in a chunk, and a flat CID for a
        // longer one.
        Entry::file(content(manifest, chunk)),
        Entry::executable(content(flat, chunk + 1)),
        Entry::file(content(flat, 1 << 63)),
        Entry::file(content(manifest, 1 << 63)),
        // An empty file that links to anything but the empty block.
        Entry::file(content(flat, 0)),
        Entry::executable(content(manifest, 0)),
        Entry::directory(raw),
        Entry::directory(sha(Codec::Drisl)),
    ]
}

/// Why `Tree::edit` refuses a batch.
#[derive(Debug, PartialEq)]
enum Refusal {
    Conflict,
    NotADirectory(Names),
    Entry,
}

/// What the documentation of `Tree::edit` says a batch makes of a tree
/// that holds `dir`: the edited tree, or every reason to refuse the batch.
/// `unwritable` is the path of an entry that cannot be written.
fn batched(dir: &Dir, edits: &[Change], unwritable: Option<&Names>) -> Result<Dir, Vec<Refusal>> {
    let all = || edits.iter().map(|edit| &edit.0).chain(unwritable);
    let mut refusals = Vec::from_iter(unwritable.map(|_| Refusal::Entry));
    for (i, path) in all().enumerate() {
        if path.is_empty() {
            refusals.push(Refusal::Entry);
        }
        let clash = |(j, other): (usize, &Names)| i != j && (other == path || under(path, other));
        if all().enumerate().any(clash) {
            refusals.push(Refusal::Conflict);
        }
        refusals.extend(blocker(dir, path).map(Refusal::NotADirectory));
    }
    match refusals.is_empty() {
        true => Ok(patched(dir, edits.iter().map(|(path, edit)| (path, edit)))),
        false => Err(refusals),
    }
}

/// The digest of a block, whatever its codec: what a store finds it by. Two
/// CIDs with one digest name the same bytes, read two ways (SPEC 4.5).
fn digest(cid: Cid<Bdasl>) -> Blake3 {
    cid.raw_blake3().expect("a BLAKE3 CID")
}

/// A store whose blocks can be listed and lost, and that keeps a record of
/// what was asked of it: an in-memory store as `MemoryCas` is one, finding
/// a block by its digest whatever the codec.
#[derive(Default)]
struct Shelf {
    blocks: Mutex<BTreeMap<Blake3, Bytes>>,
    /// The digests of the blocks that were read or asked for, found or not,
    /// since [`Shelf::reads`] was last called. A presence check is not a
    /// read.
    asked: Mutex<BTreeSet<Blake3>>,
    /// The digests of the blocks that were put, in order, whether the store
    /// had them or not.
    puts: Mutex<Vec<Blake3>>,
}

impl Shelf {
    /// This store as it would be had it never held block `lost`, and had
    /// never been asked anything.
    fn without(&self, lost: Cid<Bdasl>) -> Arc<Shelf> {
        let mut blocks = self.blocks.lock().unwrap().clone();
        blocks.remove(&digest(lost));
        Arc::new(Shelf {
            blocks: Mutex::new(blocks),
            ..Shelf::default()
        })
    }

    /// The digests of the blocks the store holds.
    fn held(&self) -> BTreeSet<Blake3> {
        self.blocks.lock().unwrap().keys().copied().collect()
    }

    /// The digests of the blocks read since the last call.
    fn reads(&self) -> BTreeSet<Blake3> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }

    /// The digests of the blocks put since the store was made, in order.
    fn puts(&self) -> Vec<Blake3> {
        self.puts.lock().unwrap().clone()
    }

    /// How much was stored so far: the number of blocks held, and of puts.
    /// Blocks are never dropped, so nothing was stored between two calls
    /// that give the same answer.
    fn stored(&self) -> (usize, usize) {
        let held = self.blocks.lock().unwrap().len();
        (held, self.puts.lock().unwrap().len())
    }
}

impl Get for Shelf {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        let Some(key) = key.raw_blake3() else {
            return Ok(None);
        };
        self.asked.lock().unwrap().insert(key);
        Ok(self.blocks.lock().unwrap().get(&key).cloned())
    }
}

impl AsyncGet for Shelf {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Shelf {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        let key = Blake3::of(&bytes);
        self.puts.lock().unwrap().push(key);
        self.blocks.lock().unwrap().insert(key, bytes);
        Ok(key.into())
    }
}

impl AsyncPut for Shelf {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Shelf {
    fn has(&self, key: &Cid32) -> Result<bool, CasError> {
        let blocks = self.blocks.lock().unwrap();
        Ok(key
            .raw_blake3()
            .is_some_and(|key| blocks.contains_key(&key)))
    }
}

/// The map of one directory as the specification writes it: its root and
/// its nodes, without what is under it.
fn map_of(params: Params, dir: &Dir) -> (Cid<Bdasl>, Spec) {
    let (mut below, mut spec) = (Spec::new(params), Spec::new(params));
    let entries: Vec<_> = dir
        .iter()
        .map(|(name, node)| (name.clone(), value(&below.entry(node))))
        .collect();
    (spec.map(entries), spec)
}

/// The nodes of the map of one directory, without what is under it.
fn nodes_of(params: Params, dir: &Dir) -> BTreeSet<Cid<Bdasl>> {
    map_of(params, dir).1.nodes
}

/// The number of nodes at each level of the map of one directory, from
/// the root down to the leaves.
fn levels_of(params: Params, dir: &Dir) -> Vec<usize> {
    let (root, map) = map_of(params, dir);
    let below = |node: &Cid<Bdasl>| {
        let links = links_of(*node, &map.blocks[node]).into_iter();
        // A leaf links to what its entries link to, and to no node.
        links.filter(|link| map.nodes.contains(link))
    };
    let (mut nodes, mut levels) = (vec![root], Vec::new());
    while !nodes.is_empty() {
        levels.push(nodes.len());
        nodes = nodes.iter().flat_map(below).collect();
    }
    levels
}

/// The directories visited by `changes(b, r)` in SPEC 8.3: the root blocks
/// and directories that differ at the same path. Below the checked roots,
/// equal directories are skipped, as are ones added, removed or replaced.
#[derive(Default)]
struct Compared {
    /// The nodes of the compared directories of the basis: all that a
    /// replay reads of the basis (SPEC 8.4).
    basis: BTreeSet<Cid<Bdasl>>,
    /// Their roots, without which no directory is looked into or edited.
    roots: BTreeSet<Cid<Bdasl>>,
    /// The nodes of the compared directories of the result: those that a
    /// replay builds.
    result: BTreeSet<Cid<Bdasl>>,
}

impl Compared {
    fn of(params: Params, b: &Dir, r: &Dir) -> Self {
        fn compare(params: Params, b: &Dir, r: &Dir, all: &mut Compared) {
            if b == r {
                return;
            }
            all.basis.extend(nodes_of(params, b));
            all.roots.insert(Spec::root_of(params, b));
            all.result.extend(nodes_of(params, r));
            for (name, node) in b {
                if let (Node::Dir(b), Some(Node::Dir(r))) = (node, r.get(name)) {
                    compare(params, b, r, all);
                }
            }
        }
        let mut all = Compared::default();
        compare(params, b, r, &mut all);
        let basis_root = Spec::root_of(params, b);
        all.basis.insert(basis_root);
        all.roots.insert(basis_root);
        all
    }

    /// The directory nodes that `changes(b, r)` reads, at most.
    fn read(&self) -> BTreeSet<Cid<Bdasl>> {
        &self.basis | &self.result
    }
}

/// The edits that the lazy `changes` of the crate yields from `basis` to
/// `result`, and the error that ended them, if one did. After an error the
/// iterator has nothing more to yield.
fn lazily(basis: &Tree, result: &Tree) -> (Vec<(Path, Edit)>, Option<Error>) {
    let mut edits = match covalence_cas_vfs::changes(basis, result) {
        Ok(edits) => edits,
        Err(error) => return (Vec::new(), Some(error)),
    };
    let mut listed = Vec::new();
    while let Some(edit) = edits.next() {
        match edit {
            Ok(edit) => listed.push(edit),
            Err(error) => {
                assert!(edits.next().is_none(), "an edit after {error:?}");
                return (listed, Some(error));
            }
        }
    }
    (listed, None)
}

/// The total length of some blocks.
fn length<'a>(blocks: impl IntoIterator<Item = &'a Vec<u8>>) -> u64 {
    blocks.into_iter().map(|bytes| bytes.len() as u64).sum()
}

proptest! {
    #![proptest_config(config(48))]

    /// Property 7, for edits: `Tree::edit` takes a batch as a whole or
    /// refuses it as a whole, for a reason its documentation gives: two
    /// edits of one path or one under another, a file or a link on the way
    /// to a path, the root path, or an entry that cannot be written. The
    /// tree is as before either way.
    #[test]
    fn edits_apply_together_or_not_at_all(
        dir in arb::tree(),
        edits in prop::collection::vec((arb::spot(), prop::option::weighted(0.7, arb::leaf())), 0..6),
        flaw in prop::option::weighted(0.4, flaw()),
        params in arb::params(),
        seed in any::<u64>(),
    ) {
        let host = Host::new(params);
        let tree = host.tree(&dir);
        let mut batch: Vec<Change> = edits
            .iter()
            .map(|(spot, edit)| (spot.path(&dir), edit.clone()))
            .collect();
        let listed: Vec<Names> = batch.iter().map(|edit| edit.0.clone()).collect();
        let mut bad = None;
        match &flaw {
            Some(Flaw::Twice(at, edit)) => batch.extend(pick(at, &listed).map(|at| (at, edit.clone()))),
            Some(Flaw::Below(at, name, edit)) => batch.extend(
                pick(at, &listed).map(|at| ([&at[..], std::slice::from_ref(name)].concat(), edit.clone())),
            ),
            Some(Flaw::Root(edit)) => batch.push((Names::new(), edit.clone())),
            Some(Flaw::Unwritable(spot, which)) => {
                bad = Some((spot.path(&dir), which.get(&unwritable(params)).clone()));
            }
            None => {}
        }
        let mut wire: Vec<(Path, Option<Entry>)> = batch
            .iter()
            .map(|(names, edit)| (path(names), edit.as_ref().map(|node| host.entry(node))))
            .collect();
        wire.extend(bad.iter().map(|(names, entry)| (path(names), Some(entry.clone()))));
        shuffle(&mut wire, seed);

        let want = batched(&dir, &batch, bad.as_ref().map(|bad| &bad.0));
        match (&want, tree.edit(wire)) {
            (Ok(want), Ok(made)) => host.intact(&made, want),
            (Err(refusals), Err(error)) => {
                let refusal = match &error {
                    Error::Conflict { .. } => Some(Refusal::Conflict),
                    Error::NotADirectory { path } => Some(Refusal::NotADirectory(names(path))),
                    Error::Entry { .. } => Some(Refusal::Entry),
                    _ => None,
                };
                let expected = refusal.is_some_and(|refusal| refusals.contains(&refusal));
                prop_assert!(expected, "{:?} is not among {:?}", error, refusals);
            }
            (want, got) => prop_assert!(false, "{:?}, not {:?}", got, want),
        }

        // SPEC 5.1: an entry that a reader would reject is not written,
        // whichever it is, by an edit or in a tree that is built.
        for entry in unwritable(params) {
            let checked = entry.check(host.profile());
            prop_assert!(matches!(checked, Err(Error::Entry { .. })), "{:?} for {:?}", checked, entry);
            let at = path(&[b"q".to_vec()]);
            let set = tree.insert(&at, entry.clone());
            prop_assert!(matches!(set, Err(Error::Entry { .. })), "{:?} for {:?}", set, entry);
            let built = Tree::build(host.cas.clone(), host.profile(), [(at, entry.clone())]);
            prop_assert!(matches!(built, Err(Error::Entry { .. })), "{:?} for {:?}", built, entry);
        }
        host.intact(&tree, &dir);
    }

    /// Transfer (SPEC 11, 8.4): a store that holds the closure of the basis
    /// gets, with the delta, exactly the record, the change map and what
    /// its entries link to, less what it has; then it replays the delta and
    /// the result is whole. Without the basis, or without the change map,
    /// the replay fails and names a block that the store lacks.
    #[test]
    fn a_replica_replays_a_delta((basis, result) in arb::pair(), params in arb::params()) {
        let source = Host::new(params);
        let (t, u) = (source.tree(&basis), source.tree(&result));
        let (cid, delta) = diff(&t, &u).unwrap();
        // What the specification says the basis and the delta consist of.
        let (mut held, mut sent) = (Spec::new(params), Spec::new(params));
        held.root(&basis);
        let sealed = sent.seal(t.root(), u.root(), &changes(&basis, &result));
        prop_assert_eq!(sealed, (cid, delta));
        let (held, sent) = (held.blocks, sent.blocks);
        let news = || sent.iter().filter(|(cid, _)| !held.contains_key(cid));

        // The closure of the basis is copied whole.
        let replica = Host::new(params);
        let copied = closure::copy(&*source.cas, &*replica.cas, [t.root()]).unwrap();
        let whole = Copied { blocks: held.len() as u64, bytes: length(held.values()) };
        prop_assert_eq!(copied, whole);
        prop_assert!(held.keys().all(|cid| replica.has(*cid)));
        replica.intact(&replica.open(t.root()), &basis);
        prop_assert_eq!(
            closure::copy(&*source.cas, &*replica.cas, [t.root()]).unwrap(),
            Copied::default()
        );

        // With the basis only, the replay lacks the change map.
        let unsent = apply(&replica.open(t.root()), &delta);
        if !replica.has(delta.changes) {
            prop_assert_eq!(unsent.unwrap_err().missing_block(), Some(delta.changes));
        }

        // The delta brings exactly what is new, and replays.
        let copied = closure::delta_transfer(&*source.cas, &*replica.cas, cid).unwrap();
        let new = Copied {
            blocks: news().count() as u64,
            bytes: length(news().map(|(_, bytes)| bytes)),
        };
        prop_assert_eq!(copied, new);
        prop_assert_eq!(Delta::load(&*replica.cas, cid).unwrap(), delta);
        let replayed = apply(&replica.open(t.root()), &delta).unwrap();
        prop_assert_eq!(replayed.root(), u.root());
        replica.intact(&replayed, &result);
        prop_assert_eq!(
            closure::delta_transfer(&*source.cas, &*replica.cas, cid).unwrap(),
            Copied::default()
        );

        // Without the basis, a replay that needs it fails, and names a
        // block that the store lacks. One that succeeds lacks nothing that
        // it read: the tree it made is whole, or names such a block too.
        let bare = Host::new(params);
        closure::delta_transfer(&*source.cas, &*bare.cas, cid).unwrap();
        let outcome = apply(&bare.open(t.root()), &delta);
        if !delta.is_empty() && !bare.has(t.root()) {
            prop_assert!(outcome.is_err(), "{:?}", outcome);
        }
        let outcome = outcome.and_then(|tree| tree.verify());
        if let Err(error) = outcome {
            let lacked = error.missing_block();
            prop_assert!(lacked.is_some_and(|cid| !bare.has(cid)), "{:?}", error);
        }
    }

    /// SPEC 7 and 8.4: a store that lacks one block answers as the whole
    /// store does, or fails and names that block. It never reports a path
    /// as absent or a tree as changed instead. What an operation need not
    /// read, it can lack: a walk or a lookup the files, and `diff` whatever
    /// is under directories that it does not compare (SPEC 8.3).
    #[test]
    fn a_lost_block_is_named(
        (basis, result) in arb::pair(),
        lost in any::<Index>(),
        params in arb::params(),
    ) {
        let shelf = Arc::new(Shelf::default());
        let host = Host { cas: shelf.clone(), params };
        let (t, u) = (host.tree(&basis), host.tree(&result));
        let (cid, delta) = diff(&t, &u).unwrap();

        // The blocks of the basis, of the entries that the delta sets, and
        // of its change map, as the specification has them.
        let (mut held, mut set, mut map) = (Spec::new(params), Spec::new(params), Spec::new(params));
        prop_assert_eq!(held.root(&basis), t.root());
        let canonical = changes(&basis, &result);
        let entries: Vec<_> = canonical
            .iter()
            .map(|(names, edit)| {
                let entry = edit.as_ref().map(|node| set.entry(node));
                (key(names), edit_value(entry.as_ref()))
            })
            .collect();
        prop_assert_eq!(map.map(entries), delta.changes);
        let (mut made, mut whole) = (Spec::new(params), Spec::new(params));
        prop_assert_eq!(made.root(&result), u.root());
        prop_assert_eq!(whole.delta(&basis, &result), (cid, delta));
        let compared = Compared::of(params, &basis, &result);
        let read = compared.read();

        // SPEC 8.4: replay reads the change map, the basis root and the
        // directories on the way to an edit, plus what it has just built.
        let (stored, _) = (shelf.puts().len(), shelf.reads());
        prop_assert_eq!(apply(&host.open(t.root()), &delta).unwrap().root(), u.root());
        let built = shelf.puts().split_off(stored);
        let replayed_from = compared.basis.iter().chain(&map.nodes).copied().map(digest);
        let replayed_from: BTreeSet<Blake3> = replayed_from.chain(built).collect();
        let asked = shelf.reads();
        prop_assert!(asked.is_subset(&replayed_from), "read {:?}", asked.difference(&replayed_from));

        let all: Vec<Cid<Bdasl>> = whole.blocks.keys().copied().collect();
        let lost = *lost.get(&all);
        let lossy = || Host { cas: shelf.without(lost), params };
        let names_it = |error: &Error| error.missing_block() == Some(lost);
        let (in_basis, in_directories) = (held.blocks.contains_key(&lost), held.nodes.contains(&lost));

        // Checking and copying read all of the basis.
        let checked = lossy().open(t.root()).verify();
        prop_assert_eq!(checked.is_err(), in_basis);
        prop_assert!(checked.is_ok() || names_it(&checked.unwrap_err()));
        let copied = closure::copy(&*lossy().cas, &*Host::new(params).cas, [t.root()]);
        prop_assert_eq!(copied.is_err(), in_basis);
        prop_assert!(copied.is_ok() || names_it(&copied.unwrap_err()));

        // A walk reads all of its directories, and no file.
        let walked = walk(&lossy().open(t.root()));
        prop_assert_eq!(walked.is_err(), in_directories);
        match walked {
            Ok(entries) => prop_assert_eq!(entries, Spec::view_of(params, &basis)),
            Err(error) => prop_assert!(names_it(&error), "{:?}", error),
        }

        // A lookup reads directories only, and a read its file too.
        let tree = lossy().open(t.root());
        for (at, entry) in Spec::view_of(params, &basis) {
            match tree.lookup(&at) {
                Ok(found) => prop_assert_eq!(found, Some(entry.clone())),
                Err(error) => prop_assert!(in_directories && names_it(&error), "{:?}", error),
            }
            match (tree.read(&at), lookup(&basis, &names(&at))) {
                (Ok(read), Some(Node::File { bytes, .. })) => prop_assert_eq!(read, &bytes[..]),
                (Err(Error::NotAFile { .. }), Some(node)) => {
                    let file = matches!(node, Node::File { .. });
                    prop_assert!(!file, "{} is a file", at);
                }
                (Err(error), _) => prop_assert!(in_basis && names_it(&error), "{:?}", error),
                (read, node) => prop_assert!(false, "{:?} for {:?}", read, node),
            }
        }

        // `diff` reads the directories it compares, and stores the delta.
        let host = lossy();
        match diff(&host.open(t.root()), &host.open(u.root())) {
            Ok(made) => prop_assert_eq!(made, (cid, delta)),
            Err(error) => prop_assert!(read.contains(&lost) && names_it(&error), "{:?}", error),
        }

        // The lazy `changes` reads them too, and stores nothing. The edits
        // it yields before it fails are the first of the canonical ones.
        let store = shelf.without(lost);
        let host = Host { cas: store.clone(), params };
        let want = Spec::edits_of(params, &canonical);
        let (listed, failure) = lazily(&host.open(t.root()), &host.open(u.root()));
        prop_assert_eq!(store.puts(), []);
        match failure {
            None => prop_assert_eq!(listed, want),
            Some(error) => {
                prop_assert!(read.contains(&lost) && names_it(&error), "{:?}", error);
                prop_assert!(want.starts_with(&listed), "{:?} are not the first of {:?}", listed, want);
            }
        }

        // `apply` reads the change map, and the directories of the basis
        // on the way to each edit: without the root of one, or a node of a
        // change map that holds edits, it fails. It does not read what the
        // entries of the change map link to, nor the record (SPEC 8.4):
        // without such a block it gives the result all the same.
        let host = lossy();
        let on_the_way = compared.basis.contains(&lost) || map.nodes.contains(&lost);
        let needed = compared.roots.contains(&lost)
            || (!canonical.is_empty() && map.nodes.contains(&lost));
        let applied = apply(&host.open(t.root()), &delta);
        prop_assert!(!(needed && applied.is_ok()), "replayed without {}", lost);
        match applied {
            Ok(applied) => {
                prop_assert_eq!(applied.root(), u.root());
                // The store then holds the root of the result, and lacks
                // what it lacked unless the replay built it again. A check
                // of the whole result names that block, and a copy of the
                // result fetches it, and it alone (SPEC 8.4 and 11).
                let (in_result, rebuilt) = (made.blocks.contains_key(&lost), compared.result.contains(&lost));
                let checked = host.open(u.root()).verify();
                match &checked {
                    Ok(()) => prop_assert!(!in_result || rebuilt, "the result lacks {}", lost),
                    Err(error) => prop_assert!(in_result && names_it(error), "{:?}", error),
                }
                let fetched = closure::copy(&*shelf, &*host.cas, [u.root()]).unwrap();
                let lacked = match checked {
                    Ok(()) => Copied::default(),
                    Err(_) => Copied { blocks: 1, bytes: whole.blocks[&lost].len() as u64 },
                };
                prop_assert_eq!(fetched, lacked);
                host.intact(&host.open(u.root()), &result);
            }
            Err(error) => prop_assert!(on_the_way && names_it(&error), "{:?}", error),
        }

        // A transfer to a store that has the basis reads the record, the
        // change map and what its entries link to, less what is there.
        let replica = Host::new(params);
        closure::copy(&*shelf, &*replica.cas, [t.root()]).unwrap();
        let sent = closure::delta_transfer(&*lossy().cas, &*replica.cas, cid);
        let new = lost == cid || map.nodes.contains(&lost) || set.blocks.contains_key(&lost);
        prop_assert_eq!(sent.is_err(), new && !in_basis);
        prop_assert!(sent.is_ok() || names_it(&sent.unwrap_err()));
    }
}

// Links and closures, as SPEC 11 has them.

/// SPEC 11: the outgoing links of a block. A raw block has none; a record
/// has the links in its DRISL value, in encoding order.
fn links_of(cid: Cid<Bdasl>, bytes: &[u8]) -> Vec<Cid<Bdasl>> {
    fn collect(value: &Value, links: &mut Vec<Cid<Bdasl>>) {
        match value {
            Value::Link(link) => links.push(*link),
            Value::List(items) => items.iter().for_each(|item| collect(item, links)),
            Value::Map(fields) => {
                // SPEC 1.2: the keys come by encoded length, then bytewise.
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_by(|a, b| (a.0.len(), a.0).cmp(&(b.0.len(), b.0)));
                fields.iter().for_each(|(_, value)| collect(value, links));
            }
            _ => {}
        }
    }
    let mut links = Vec::new();
    if cid.codec() == Codec::Drisl.code() {
        collect(&Value::decode(bytes).unwrap(), &mut links);
    }
    links
}

/// SPEC 11: the blocks reachable from `root` among `blocks`, each once,
/// where a depth-first walk through the links of each block, in encoding
/// order, first reaches it. A block for which `skip` holds is left out,
/// with what is reached through it alone.
fn reach(
    blocks: &BTreeMap<Cid<Bdasl>, Vec<u8>>,
    root: Cid<Bdasl>,
    skip: &dyn Fn(Cid<Bdasl>) -> bool,
) -> Vec<Cid<Bdasl>> {
    fn visit(
        blocks: &BTreeMap<Cid<Bdasl>, Vec<u8>>,
        cid: Cid<Bdasl>,
        skip: &dyn Fn(Cid<Bdasl>) -> bool,
        reached: &mut Vec<Cid<Bdasl>>,
    ) {
        if reached.contains(&cid) || skip(cid) {
            return;
        }
        reached.push(cid);
        for link in links_of(cid, &blocks[&cid]) {
            visit(blocks, link, skip, reached);
        }
    }
    let mut reached = Vec::new();
    visit(blocks, root, skip, &mut reached);
    reached
}

/// The kind of a block that `spec` wrote, as the documentation of
/// `closure::shape` names kinds. `spec` wrote every block that the others
/// link to. `delta` is the delta record among them, if there is one; every
/// other record that is not a node of a map is an index node.
fn kind_of(spec: &Spec, delta: Option<Cid<Bdasl>>, cid: Cid<Bdasl>) -> Kind {
    match cid {
        cid if cid.codec() == Codec::Raw.code() => Kind::Raw,
        cid if spec.nodes.contains(&cid) => Kind::Map,
        cid if delta == Some(cid) => Kind::Delta,
        _ => Kind::Index,
    }
}

/// The documentation of `closure::shape`: each block that `spec` wrote,
/// read on its own, is of its kind, and its links are those of SPEC 11,
/// each with the kind of the block that it names.
fn check_shapes(spec: &Spec, delta: Option<Cid<Bdasl>>) -> Result<(), TestCaseError> {
    let profile = spec.params.profile();
    for (cid, bytes) in &spec.blocks {
        let links = links_of(*cid, bytes).into_iter();
        let edges: Vec<Edge> = links
            .map(|link| Edge {
                cid: link,
                kind: kind_of(spec, delta, link),
            })
            .collect();
        let shape = closure::shape(profile, *cid, bytes).unwrap();
        prop_assert_eq!(shape, (kind_of(spec, delta, *cid), edges), "{}", cid);
    }
    Ok(())
}

/// The digests of some blocks, each with the length of its bytes: what a
/// store that finds blocks by their hash holds of them.
fn by_digest<'a>(
    blocks: impl IntoIterator<Item = (&'a Cid<Bdasl>, &'a Vec<u8>)>,
) -> BTreeMap<Blake3, u64> {
    let blocks = blocks.into_iter();
    blocks
        .map(|(cid, bytes)| (digest(*cid), bytes.len() as u64))
        .collect()
}

/// What a copy stores of `blocks` on a store that holds `had`: each block
/// it lacks, once.
fn lacking(blocks: &BTreeMap<Blake3, u64>, had: &BTreeSet<Blake3>) -> Copied {
    let lacked = || blocks.iter().filter(|(digest, _)| !had.contains(digest));
    Copied {
        blocks: lacked().count() as u64,
        bytes: lacked().map(|(_, length)| length).sum(),
    }
}

/// SPEC 11: whether each record among `puts`, which were made in this
/// order on a store that held `before`, was stored only after every block
/// it links to. `blocks` says what the records are and link to; puts of
/// other blocks are not judged. Bytes that are both a record and a raw
/// block among `blocks` are not judged either: as a raw block they link to
/// nothing, and a store that finds blocks by their hash cannot tell which
/// of the two was put.
fn links_first(
    blocks: &BTreeMap<Cid<Bdasl>, Vec<u8>>,
    before: &BTreeSet<Blake3>,
    puts: &[Blake3],
) -> Result<(), String> {
    let raw = |cid: &Cid<Bdasl>| cid.codec() == Codec::Raw.code();
    let plain: BTreeSet<Blake3> = blocks
        .keys()
        .filter(|cid| raw(cid))
        .copied()
        .map(digest)
        .collect();
    let records = blocks
        .iter()
        .filter(|(cid, _)| !raw(cid) && !plain.contains(&digest(**cid)));
    let records: BTreeMap<Blake3, Vec<Cid<Bdasl>>> = records
        .map(|(cid, bytes)| (digest(*cid), links_of(*cid, bytes)))
        .collect();
    let mut held = before.clone();
    for put in puts {
        let links = records.get(put).into_iter().flatten();
        if let Some(link) = links
            .into_iter()
            .find(|link| !held.contains(&digest(**link)))
        {
            return Err(format!(
                "record {put} was stored before {link}, which it links to"
            ));
        }
        held.insert(*put);
    }
    Ok(())
}

proptest! {
    #![proptest_config(config(64))]

    /// The lazy changes (SPEC 8.3): `changes(&T, &U)` yields exactly the
    /// edits that `diff(&T, &U)` stores in the change map, which are the
    /// canonical ones of the model, in path order. It stores nothing, and
    /// reads only the root blocks and directories on the way to an edit:
    /// no file, or subtree that is equal, added, removed or replaced.
    #[test]
    fn changes_lists_what_diff_stores((basis, result) in arb::pair(), params in arb::params()) {
        let shelf = Arc::new(Shelf::default());
        let host = Host { cas: shelf.clone(), params };
        let (t, u) = (host.tree(&basis), host.tree(&result));
        let want = Spec::edits_of(params, &changes(&basis, &result));
        let compared = Compared::of(params, &basis, &result);
        let differing: BTreeSet<Blake3> = compared.read().into_iter().map(digest).collect();

        // The trees are opened anew, so that every node comes from the
        // store, and the store shows what was read.
        let (before, _) = (shelf.stored(), shelf.reads());
        let (listed, failure) = lazily(&host.open(t.root()), &host.open(u.root()));
        prop_assert!(failure.is_none(), "{:?}", failure);
        prop_assert_eq!(&listed, &want);
        prop_assert!(listed.is_sorted_by(|a, b| a.0 < b.0));
        prop_assert_eq!(shelf.stored(), before, "`changes` stored a block");
        let read = shelf.reads();
        prop_assert!(read.is_subset(&differing), "read {:?}", read.difference(&differing));

        // `diff` stores those edits, and the record that names them.
        let (cid, delta) = diff(&t, &u).unwrap();
        prop_assert_eq!(edits(&host, &delta), listed.clone());
        prop_assert_eq!(Spec::new(params).delta(&basis, &result), (cid, delta));
        prop_assert!(shelf.stored().1 > before.1);

        // They make the result of the basis, with no delta stored (law 1).
        let entries = listed.iter().cloned().map(|(at, edit)| (at, edit.into_entry()));
        prop_assert_eq!(t.edit(entries).unwrap().root(), u.root());

        // A tree does not change to itself; only its root block is checked.
        shelf.reads();
        for tree in [&t, &u] {
            let (listed, failure) = lazily(&host.open(tree.root()), &host.open(tree.root()));
            prop_assert!(listed.is_empty() && failure.is_none(), "{:?}, {:?}", listed, failure);
        }
        prop_assert_eq!(shelf.reads(), BTreeSet::from([digest(t.root()), digest(u.root())]));

        // The way back is the canonical one too (law 4).
        let back = Spec::edits_of(params, &changes(&result, &basis));
        let (listed, failure) = lazily(&u, &t);
        prop_assert!(failure.is_none(), "{:?}", failure);
        prop_assert_eq!(listed, back);

        // The trees can be on two stores. Nothing is stored on either.
        let other = Arc::new(Shelf::default());
        let moved = Host { cas: other.clone(), params }.tree(&result);
        let before = (shelf.stored(), other.stored());
        let (listed, failure) = lazily(&t, &moved);
        prop_assert!(failure.is_none(), "{:?}", failure);
        prop_assert_eq!(listed, want);
        prop_assert_eq!((shelf.stored(), other.stored()), before);
        // `diff` stores the change map and the record with the result.
        prop_assert_eq!(diff(&t, &moved).unwrap(), (cid, delta));
        prop_assert_eq!(shelf.stored(), before.0);
        prop_assert_eq!(Delta::load(&*other, cid).unwrap(), delta);
        let there = Host { cas: other.clone(), params };
        prop_assert_eq!(edits(&there, &delta), Spec::edits_of(params, &changes(&basis, &result)));

        // Trees of two profiles are not compared.
        let foreign = Tree::open(host.cas.clone(), other_than(params).profile(), u.root());
        for (basis, result) in [(&t, &foreign), (&foreign, &t)] {
            let mixed = covalence_cas_vfs::changes(basis, result).map(|_| ());
            prop_assert!(matches!(mixed, Err(Error::ProfileMismatch { .. })), "{:?}", mixed);
        }

        // SPEC 11: what built the trees and the delta stored each record
        // after everything it links to.
        let mut all = Spec::new(params);
        all.delta(&basis, &result);
        prop_assert_eq!(links_first(&all.blocks, &BTreeSet::new(), &shelf.puts()), Ok(()));
    }
}

// Files whose bytes are a record of their tree.

/// 256-byte chunks under index nodes of 2. An index node of two children
/// is some 125 bytes and the node of a small directory not many more, so
/// each fits in one chunk, while a file of a few hundred bytes has an index
/// of two levels.
const MID: Params = Params {
    chunk_bits: 8,
    fanout_bits: 1,
};

/// [`fixture`] with a file of three chunks under [`MID`]: its index has two
/// nodes under a root.
fn deep_fixture() -> Dir {
    let bytes = (0..700u32).map(|i| (i % 251) as u8).collect();
    let long = Node::File {
        executable: false,
        bytes,
    };
    let mut dir = fixture();
    dir.insert(b"long".to_vec(), long);
    dir
}

/// Where the properties about twins put [`deep_fixture`]: under a name
/// that no generator makes, and that no twin has.
fn graft() -> Names {
    vec![b"a\x02".to_vec()]
}

/// The names of twins. No generator makes them. The first sorts before
/// most names and the last after most, so that a walk reaches the file
/// before the record it doubles, or after it.
const TWINS: &[&[u8]] = &[b"\x02", b"m", b"\xfe"];

/// A file to add to a tree, whose content is byte for byte a record of
/// that tree: a node of one of its directories, or an index node of one of
/// its files. A store finds bytes by their hash, so when the file is one
/// chunk, the store has one block for the record and for the file
/// (SPEC 4.5).
#[derive(Clone, Debug)]
struct Twin {
    /// Which record of the tree.
    of: Index,
    /// Which directory the file goes in, of those that leave the record in
    /// the tree.
    beside: Index,
    name: Name,
    executable: bool,
}

fn twin() -> impl Strategy<Value = Twin> {
    let parts = (any::<Index>(), any::<Index>(), select(TWINS), any::<bool>());
    parts.prop_map(|(of, beside, name, executable)| Twin {
        of,
        beside,
        name: name.to_vec(),
        executable,
    })
}

/// The records of the tree `dir` that stay in it when a file is added
/// elsewhere, each with its bytes: the nodes of the directories below the
/// root, with the path of the directory, which the file must not go under;
/// and the index nodes of the files, which stay wherever the file goes.
fn records(params: Params, dir: &Dir) -> Vec<(Cid<Bdasl>, Vec<u8>, Option<Names>)> {
    let mut found = Vec::new();
    for (names, node) in view(dir) {
        match node {
            Node::Dir(below) => {
                let nodes = map_of(params, below).1.blocks.into_iter();
                found.extend(nodes.map(|(cid, bytes)| (cid, bytes, Some(names.clone()))));
            }
            Node::File { bytes, .. } => {
                let mut index = Spec::new(params);
                index.content(bytes);
                let nodes = index.blocks.into_iter();
                let nodes = nodes.filter(|(cid, _)| cid.codec() == Codec::Drisl.code());
                found.extend(nodes.map(|(cid, bytes)| (cid, bytes, None)));
            }
            Node::Symlink(_) => {}
        }
    }
    found
}

/// `dir` with the file of `twin` added, the path of the file, and the
/// record whose bytes it holds. The tree has a directory below the root.
fn twinned(params: Params, dir: &Dir, twin: &Twin) -> (Dir, Names, Cid<Bdasl>) {
    let (record, bytes, home) = twin.of.get(&records(params, dir)).clone();
    let apart = |at: &Names| home.as_ref().is_none_or(|home| !at.starts_with(home));
    let beside: Vec<Names> = directories(dir).into_iter().filter(apart).collect();
    let mut at = twin.beside.get(&beside).clone();
    at.push(twin.name.clone());
    assert_eq!(lookup(dir, &at), None, "{at:?} is taken");
    let file = Node::File {
        executable: twin.executable,
        bytes,
    };
    let mut with = dir.clone();
    put(&mut with, &at, file);
    (with, at, record)
}

/// A basis and a result for the properties about twins. The result gets
/// [`deep_fixture`], so that it has directories and indexes whatever was
/// generated, and then a twin of one of its records. The basis gets the
/// fixture if `old`, and then the directories of the fixture are not new to
/// a store that has the basis; and it gets the same file as the twin if
/// `also`, and then such a store has the bytes of the record already,
/// as a file.
fn doubled(
    params: Params,
    (mut basis, mut result): (Dir, Dir),
    twin: &Twin,
    (old, also): (bool, bool),
) -> (Dir, Dir, Names, Cid<Bdasl>) {
    put(&mut result, &graft(), Node::Dir(deep_fixture()));
    if old {
        put(&mut basis, &graft(), Node::Dir(deep_fixture()));
    }
    let (result, at, record) = twinned(params, &result, twin);
    if also {
        let file = lookup(&result, &at).unwrap().clone();
        put(&mut basis, &at, file);
    }
    (basis, result, at, record)
}

/// The profiles of the properties about twins: mostly those under which a
/// twin is one chunk.
fn roomy() -> impl Strategy<Value = Params> {
    prop_oneof![4 => Just(CANDIDATE), 4 => Just(MID), 1 => Just(SMALL)]
}

proptest! {
    #![proptest_config(config(48))]

    /// Closures and copies (SPEC 4.5 and 11), on trees in which the bytes
    /// of a record are also the content of a file. The closure of a tree is
    /// the blocks that the specification gives it, and a walk yields each
    /// once, where it is first reached. After a copy the target holds all
    /// of them, whatever it held before, and the tree is whole there: a
    /// record that the target has is no proof that it has what the record
    /// links to. The copy stores each block it lacks once, and a record
    /// only after what it links to, so that a copy that is cut short leaves
    /// no record without what is under it, and can be run again.
    #[test]
    fn a_copy_takes_no_record_on_trust(
        pair in arb::pair(),
        twin in twin(),
        flags in any::<(bool, bool)>(),
        lost in any::<Index>(),
        params in roomy(),
        seed in any::<u64>(),
    ) {
        let (basis, result, at, record) = doubled(params, pair, &twin, flags);
        let store = Arc::new(Shelf::default());
        let source = Host { cas: store.clone(), params };
        let (_, u) = (source.tree(&basis), source.tree(&result));
        let (mut held, mut made) = (Spec::new(params), Spec::new(params));
        held.root(&basis);
        prop_assert_eq!(made.root(&result), u.root());

        // The tree holds the record, and its bytes as a file. When the
        // file is one chunk, the two are one block to a store.
        let bytes = &made.blocks[&record];
        let one = made.blocks.contains_key(&record.with_codec(Codec::Raw));
        prop_assert_eq!(one, bytes.len() <= 1 << params.chunk_bits);
        prop_assert_eq!(u.read(&path(&at)).unwrap(), &bytes[..]);
        u.verify().unwrap();

        // SPEC 11: the closure of the tree is its blocks, the record and
        // the file's block each under its own CID. A walk yields each
        // once, with its bytes, where a depth-first walk first reaches it.
        let closure = reach(&made.blocks, u.root(), &|_| false);
        let cids = |blocks: &[Cid<Bdasl>]| blocks.iter().copied().collect::<BTreeSet<_>>();
        prop_assert_eq!(cids(&closure), made.blocks.keys().copied().collect::<BTreeSet<_>>());
        let walked: Result<Vec<(Cid<Bdasl>, Bytes)>, Error> =
            closure::walk(&*source.cas, [u.root()], |_| false).collect();
        let walked = walked.unwrap();
        prop_assert_eq!(walked.iter().map(|block| block.0).collect::<Vec<_>>(), closure.clone());
        for (cid, bytes) in &walked {
            prop_assert_eq!(&bytes[..], &made.blocks[cid][..]);
            prop_assert_eq!(closure::links(*cid, bytes).unwrap(), links_of(*cid, bytes));
        }
        // Each block, read on its own, is of its kind, and its links are
        // typed by their place: the file's block is a raw block that links
        // to nothing, and the record of the same bytes a node.
        check_shapes(&made, None)?;

        // A block that is skipped is neither yielded nor read, and nothing
        // is reached through it.
        let mut coins = seed;
        let mut skipped = made.blocks.keys().copied().collect::<Vec<_>>();
        skipped.retain(|_| coin(&mut coins) && coin(&mut coins));
        let kept = reach(&made.blocks, u.root(), &|cid| skipped.contains(&cid));
        store.reads();
        let walked: Result<Vec<(Cid<Bdasl>, Bytes)>, Error> =
            closure::walk(&*source.cas, [u.root()], |cid| skipped.contains(cid)).collect();
        let walked: Vec<Cid<Bdasl>> = walked.unwrap().into_iter().map(|block| block.0).collect();
        prop_assert_eq!(&walked, &kept);
        prop_assert_eq!(store.reads(), kept.iter().copied().map(digest).collect::<BTreeSet<_>>());

        // A copy to an empty store brings every block, once, and the tree
        // is whole there. A second copy brings nothing.
        let blocks = by_digest(&made.blocks);
        let all: BTreeSet<Blake3> = blocks.keys().copied().collect();
        let fresh = Arc::new(Shelf::default());
        let copied = closure::copy(&*source.cas, &*fresh, [u.root()]).unwrap();
        prop_assert_eq!(copied, lacking(&blocks, &BTreeSet::new()));
        prop_assert_eq!(fresh.held(), all.clone());
        prop_assert_eq!(fresh.puts().len(), blocks.len());
        prop_assert_eq!(links_first(&made.blocks, &BTreeSet::new(), &fresh.puts()), Ok(()));
        let there = Host { cas: fresh.clone(), params };
        there.intact(&there.open(u.root()), &result);
        let again = closure::copy(&*source.cas, &*fresh, [u.root()]).unwrap();
        prop_assert_eq!((again, fresh.puts().len()), (Copied::default(), blocks.len()));

        // Whatever the target held before: here, any of the blocks of the
        // two trees, put there as bytes. The copy brings the rest.
        let seeded = Arc::new(Shelf::default());
        for bytes in held.blocks.values().chain(made.blocks.values()) {
            if coin(&mut coins) {
                let _: Cid32 = seeded.put(bytes.clone().into()).unwrap();
            }
        }
        let (had, puts) = (seeded.held(), seeded.puts().len());
        let copied = closure::copy(&*source.cas, &*seeded, [u.root()]).unwrap();
        prop_assert_eq!(copied, lacking(&blocks, &had));
        prop_assert!(seeded.held().is_superset(&all));
        prop_assert_eq!(links_first(&made.blocks, &had, &seeded.puts()[puts..]), Ok(()));
        let there = Host { cas: seeded.clone(), params };
        there.intact(&there.open(u.root()), &result);

        // A copy from a store that lacks a block fails, and names it. It
        // leaves no record that it stored without what the record links
        // to, and so never the root. Run again from a whole store, it
        // brings what is left.
        let lost = *lost.get(&closure);
        let cut = Arc::new(Shelf::default());
        let outcome = closure::copy(&*store.without(lost), &*cut, [u.root()]);
        let named = outcome.as_ref().err().and_then(Error::missing_block);
        prop_assert!(named.is_some_and(|cid| digest(cid) == digest(lost)), "{:?}", outcome);
        let had = cut.held();
        prop_assert!(had.is_subset(&all) && !had.contains(&digest(u.root())));
        prop_assert_eq!(links_first(&made.blocks, &BTreeSet::new(), &cut.puts()), Ok(()));
        let copied = closure::copy(&*source.cas, &*cut, [u.root()]).unwrap();
        prop_assert_eq!(copied, lacking(&blocks, &had));
        prop_assert_eq!(cut.held(), all.clone());
        prop_assert_eq!(links_first(&made.blocks, &BTreeSet::new(), &cut.puts()), Ok(()));
        let there = Host { cas: cut.clone(), params };
        there.intact(&there.open(u.root()), &result);

        // What the target has, the source need not have: a record that the
        // target has is read there, and a raw block that it has is not read.
        let patched = Arc::new(Shelf::default());
        let _: Cid32 = patched.put(made.blocks[&lost].clone().into()).unwrap();
        let had = patched.held();
        let copied = closure::copy(&*store.without(lost), &*patched, [u.root()]).unwrap();
        prop_assert_eq!(copied, lacking(&blocks, &had));
        prop_assert_eq!(patched.held(), all);
        let there = Host { cas: patched.clone(), params };
        there.intact(&there.open(u.root()), &result);
    }

    /// Transfer, hardened (SPEC 8.4 and 11), on trees in which the bytes
    /// of a record are also the content of a file. A replica that has the
    /// basis and gets the delta holds the whole result once it has replayed
    /// it, also when it had the bytes of a new directory's node as a file.
    /// A replica that replays the delta before it has the new content
    /// holds the root of the result, and a check of the result names a
    /// block that it lacks; a copy of the result, or the transfer of the
    /// delta, then brings exactly what it lacks, though it has the records
    /// above.
    #[test]
    fn a_copy_fetches_what_a_replay_lacked(
        pair in arb::pair(),
        twin in twin(),
        flags in any::<(bool, bool)>(),
        by_delta in any::<bool>(),
        params in roomy(),
    ) {
        let (basis, result, ..) = doubled(params, pair, &twin, flags);
        let source = Host::new(params);
        let (t, u) = (source.tree(&basis), source.tree(&result));
        let (cid, delta) = diff(&t, &u).unwrap();
        let canonical = changes(&basis, &result);
        let (mut held, mut made, mut sent) = (Spec::new(params), Spec::new(params), Spec::new(params));
        prop_assert_eq!(held.root(&basis), t.root());
        prop_assert_eq!(made.root(&result), u.root());
        prop_assert_eq!(sent.seal(t.root(), u.root(), &canonical), (cid, delta));
        // Every block of the two trees and of the delta is typed, read on
        // its own: the record, the nodes of the change map, and the rest.
        let mut whole = Spec::new(params);
        prop_assert_eq!(whole.delta(&basis, &result), (cid, delta));
        check_shapes(&whole, Some(cid))?;
        let (held, made, sent) = (by_digest(&held.blocks), by_digest(&made.blocks), by_digest(&sent.blocks));

        // A replica with the basis gets what the delta brings, less what
        // it has, and replays: the result is whole.
        let shelf = Arc::new(Shelf::default());
        let replica = Host { cas: shelf.clone(), params };
        let copied = closure::copy(&*source.cas, &*shelf, [t.root()]).unwrap();
        prop_assert_eq!(copied, lacking(&held, &BTreeSet::new()));
        let copied = closure::delta_transfer(&*source.cas, &*shelf, cid).unwrap();
        prop_assert_eq!(copied, lacking(&sent, &held.keys().copied().collect()));
        let replayed = apply(&replica.open(t.root()), &delta).unwrap();
        prop_assert_eq!(replayed.root(), u.root());
        replica.intact(&replica.open(u.root()), &result);
        prop_assert_eq!(lacking(&made, &shelf.held()), Copied::default());

        // Another gets the record and the nodes of the change map, and not
        // what the entries of the map link to. It replays all the same
        // (SPEC 8.4), and then holds the root of the result.
        let shelf = Arc::new(Shelf::default());
        let late = Host { cas: shelf.clone(), params };
        closure::copy(&*source.cas, &*shelf, [t.root()]).unwrap();
        let mut map = Spec::new(params);
        let entries = encoded(&source, canonical.iter().map(|(path, edit)| (path, edit)));
        prop_assert_eq!(map.map(entries), delta.changes);
        for bytes in map.blocks.values().chain([&delta.encode()]) {
            let _: Cid32 = shelf.put(bytes.clone().into()).unwrap();
        }
        let replayed = apply(&late.open(t.root()), &delta).unwrap();
        prop_assert_eq!(replayed.root(), u.root());
        prop_assert!(late.has(u.root()));
        // The delta is still the one from the basis to what it made
        // (law 7): nothing that the replica lacks is read to know it.
        prop_assert_eq!(diff(&late.open(t.root()), &late.open(u.root())).unwrap(), (cid, delta));

        // What it lacks of the result, a check of the result finds
        // (SPEC 8.4), and a copy fetches (SPEC 11): exactly that.
        let had = shelf.held();
        let lacked = lacking(&made, &had);
        match late.open(u.root()).verify() {
            Ok(()) => prop_assert_eq!(lacked, Copied::default()),
            Err(error) => {
                let named = error.missing_block().map(digest);
                let lacks = named.is_some_and(|named| made.contains_key(&named) && !had.contains(&named));
                prop_assert!(lacks, "{:?}", error);
            }
        }
        let fetched = match by_delta {
            true => closure::delta_transfer(&*source.cas, &*shelf, cid),
            false => closure::copy(&*source.cas, &*shelf, [u.root()]),
        };
        prop_assert_eq!(fetched.unwrap(), lacked);
        late.intact(&late.open(u.root()), &result);
    }
}

// The two names of a file's content (SPEC 4.4).

/// SPEC 4.1: the layout of a file of `size` bytes: the lengths of its
/// chunks and, for each level of its index, the number of items in each
/// node. One raw block has no index. Two profiles give the same bytes one
/// content link exactly when they give them one layout.
fn layout(params: Params, size: usize) -> (Vec<usize>, Vec<Vec<usize>>) {
    let (chunk, fanout) = (1usize << params.chunk_bits, 1usize << params.fanout_bits);
    if size <= chunk {
        return (vec![size], Vec::new());
    }
    let cut = |total: usize, by: usize| -> Vec<usize> {
        let starts = (0..total).step_by(by);
        starts.map(|start| by.min(total - start)).collect()
    };
    let chunks = cut(size, chunk);
    let (mut items, mut levels) = (chunks.len(), Vec::new());
    while items > 1 {
        let nodes = cut(items, fanout);
        items = nodes.len();
        levels.push(nodes);
    }
    (chunks, levels)
}

/// Sizes at which the layout of a file changes under `params`: around one
/// chunk, two chunks, and one, two and three levels of full index nodes.
fn cutoffs(params: Params) -> Vec<usize> {
    let (chunk, fanout) = (1usize << params.chunk_bits, 1usize << params.fanout_bits);
    let full = [chunk, 2 * chunk, chunk * fanout, chunk * fanout * fanout];
    let around = full.iter().flat_map(|&size| [size - 1, size, size + 1]);
    around.filter(|&size| size <= 1100).collect()
}

/// SPEC 4.4, for one file under two profiles: see
/// [`a_flat_cid_names_the_bytes_under_every_profile`].
fn flat_identity(bytes: &[u8], ours: Params, theirs: Params) -> Result<(), TestCaseError> {
    let cas = MemoryCas::default().into_dyn();
    let (size, flat) = (bytes.len() as u64, flat_cid(bytes));
    prop_assert_eq!(flat, Blake3::of(bytes));
    let mut stored = Vec::new();
    for params in [ours, theirs] {
        let profile = params.profile();
        let content = file::store(&*cas, profile, bytes).unwrap();
        // The content is the one the specification gives the bytes under
        // the profile: their flat CID if they fit in a chunk, and a
        // manifest otherwise. The two kinds of link are told apart.
        let one = bytes.len() <= 1 << params.chunk_bits;
        let link = Spec::new(params).content(bytes);
        prop_assert_eq!(content, Content { link, size });
        prop_assert_eq!(content.link.as_flat(), one.then_some(flat));
        prop_assert_eq!(content.link.as_manifest().is_some(), !one);
        prop_assert_eq!(
            FileLink::try_from(content.link.cid()).unwrap(),
            content.link
        );
        prop_assert_eq!(content.link.to_string(), content.link.cid().to_string());
        prop_assert_eq!(
            file::resolve(&*cas, profile, content.link).unwrap(),
            content
        );

        // The flat CID is found by reading the bytes, whatever the layout,
        // and no other flat CID is taken for theirs.
        prop_assert_eq!(file::read_all(&*cas, profile, content).unwrap(), bytes);
        prop_assert_eq!(file::flat(&*cas, profile, content).unwrap(), flat);
        file::verify_flat(&*cas, profile, content, flat).unwrap();
        let other = flat_cid(&[bytes, &b"!"[..]].concat());
        let refused = file::verify_flat(&*cas, profile, content, other);
        let mismatch = matches!(
            refused,
            Err(Error::FlatMismatch { expected, found }) if (expected, found) == (other, flat)
        );
        prop_assert!(mismatch, "{:?}", refused);
        stored.push(content);
    }
    let (a, b) = (stored[0], stored[1]);
    let (p, q) = (ours.profile(), theirs.profile());

    // The content links are the same exactly when the layouts are: so they
    // differ whenever the file is more than one chunk under either profile,
    // unless both cut it and group its chunks alike.
    let alike = layout(ours, bytes.len()) == layout(theirs, bytes.len());
    prop_assert_eq!(a.link == b.link, alike, "{:?} and {:?}", a, b);
    // SPEC 4.4 says when that is: the file is one chunk under both, and
    // its link the flat CID; or the chunk size is the same and the file has
    // no more chunks than the smaller fan-out, so that both profiles put
    // them under one node.
    let chunk = |params: Params| 1usize << params.chunk_bits;
    let fanout = |params: Params| 1usize << params.fanout_bits;
    let one = bytes.len() <= chunk(ours).min(chunk(theirs));
    let chunks = bytes.len().div_ceil(chunk(ours));
    let one_node = chunk(ours) == chunk(theirs) && chunks <= fanout(ours).min(fanout(theirs));
    prop_assert_eq!(alike, one || one_node);

    // Moving a file to another profile cuts its bytes again: it gives the
    // content that storing them under that profile gives.
    prop_assert_eq!(file::rechunk(&*cas, p, a, q).unwrap(), b);
    prop_assert_eq!(file::rechunk(&*cas, q, b, p).unwrap(), a);

    // Under the other profile, a content link is a file only if the
    // layouts agree (SPEC 4.3): if not, a reader rejects it, and finds no
    // flat CID under it.
    for (profile, content) in [(q, a), (p, b)] {
        let checked = file::verify(&*cas, profile, content);
        let named = file::flat(&*cas, profile, content);
        if alike {
            checked.unwrap();
            prop_assert_eq!(named.unwrap(), flat);
        } else {
            let rejected =
                |error: &Error| matches!(error, Error::Entry { .. } | Error::Malformed { .. });
            prop_assert!(checked.as_ref().is_err_and(rejected), "{:?}", checked);
            prop_assert!(named.as_ref().is_err_and(rejected), "{:?}", named);
        }
    }

    // A flat block is brought in under each profile, once the store has
    // it: as one block, it is there only if a profile holds the file in
    // one chunk.
    let whole = Cid::<Bdasl>::from(flat);
    let there = cas.has(&whole.into()).unwrap();
    prop_assert_eq!(there, bytes.len() <= chunk(ours).max(chunk(theirs)));
    if !there {
        let absent = file::import_flat(&*cas, p, flat);
        prop_assert!(
            matches!(absent, Err(Error::Missing { cid }) if cid == whole),
            "{:?}",
            absent
        );
    }
    let _: Cid32 = cas.put(Bytes::copy_from_slice(bytes)).unwrap();
    prop_assert_eq!(file::import_flat(&*cas, p, flat).unwrap(), a);
    prop_assert_eq!(file::import_flat(&*cas, q, flat).unwrap(), b);
    Ok(())
}

/// An observation of the path view (SPEC 6) without its content link:
/// what the trees of one model have in common under any two profiles.
#[derive(Debug, PartialEq)]
enum Seen {
    File { executable: bool, size: u64 },
    Symlink(Bytes),
    Directory,
}

fn unlinked(view: &[(Path, Entry)]) -> Vec<(Path, Seen)> {
    let seen = |entry: &Entry| match entry {
        Entry::File {
            executable,
            content,
        } => Seen::File {
            executable: *executable,
            size: content.size,
        },
        Entry::Symlink { target } => Seen::Symlink(target.clone()),
        Entry::Directory { .. } => Seen::Directory,
    };
    let view = view.iter();
    view.map(|(at, entry)| (at.clone(), seen(entry))).collect()
}

/// Whether every file of `dir` has one layout under both profiles.
fn laid_out_alike(dir: &Dir, ours: Params, theirs: Params) -> bool {
    view(dir).into_iter().all(|(_, node)| match node {
        Node::File { bytes, .. } => layout(ours, bytes.len()) == layout(theirs, bytes.len()),
        _ => true,
    })
}

proptest! {
    #![proptest_config(config(96))]

    /// Flat identity (SPEC 4.4): the flat CID of a file's bytes is the raw
    /// CID of the byte stream, the same under every profile, and found by
    /// reading the bytes under the content link. The content link is the
    /// flat CID when the file is one chunk and a manifest otherwise, so two
    /// profiles give the bytes two content links unless they give them one
    /// layout. Cutting the file again for the other profile, and bringing
    /// in the flat block, give the content of that profile.
    #[test]
    fn a_flat_cid_names_the_bytes_under_every_profile(
        generated in arb::content(),
        (cut, seed, pattern) in (any::<Index>(), 0..3u8, 0..3u8),
        (ours, theirs) in arb::profiles(),
    ) {
        let sizes = [cutoffs(ours), cutoffs(theirs)].concat();
        let at_a_cut = arb::filled(*cut.get(&sizes), seed, pattern);
        flat_identity(&generated, ours, theirs)?;
        flat_identity(&at_a_cut, ours, theirs)?;
    }

    /// Flat identity for trees (SPEC 2, 4.4, 6 and 10): the trees of one
    /// model under two profiles have the same path view but for the
    /// content links, and the same flat CID file by file. A directory does
    /// not embed its profile, so two directories have one root exactly
    /// when every file under them has one layout under both profiles, and
    /// only then is the tree of one profile a valid tree of the other.
    /// Cutting every file again moves a tree to the other profile.
    #[test]
    fn trees_of_two_profiles_differ_in_content_links_only(
        dir in arb::tree(),
        (ours, theirs) in arb::profiles(),
    ) {
        let (here, there) = (Host::new(ours), Host::new(theirs));
        let (p, q) = (ours.profile(), theirs.profile());
        let (t, u) = (here.tree(&dir), there.tree(&dir));
        let (mine, yours) = (walk(&t).unwrap(), walk(&u).unwrap());
        prop_assert_eq!(unlinked(&mine), unlinked(&yours));
        prop_assert_eq!(unlinked(&mine), unlinked(&Spec::view_of(ours, &dir)));

        for ((at, mine), (_, yours)) in mine.iter().zip(&yours) {
            match (mine, yours, lookup(&dir, &names(at))) {
                (Entry::File { content: a, .. }, Entry::File { content: b, .. }, Some(Node::File { bytes, .. })) => {
                    let flat = flat_cid(bytes);
                    prop_assert_eq!(file::flat(&*here.cas, p, *a).unwrap(), flat, "{}", at);
                    prop_assert_eq!(file::flat(&*there.cas, q, *b).unwrap(), flat, "{}", at);
                    let alike = layout(ours, bytes.len()) == layout(theirs, bytes.len());
                    prop_assert_eq!(a.link == b.link, alike, "{}", at);
                }
                (Entry::Directory { root: a }, Entry::Directory { root: b }, Some(Node::Dir(below))) => {
                    prop_assert_eq!(a == b, laid_out_alike(below, ours, theirs), "{}", at);
                }
                (Entry::Symlink { .. }, Entry::Symlink { .. }, Some(Node::Symlink(_))) => {}
                other => prop_assert!(false, "{:?} at {}", other, at),
            }
        }
        let alike = laid_out_alike(&dir, ours, theirs);
        prop_assert_eq!(t.root() == u.root(), alike);

        // SPEC 2: the reader of a tree must know its profile. Read under
        // the other, the tree is valid only if it is that profile's too.
        let misread = Tree::open(here.cas.clone(), q, t.root()).verify();
        match &misread {
            Ok(()) => prop_assert!(alike),
            Err(Error::MalformedEntry { .. } | Error::Malformed { .. }) => prop_assert!(!alike),
            Err(other) => prop_assert!(false, "{:?}", other),
        }

        // SPEC 4.4: moving the tree to the other profile reads the bytes of
        // each file and cuts them again. Nothing else changes.
        let entries = leaves(&dir).into_iter().map(|(names, _)| {
            let at = path(&names);
            let entry = match t.lookup(&at).unwrap().unwrap() {
                Entry::File { executable, content } => {
                    let content = file::rechunk(&*here.cas, p, content, q).unwrap();
                    Entry::File { executable, content }
                }
                other => other,
            };
            (at, entry)
        });
        let moved = Tree::build(here.cas.clone(), q, entries.collect::<Vec<_>>()).unwrap();
        prop_assert_eq!(moved.root(), u.root());
        moved.verify().unwrap();
    }
}

// Projection: what a destination cannot hold of a tree (SPEC 5.3, and the
// documentation of `project`).

/// What a destination holds: the fields of [`Destination`], with the one
/// rule for comparing names that is tested here in place of a function:
/// names that differ only in the case of their ASCII letters are one name.
#[derive(Clone, Debug)]
struct Limits {
    max_name: Option<usize>,
    max_path: Option<usize>,
    utf8_names: bool,
    forbidden: &'static [u8],
    empty_directories: bool,
    symlinks: bool,
    executable_bit: bool,
    fold: bool,
}

/// A name as a destination that ignores the case of ASCII letters has it.
fn lower(name: &[u8]) -> Vec<u8> {
    name.to_ascii_lowercase()
}

impl Limits {
    /// The usual limits of a POSIX file system: what `Destination::POSIX`
    /// is documented to be.
    const POSIX: Limits = Limits {
        max_name: Some(255),
        max_path: Some(4095),
        utf8_names: false,
        forbidden: &[],
        empty_directories: true,
        symlinks: true,
        executable_bit: true,
        fold: false,
    };

    fn destination(&self) -> Destination {
        Destination {
            max_name: self.max_name,
            max_path: self.max_path,
            utf8_names: self.utf8_names,
            forbidden: self.forbidden,
            empty_directories: self.empty_directories,
            symlinks: self.symlinks,
            executable_bit: self.executable_bit,
            fold: self.fold.then_some(lower),
        }
    }
}

/// Sets of bytes that a destination may forbid in names: none, the
/// neighbours of `/`, letters of either case, the least and the greatest
/// byte of a name, and those that Windows forbids.
const FORBIDDEN: &[&[u8]] = &[b"", b".", b"-.", b"ab", b"A", b"\x01\xff", b"<>:\"|?*\\"];

fn limits() -> impl Strategy<Value = Limits> {
    let max_name = prop_oneof![
        3 => Just(None),
        2 => (0..5usize).prop_map(Some),
        1 => (254..=255usize).prop_map(Some),
    ];
    let max_path = prop_oneof![
        3 => Just(None),
        3 => (0..12usize).prop_map(Some),
        1 => (250..520usize).prop_map(Some),
        1 => (4090..4100usize).prop_map(Some),
    ];
    let names = (max_name, max_path, any::<bool>(), select(FORBIDDEN));
    let kinds = any::<(bool, bool, bool, bool)>();
    let mixed = (names, kinds).prop_map(|(names, kinds)| Limits {
        max_name: names.0,
        max_path: names.1,
        utf8_names: names.2,
        forbidden: names.3,
        empty_directories: kinds.0,
        symlinks: kinds.1,
        executable_bit: kinds.2,
        fold: kinds.3,
    });
    prop_oneof![8 => mixed, 1 => Just(Limits::POSIX)]
}

/// What `to` refuses of the tree `dir`, as the documentation of `project`
/// has it: each path at which it refuses something, in path order, with
/// all that it refuses there.
fn refused(dir: &Dir, to: &Limits) -> Vec<(Names, Vec<project::Refusal>)> {
    use project::Refusal;
    fn visit(dir: &Dir, prefix: &[Name], to: &Limits, all: &mut Vec<(Names, Vec<Refusal>)>) {
        // The names of this directory as the destination has them. The
        // first to come, in bytewise order, holds a name there, and those
        // that come after collide with it.
        let mut held: BTreeMap<Name, &Name> = BTreeMap::new();
        for (name, node) in dir {
            let at = [prefix, std::slice::from_ref(name)].concat();
            // One byte between the names of a path.
            let length = at.iter().map(Vec::len).sum::<usize>() + at.len() - 1;
            let mut refusals = Vec::new();
            if let Some(limit) = to.max_name.filter(|&limit| name.len() > limit) {
                refusals.push(Refusal::NameTooLong { limit });
            }
            if let Some(limit) = to.max_path.filter(|&limit| length > limit) {
                refusals.push(Refusal::PathTooLong { limit });
            }
            if to.utf8_names && String::from_utf8(name.clone()).is_err() {
                refusals.push(Refusal::NameNotUtf8);
            }
            if let Some(&byte) = name.iter().find(|byte| to.forbidden.contains(byte)) {
                refusals.push(Refusal::ForbiddenByte { byte });
            }
            if to.fold {
                match held.get(&lower(name)) {
                    Some(&first) => refusals.push(Refusal::Collision {
                        with: first.clone().into(),
                    }),
                    None => drop(held.insert(lower(name), name)),
                }
            }
            match node {
                Node::Dir(below) if below.is_empty() && !to.empty_directories => {
                    refusals.push(Refusal::EmptyDirectory);
                }
                Node::Symlink(_) if !to.symlinks => refusals.push(Refusal::Symlink),
                Node::File {
                    executable: true, ..
                } if !to.executable_bit => refusals.push(Refusal::Executable),
                _ => {}
            }
            if !refusals.is_empty() {
                all.push((at.clone(), refusals));
            }
            if let Node::Dir(below) = node {
                visit(below, &at, to, all);
            }
        }
    }
    let mut all = Vec::new();
    visit(dir, &[], to, &mut all);
    all
}

/// Refusals as they are yielded, gathered by path. The documentation
/// gives the order of the paths, and not that of the refusals at one path,
/// which are put in an order of their own here.
fn gathered(refusals: &[(Path, project::Refusal)]) -> Vec<(Names, Vec<project::Refusal>)> {
    let mut all: Vec<(Names, Vec<project::Refusal>)> = Vec::new();
    for (at, refusal) in refusals {
        let at = names(at);
        match all.last_mut() {
            Some((last, at_last)) if *last == at => at_last.push(refusal.clone()),
            _ => all.push((at, vec![refusal.clone()])),
        }
    }
    for (_, refusals) in &mut all {
        refusals.sort_by_key(|refusal| format!("{refusal:?}"));
    }
    all
}

/// `name` with the ASCII letters that `mask` picks in the other case.
fn recased(name: &[u8], mask: u8) -> Name {
    let mut letters = 0;
    let recase = |&byte: &u8| {
        if !byte.is_ascii_alphabetic() {
            return byte;
        }
        letters += 1;
        match mask >> ((letters - 1) % 8) & 1 {
            0 => byte,
            _ => byte ^ 0x20,
        }
    };
    name.iter().map(recase).collect()
}

/// The path of a directory that POSIX just holds: sixteen names of 255
/// bytes are 4095 bytes with the bytes between them. Whatever is in the
/// directory has a longer path.
fn longest() -> Names {
    vec![vec![b'q'; MAX_NAME]; 16]
}

/// A directory with an entry of each kind, to go at [`longest`].
fn beyond() -> Dir {
    let executable = Node::File {
        executable: true,
        bytes: b"#!".to_vec(),
    };
    Dir::from([
        (
            b"d".to_vec(),
            Node::Dir(Dir::from([(b"x".to_vec(), file(b'x', 1))])),
        ),
        (b"e".to_vec(), empty()),
        (b"f".to_vec(), executable),
        (b"l".to_vec(), Node::Symlink(b"f".to_vec())),
    ])
}

/// A tree to write out, and whether it holds [`beyond`] at [`longest`]. It
/// has names that differ from another name of their directory only in
/// case: each such name holds what the other holds, or a file, a link or an
/// empty directory.
fn outgoing() -> impl Strategy<Value = (Dir, bool)> {
    let variant = (any::<Index>(), any::<u8>(), prop::option::of(arb::leaf()));
    let variants = prop::collection::vec(variant, 0..6);
    let parts = (arb::tree(), variants, prop::bool::weighted(0.25));
    parts.prop_map(|(mut dir, variants, deep)| {
        for (beside, mask, leaf) in variants {
            let Some(at) = pick(&beside, &paths(&dir)) else {
                continue;
            };
            let (name, parent) = at.split_last().unwrap();
            let node = leaf.unwrap_or_else(|| lookup(&dir, &at).unwrap().clone());
            // One name in another case, or two of them: with the name
            // itself, three names that are one name where case is ignored.
            let masks = [Some(mask | 1), (mask >= 128).then_some(mask | 2)];
            for other in masks.into_iter().flatten() {
                put(
                    &mut dir,
                    &[parent, &[recased(name, other)]].concat(),
                    node.clone(),
                );
            }
        }
        if deep {
            put(&mut dir, &longest(), Node::Dir(beyond()));
        }
        (dir, deep)
    })
}

/// All of the refusals of `to` for `tree`, as they are yielded, and the
/// error that ended them, if one did. After an error there is nothing more.
fn refusals(tree: &Tree, to: &Destination) -> (Vec<(Path, project::Refusal)>, Option<Error>) {
    let mut refusals = match project::refusals(tree, to) {
        Ok(refusals) => refusals,
        Err(error) => return (Vec::new(), Some(error)),
    };
    let mut listed = Vec::new();
    while let Some(refusal) = refusals.next() {
        match refusal {
            Ok(refusal) => listed.push(refusal),
            Err(error) => {
                assert!(refusals.next().is_none(), "a refusal after {error:?}");
                return (listed, Some(error));
            }
        }
    }
    (listed, None)
}

proptest! {
    #![proptest_config(config(96))]

    /// Projection (SPEC 5.3 and the documentation of `project`): a
    /// destination refuses exactly what the model says it cannot hold of a
    /// tree, each refusal at its path, in path order: a name or a path over
    /// its limits, a name that is not UTF-8 or holds a byte it forbids, a
    /// name that another name of the directory already is there, an empty
    /// directory, a symbolic link, an executable bit. `check` fails with
    /// the first. Nothing is written and no file is read; a directory that
    /// cannot be read ends the refusals with its error. A POSIX
    /// destination refuses nothing but paths over 4095 bytes.
    #[test]
    fn a_destination_refuses_what_it_cannot_hold(
        (dir, deep) in outgoing(),
        limits in limits(),
        lost in any::<Index>(),
        params in arb::params(),
    ) {
        let shelf = Arc::new(Shelf::default());
        let host = Host { cas: shelf.clone(), params };
        let (root, to) = (host.tree(&dir).root(), limits.destination());
        let mut spec = Spec::new(params);
        prop_assert_eq!(spec.root(&dir), root);
        let directories: BTreeSet<Blake3> = spec.nodes.iter().copied().map(digest).collect();

        // The refusals are those of the model, path by path, in path
        // order. Nothing is written, and no file is read.
        let (before, _) = (shelf.stored(), shelf.reads());
        let (listed, failure) = refusals(&host.open(root), &to);
        prop_assert!(failure.is_none(), "{:?}", failure);
        prop_assert_eq!(gathered(&listed), gathered(&listing(&refused(&dir, &limits))));
        prop_assert!(listed.is_sorted_by(|a, b| a.0 <= b.0));
        prop_assert_eq!(shelf.stored(), before);
        let read = shelf.reads();
        prop_assert!(read.is_subset(&directories), "read {:?}", read.difference(&directories));

        // `check` fails with the first of them.
        let checked = project::check(&host.open(root), &to);
        match (&checked, listed.first()) {
            (Ok(()), None) => {}
            (Err(Error::Unrepresentable { path, refusal }), Some(first)) => {
                prop_assert_eq!(&(path.clone(), refusal.clone()), first);
            }
            _ => prop_assert!(false, "{:?}, where the first refusal is {:?}", checked, listed.first()),
        }

        // A POSIX file system holds all but the paths over 4095 bytes,
        // which are those under the longest directory.
        let over = refused(&dir, &Limits::POSIX);
        let long = listing(&over);
        let limit = project::Refusal::PathTooLong { limit: 4095 };
        let over_the_limit = |(at, refusal): &(Path, project::Refusal)| at.key().len() > 4095 && *refusal == limit;
        prop_assert!(long.iter().all(over_the_limit), "{:?}", long);
        let too_long = |names: &Names| key(names).len() > 4095;
        prop_assert_eq!(long.len(), paths(&dir).iter().filter(|names| too_long(names)).count());
        prop_assert_eq!(long.len(), if deep { 5 } else { 0 });
        let (listed_posix, failure) = refusals(&host.open(root), &Destination::POSIX);
        prop_assert!(failure.is_none(), "{:?}", failure);
        prop_assert_eq!(&listed_posix, &long);
        let checked = project::check(&host.open(root), &Destination::POSIX);
        match (&checked, long.first()) {
            (Ok(()), None) => {}
            (Err(Error::Unrepresentable { path, refusal }), Some(first)) => {
                prop_assert_eq!(&(path.clone(), refusal.clone()), first);
            }
            _ => prop_assert!(false, "{:?}, where the first refusal is {:?}", checked, long.first()),
        }

        // Without a node of a directory, the refusals end with the error
        // that names it, after those that come before it; and `check` gives
        // the first refusal if there is one before it, and the error if not.
        let nodes: Vec<Cid<Bdasl>> = spec.nodes.iter().copied().collect();
        let lost = *lost.get(&nodes);
        let lossy = Host { cas: shelf.without(lost), params };
        let (some, failure) = refusals(&lossy.open(root), &to);
        let named = failure.as_ref().and_then(Error::missing_block);
        prop_assert_eq!(named, Some(lost), "{:?}", failure);
        prop_assert!(listed.starts_with(&some), "{:?} are not the first of {:?}", some, listed);
        let checked = project::check(&lossy.open(root), &to);
        match (&checked, some.first()) {
            (Err(Error::Unrepresentable { path, refusal }), Some(first)) => {
                prop_assert_eq!(&(path.clone(), refusal.clone()), first);
            }
            (Err(error), None) => prop_assert_eq!(error.missing_block(), Some(lost)),
            _ => prop_assert!(false, "{:?}, where the first refusal is {:?}", checked, some.first()),
        }
    }
}

/// The refusals of the model as the crate yields them: one for each path
/// and refusal.
fn listing(refused: &[(Names, Vec<project::Refusal>)]) -> Vec<(Path, project::Refusal)> {
    let each = |(names, refusals): &(Names, Vec<project::Refusal>)| {
        let at = path(names);
        let refusals = refusals.clone().into_iter();
        refusals.map(move |refusal| (at.clone(), refusal))
    };
    refused.iter().flat_map(each).collect()
}

// Named cases, and what the generators make.

/// SPEC 1.1 and 4.5: every link of this format is a BLAKE3 CID, and the
/// codec tells the two kinds of content link apart. A CID under another
/// hash function is neither kind, so an entry cannot be made with one, and
/// an entry that is read with one is rejected.
#[test]
fn foreign_links_are_not_content_links() {
    let raw = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"bytes");
    let record = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"bytes");
    let (flat, manifest) = (flat_cid(b"bytes"), ManifestCid::new(record).unwrap());
    assert_eq!(FileLink::try_from(raw).unwrap(), FileLink::Flat(flat));
    assert_eq!(
        FileLink::try_from(record).unwrap(),
        FileLink::Manifest(manifest)
    );
    assert_eq!(
        (FileLink::from(flat).cid(), FileLink::from(manifest).cid()),
        (raw, record)
    );
    assert_eq!(
        (
            FileLink::from(flat).as_flat(),
            FileLink::from(flat).as_manifest()
        ),
        (Some(flat), None)
    );
    assert_eq!(FileLink::from(manifest).as_manifest(), Some(manifest));
    assert_eq!(
        (manifest.cid(), manifest.to_string()),
        (record, record.to_string())
    );
    assert!(matches!(ManifestCid::new(raw), Err(Error::Entry { .. })));

    for codec in [Codec::Raw, Codec::Drisl] {
        let sha = Cid::<Bdasl>::of(codec, HashFn::Sha256, b"bytes");
        assert!(matches!(FileLink::try_from(sha), Err(Error::Entry { .. })));
        assert!(matches!(ManifestCid::new(sha), Err(Error::Entry { .. })));
        for (params, kind, size) in [
            (SMALL, 0, 0),
            (SMALL, 1, 1),
            (LEAST, 0, 2),
            (CANDIDATE, 1, 1 << 21),
        ] {
            let entry = [Value::Integer(kind), Value::Link(sha), Value::Integer(size)];
            let read = Entry::from_value(params.profile(), &Value::List(entry.to_vec()));
            assert!(matches!(read, Err(Error::Entry { .. })), "{read:?}");
        }
    }
}

/// `closure::shape` reads a delta record under a profile: a record of
/// another profile of the family is a mismatch, and one whose profile ID
/// this crate does not read is unsupported.
#[test]
fn the_shape_of_a_delta_of_another_profile_is_a_mismatch() {
    let host = Host::new(SMALL);
    let (t, u) = (host.tree(&Dir::new()), host.tree(&fixture()));
    let (cid, delta) = diff(&t, &u).unwrap();
    let ours = closure::shape(SMALL.profile(), cid, &delta.encode()).unwrap();
    assert_eq!(ours.0, Kind::Delta);
    let theirs = closure::shape(CANDIDATE.profile(), cid, &delta.encode());
    assert!(
        matches!(theirs, Err(Error::ProfileMismatch { expected, found })
            if expected == CANDIDATE.profile() && found == SMALL.profile()),
        "{theirs:?}"
    );
    // The same record with the ID of a generation this crate does not read.
    let Value::Map(mut fields) = Value::decode(&delta.encode()).unwrap() else {
        panic!("a delta record is a map");
    };
    let other = Value::String("vc.cov.fs.x2.source.c4.f2".to_owned());
    fields.insert("profile".to_owned(), other);
    let bytes = Value::Map(fields).encode().unwrap();
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    let unknown = closure::shape(SMALL.profile(), cid, &bytes);
    assert!(
        matches!(unknown, Err(Error::Unsupported { .. })),
        "{unknown:?}"
    );
}

/// One value of a strategy, from the fixed stream of `runner`.
fn draw<S: Strategy>(strategy: &S, runner: &mut proptest::test_runner::TestRunner) -> S::Value {
    use proptest::strategy::ValueTree;
    strategy.new_tree(runner).unwrap().current()
}

/// A census of what the generators make, over cases from a fixed stream. A
/// property says nothing about a case that never comes up, so each kind of
/// case that the properties above are about is counted here, and has to
/// come up. The counts are printed, for `--nocapture`.
#[test]
fn zz_stats() {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let mut census: BTreeMap<&str, usize> = BTreeMap::new();
    let mut count = |what: &'static str, found: bool| {
        *census.entry(what).or_default() += usize::from(found);
    };
    let cases = 300;

    // Trees (SPEC 3 to 6), under the profile of 16-byte chunks.
    for _ in 0..cases {
        let dir = draw(&arb::tree(), &mut runner);
        let all = view(&dir);
        count("an empty tree", all.is_empty());
        count(
            "a path of four names",
            all.iter().any(|(at, _)| at.len() == 4),
        );
        let named = |is: &dyn Fn(&[u8]) -> bool| all.iter().any(|(at, _)| is(&at[at.len() - 1]));
        count(
            "a name that is not UTF-8",
            named(&|name| std::str::from_utf8(name).is_err()),
        );
        count("a name of 255 bytes", named(&|name| name.len() == MAX_NAME));
        let sized = |is: &dyn Fn(usize) -> bool| {
            let is = |node: &Node| matches!(node, Node::File { bytes, .. } if is(bytes.len()));
            all.iter().any(|(_, node)| is(node))
        };
        count("an empty file", sized(&|size| size == 0));
        count("a file of one full chunk", sized(&|size| size == 16));
        count(
            "a file with an index of one node",
            sized(&|size| layout(SMALL, size).1.len() == 1),
        );
        count(
            "a file with an index of three levels",
            sized(&|size| layout(SMALL, size).1.len() == 3),
        );
        let any = |is: &dyn Fn(&Node) -> bool| all.iter().any(|(_, node)| is(node));
        count(
            "an executable file",
            any(&|node| {
                matches!(
                    node,
                    Node::File {
                        executable: true,
                        ..
                    }
                )
            }),
        );
        count(
            "a symbolic link",
            any(&|node| matches!(node, Node::Symlink(_))),
        );
        count(
            "a link target of 4095 bytes",
            any(&|node| matches!(node, Node::Symlink(target) if target.len() == MAX_TARGET)),
        );
        count(
            "an empty directory",
            any(&|node| matches!(node, Node::Dir(dir) if dir.is_empty())),
        );
        count(
            "a directory of several map nodes",
            any(&|node| matches!(node, Node::Dir(dir) if nodes_of(SMALL, dir).len() > 1)),
        );
        let deep = |dir: &Dir| dir.len() > 8 && levels_of(SMALL, dir).len() >= 3;
        count(
            "a directory whose map has three levels or more",
            any(&|node| matches!(node, Node::Dir(dir) if deep(dir))),
        );
    }

    // Pairs of trees, and the canonical changes between them (SPEC 8.3).
    for _ in 0..cases {
        let (basis, result) = draw(&arb::pair(), &mut runner);
        let edits = changes(&basis, &result);
        count("a pair of equal trees", basis == result);
        count("a pair with one edit", edits.len() == 1);
        count("a pair with ten edits or more", edits.len() >= 10);
        let any = |is: &dyn Fn(&Names, &Option<Node>) -> bool| {
            edits.iter().any(|(at, edit)| is(at, edit))
        };
        count(
            "a removal of a directory",
            any(&|at, edit| edit.is_none() && is_dir(lookup(&basis, at))),
        );
        count(
            "an added directory with entries",
            any(&|at, edit| {
                matches!(edit, Some(Node::Dir(dir)) if !dir.is_empty())
                    && lookup(&basis, at).is_none()
            }),
        );
        count(
            "a directory in place of a file or a link",
            any(&|at, edit| is_dir(edit.as_ref()) && lookup(&basis, at).is_some()),
        );
        count(
            "a file or a link in place of a directory",
            any(&|at, edit| {
                edit.as_ref().is_some_and(|node| !is_dir(Some(node))) && is_dir(lookup(&basis, at))
            }),
        );
        count(
            "an edit under three directories",
            any(&|at, _| at.len() == 4),
        );
    }

    // Twins: files that hold the bytes of a record of their tree (SPEC 4.5).
    for _ in 0..cases / 2 {
        let pair = draw(&arb::pair(), &mut runner);
        let (twin, flags) = (
            draw(&twin(), &mut runner),
            draw(&any::<(bool, bool)>(), &mut runner),
        );
        let params = draw(&roomy(), &mut runner);
        let (basis, result, _, record) = doubled(params, pair, &twin, flags);
        let (mut held, mut made) = (Spec::new(params), Spec::new(params));
        held.root(&basis);
        let root = made.root(&result);
        let block = record.with_codec(Codec::Raw);
        let one = made.blocks.contains_key(&block);
        count(
            "a twin of a directory's node, of one chunk",
            one && made.nodes.contains(&record),
        );
        count(
            "a twin of an index node, of one chunk",
            one && !made.nodes.contains(&record),
        );
        count("a twin of several chunks", !one);
        let order = reach(&made.blocks, root, &|_| false);
        let place = |cid| order.iter().position(|reached| *reached == cid);
        count(
            "a twin that a walk reaches before its record",
            one && place(block) < place(record),
        );
        count(
            "a twin that a walk reaches after its record",
            one && place(block) > place(record),
        );
        let new = !held.blocks.contains_key(&record);
        count(
            "a basis with the bytes of a record that is new",
            one && new && held.blocks.contains_key(&block),
        );
        count(
            "a twin and a record that are both new",
            one && new && !held.blocks.contains_key(&block),
        );
        count("a twin of a record that the basis has", one && !new);
    }

    // Destinations, and what they refuse (the documentation of `project`).
    for _ in 0..cases {
        let ((dir, deep), limits) = (draw(&outgoing(), &mut runner), draw(&limits(), &mut runner));
        let refused = refused(&dir, &limits);
        let any = |is: &dyn Fn(&project::Refusal) -> bool| {
            refused.iter().any(|(_, refusals)| refusals.iter().any(is))
        };
        use project::Refusal;
        count(
            "a name over the limit",
            any(&|refusal| matches!(refusal, Refusal::NameTooLong { .. })),
        );
        count(
            "a path over the limit",
            any(&|refusal| matches!(refusal, Refusal::PathTooLong { .. })),
        );
        count(
            "a refused name that is not UTF-8",
            any(&|refusal| *refusal == Refusal::NameNotUtf8),
        );
        count(
            "a forbidden byte",
            any(&|refusal| matches!(refusal, Refusal::ForbiddenByte { .. })),
        );
        count(
            "a collision",
            any(&|refusal| matches!(refusal, Refusal::Collision { .. })),
        );
        count(
            "a refused empty directory",
            any(&|refusal| *refusal == Refusal::EmptyDirectory),
        );
        count(
            "a refused symbolic link",
            any(&|refusal| *refusal == Refusal::Symlink),
        );
        count(
            "a refused executable bit",
            any(&|refusal| *refusal == Refusal::Executable),
        );
        count(
            "a path with three refusals",
            refused.iter().any(|(_, refusals)| refusals.len() >= 3),
        );
        count(
            "a destination that holds the whole tree",
            refused.is_empty() && !dir.is_empty(),
        );
        count("a tree with a path over 4095 bytes", deep);
        // Three names that are one name there: the third collides with the
        // first, and has the second between them.
        let third = refused.iter().any(|(at, refusals)| {
            let (name, parent) = at.split_last().unwrap();
            let same = |other: &&Name| *other < name && lower(other) == lower(name);
            let earlier = directory(&dir, parent).keys().filter(same).count();
            earlier >= 2
                && refusals
                    .iter()
                    .any(|refusal| matches!(refusal, Refusal::Collision { .. }))
        });
        count("three names that are one name there", third);
    }

    // Two profiles for one file (SPEC 4.4).
    for _ in 0..cases {
        let (ours, theirs) = draw(&arb::profiles(), &mut runner);
        let cut = draw(&any::<Index>(), &mut runner);
        let sizes = [cutoffs(ours), cutoffs(theirs)].concat();
        for size in [draw(&arb::content(), &mut runner).len(), *cut.get(&sizes)] {
            let chunk = |params: Params| 1usize << params.chunk_bits;
            let (one, other) = (size <= chunk(ours), size <= chunk(theirs));
            let alike = layout(ours, size) == layout(theirs, size);
            count("one chunk under both profiles", one && other);
            count("a flat link and a manifest", one != other);
            count("two manifests for one file", !one && !other && !alike);
            count("one manifest under two profiles", !one && !other && alike);
            count(
                "an index of three levels or more",
                layout(ours, size).1.len() >= 3,
            );
        }
    }

    for (what, found) in &census {
        eprintln!("{found:5} with {what}");
    }
    let never: Vec<&str> = census
        .iter()
        .filter(|(_, found)| **found == 0)
        .map(|(what, _)| *what)
        .collect();
    assert!(never.is_empty(), "no case with {never:?}");
}

/// The first failure of [`a_copy_takes_no_record_on_trust`], kept by name:
/// under the candidate profile, a file whose content is the node of a
/// directory beside it. A copy that took a record that the target has for
/// proof of what the record links to lost the directory when the file came
/// first, and brought the node's bytes to the target as a raw block
/// (SPEC 11). The same through a delta, to a replica that has the file and
/// gets the directory.
#[test]
fn zz_codec_copy() {
    let params = CANDIDATE;
    let inner = Dir::from([(b"g".to_vec(), file(b'g', 9))]);
    let (root, map) = map_of(params, &inner);
    let twin = Node::File {
        executable: false,
        bytes: map.blocks[&root].clone(),
    };
    // The file before the directory, and after it.
    for name in [&b"a"[..], b"z"] {
        let dir = Dir::from([
            (name.to_vec(), twin.clone()),
            (b"d".to_vec(), Node::Dir(inner.clone())),
        ]);
        let (source, replica) = (Host::new(params), Host::new(params));
        let tree = source.tree(&dir);
        let copied = closure::copy(&*source.cas, &*replica.cas, [tree.root()]).unwrap();
        // The root, the node of `d`, which is the block of the file too,
        // and the file in `d`.
        assert_eq!(copied.blocks, 3);
        replica.intact(&replica.open(tree.root()), &dir);
    }

    let basis = Dir::from([(b"a".to_vec(), twin)]);
    let mut result = basis.clone();
    result.insert(b"d".to_vec(), Node::Dir(inner));
    let (source, replica) = (Host::new(params), Host::new(params));
    let (t, u) = (source.tree(&basis), source.tree(&result));
    let (cid, delta) = diff(&t, &u).unwrap();
    closure::copy(&*source.cas, &*replica.cas, [t.root()]).unwrap();
    // The change map, the file in `d` and the record. The replica has the
    // bytes of the node of `d`, and gets what the node links to all the same.
    let sent = closure::delta_transfer(&*source.cas, &*replica.cas, cid).unwrap();
    assert_eq!(sent.blocks, 3);
    let replayed = apply(&replica.open(t.root()), &delta).unwrap();
    assert_eq!(replayed.root(), u.root());
    replica.intact(&replayed, &result);
}

/// Canonicity (law 6, SPEC 5.2) where it is hardest to keep: in a directory
/// whose map has four levels of nodes, each of two items. Removing a name
/// that ends a node joins two nodes, at one level or at several, and
/// putting it back cuts them again; every such edit gives the root that the
/// specification gives the directory it makes.
#[test]
fn zz_knots() {
    // The names are cut where the documentation of [`KNOTS`] says.
    let knots = |level: u8| -> Vec<&str> {
        let ended = KNOTS.iter().filter(|name| ends(level, name.as_bytes()));
        ended.copied().collect()
    };
    assert_eq!(knots(0), ["k0x", "k20", "kc8", "kde", "kez", "kmp"]);
    assert_eq!(knots(1), ["k2", "kcx", "kjd"]);
    assert_eq!(knots(2), ["k6e"]);
    // So the map has seven leaves under four, two and one branches.
    let whole = knotted(&[]);
    assert_eq!(levels_of(SMALL, &whole), [1, 2, 4, 7]);

    for params in [SMALL, CANDIDATE] {
        let host = Host::new(params);
        let tree = host.tree(&whole);
        check_reads(&host, &tree, &whole, &[], 3);
        let at = |name: &str| Path::parse(name).unwrap();
        let root = |but: &[&str]| Spec::root_of(params, &knotted(but));
        // One name less, and back; two names less, at once and in turn,
        // and back.
        for (i, first) in KNOTS.iter().enumerate() {
            let less = tree.remove(&at(first)).unwrap();
            assert_eq!(less.root(), root(&[first]), "without {first}");
            let back = less
                .insert(&at(first), host.entry(&whole[first.as_bytes()]))
                .unwrap();
            assert_eq!(back.root(), tree.root(), "with {first} again");
            for second in &KNOTS[i + 1..] {
                let both = tree.edit([(at(first), None), (at(second), None)]).unwrap();
                assert_eq!(
                    both.root(),
                    root(&[first, second]),
                    "without {first} and {second}"
                );
                assert_eq!(less.remove(&at(second)).unwrap().root(), both.root());
                let entries = [first, second]
                    .map(|name| (at(name), Some(host.entry(&whole[name.as_bytes()]))));
                assert_eq!(
                    both.edit(entries).unwrap().root(),
                    tree.root(),
                    "with {first} and {second} again"
                );
                // The delta between the two is replayed onto the same
                // nodes (law 1), and back (law 4).
                let (_, forth) = diff(&tree, &both).unwrap();
                assert_eq!(apply(&tree, &forth).unwrap().root(), both.root());
                let (_, back) = diff(&both, &tree).unwrap();
                assert_eq!(apply(&both, &back).unwrap().root(), tree.root());
            }
        }
        // Names between the knots, and around them.
        let mut grown = (tree.clone(), whole.clone());
        for name in [
            "k", "k0", "k0y", "k21", "k6", "kc9", "kd", "kdz", "kmo", "kz", "j", "l",
        ] {
            let node = file(b'+', 1);
            grown.0 = grown.0.insert(&at(name), host.entry(&node)).unwrap();
            grown.1.insert(name.as_bytes().to_vec(), node);
            assert_eq!(
                grown.0.root(),
                Spec::root_of(params, &grown.1),
                "with {name}"
            );
        }
        host.intact(&grown.0, &grown.1);
        host.intact(&tree, &whole);
    }
}
