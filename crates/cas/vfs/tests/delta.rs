//! Deltas on hand-picked cases: the record's bytes, the canonical edits of
//! each kind of change, composition, and what a replica needs to replay
//! one. `tests/laws.rs` covers the laws with generated trees, and
//! `tests/invalid.rs` what replay rejects.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_cas_vfs::{
    Delta, Entry, Error, Path, Profile, Tree, apply, closure, compose, diff, file,
};
use covalence_lib_cid::{Bdasl, Cid, Cid32, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

const PROFILE: Profile = Profile::CANDIDATE;

fn path(text: &str) -> Path {
    Path::parse(text).unwrap()
}

fn store() -> (Arc<dyn Cas>, Tree) {
    let cas = MemoryCas::default().into_dyn();
    let tree = Tree::empty(cas.clone(), PROFILE).unwrap();
    (cas, tree)
}

/// A tree with the files `paths`, each holding its own path.
fn tree_of(tree: &Tree, paths: &[&str]) -> Tree {
    paths.iter().fold(tree.clone(), |tree, text| {
        tree.write(&path(text), text.as_bytes(), false).unwrap()
    })
}

/// The edits of the delta from `basis` to `result`, with paths as text and
/// `None` for a removal.
fn edits(basis: &Tree, result: &Tree) -> Vec<(String, Option<Entry>)> {
    let (_, delta) = diff(basis, result).unwrap();
    assert_eq!(apply(basis, &delta).unwrap().root(), result.root());
    let edits = delta.edits(result.cas().clone()).unwrap();
    edits
        .map(|edit| {
            let (path, edit) = edit.unwrap();
            (path.to_string(), edit.into_entry())
        })
        .collect()
}

fn entry(tree: &Tree, text: &str) -> Option<Entry> {
    tree.lookup(&path(text)).unwrap()
}

/// A store that records the keys it is asked for.
#[derive(Default)]
struct Recording {
    cas: MemoryCas,
    reads: Mutex<Vec<Cid32>>,
}

impl Recording {
    fn take(&self) -> Vec<Cid32> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }
}

impl Get for Recording {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.reads.lock().unwrap().push(*key);
        self.cas.get_unchecked(key)
    }
}

impl AsyncGet for Recording {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Recording {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        self.cas.put(bytes)
    }
}

impl AsyncPut for Recording {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Recording {}

/// The record, byte for byte, written out by hand.
#[test]
fn record_bytes() {
    let cid = |text: &[u8]| Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, text);
    let delta = Delta {
        profile: PROFILE,
        basis: cid(b"basis"),
        result: cid(b"result"),
        changes: cid(b"changes"),
    };
    let link = |cid: Cid<Bdasl>| [&[0xd8, 0x2a, 0x58, 0x25, 0x00][..], &cid.to_bytes()].concat();
    let text = |text: &str| [&[0x60 | text.len() as u8][..], text.as_bytes()].concat();
    // A map of five pairs, keys by length and then bytewise.
    let expected = [
        vec![0xa5],
        text("$type"),
        text("vc.cov.fs.x1.delta"),
        text("changes"),
        link(delta.changes),
        text("profile"),
        vec![0x78, 27],
        b"vc.cov.fs.x1.source.c20.f10".to_vec(),
        text("basisTree"),
        link(delta.basis),
        text("resultTree"),
        link(delta.result),
    ]
    .concat();
    assert_eq!(delta.encode(), expected);
    assert_eq!(delta.encode().len(), 215);
    assert_eq!(Delta::decode(&expected).unwrap(), delta);
    assert_eq!(
        delta.cid(),
        Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &expected)
    );

    let cas = MemoryCas::default();
    assert_eq!(delta.store(&cas).unwrap(), delta.cid());
    assert_eq!(Delta::load(&cas, delta.cid()).unwrap(), delta);
    let raw = delta.cid().with_codec(Codec::Raw);
    assert!(matches!(
        Delta::load(&cas, raw),
        Err(Error::Malformed { .. })
    ));
    let absent = cid(b"absent");
    assert_eq!(
        Delta::load(&cas, absent).unwrap_err().missing_block(),
        Some(absent)
    );
}

/// Each kind of change, and the one edit that stands for it.
#[test]
fn canonical_edits() {
    let (cas, empty) = store();
    let basis = tree_of(&empty, &["d/a", "d/b", "d/sub/c", "f", "keep/x"]);
    let nothing = empty.root();
    let set = |tree: &Tree, text: &str| (text.to_owned(), entry(tree, text));
    let removed = |text: &str| (text.to_owned(), None);

    // The same tree: no edits, and the one empty change map.
    assert_eq!(edits(&basis, &basis), []);
    let (_, same) = diff(&basis, &basis).unwrap();
    assert!(same.is_empty());
    assert_eq!(same.changes, Map::empty(cas.clone()).unwrap().root());
    assert_eq!((same.basis, same.result), (basis.root(), basis.root()));
    assert_eq!(diff(&empty, &empty).unwrap().1.changes, same.changes);
    assert_ne!(
        diff(&empty, &empty).unwrap().0,
        diff(&basis, &basis).unwrap().0
    );

    // A file changed, added and removed inside directories that stay.
    let result = basis
        .write(&path("d/a"), b"new", false)
        .unwrap()
        .write(&path("d/sub/new"), b"n", true)
        .unwrap()
        .remove(&path("d/b"))
        .unwrap();
    assert_eq!(
        edits(&basis, &result),
        [
            set(&result, "d/a"),
            removed("d/b"),
            set(&result, "d/sub/new")
        ]
    );

    // A directory removed: one edit, nothing listed under it.
    let result = basis.remove(&path("d")).unwrap();
    assert_eq!(edits(&basis, &result), [removed("d")]);
    // Emptied instead: its entries are removed one by one, and it stays.
    let result = ["d/a", "d/b", "d/sub"]
        .iter()
        .fold(basis.clone(), |tree, text| {
            tree.remove(&path(text)).unwrap()
        });
    assert_eq!(entry(&result, "d"), Some(Entry::directory(nothing)));
    assert_eq!(
        edits(&basis, &result),
        [removed("d/a"), removed("d/b"), removed("d/sub")]
    );
    // And back: an empty directory filled is edits under it, not a new one.
    assert_eq!(
        edits(&result, &basis),
        [set(&basis, "d/a"), set(&basis, "d/b"), set(&basis, "d/sub")]
    );

    // A directory added, with what is in it: one edit that links to it.
    let result = tree_of(&basis, &["new/deep/x", "new/y"]);
    assert_eq!(edits(&basis, &result), [set(&result, "new")]);
    let added = basis.make_directory(&path("keep/empty")).unwrap();
    assert_eq!(
        edits(&basis, &added),
        [("keep/empty".to_owned(), Some(Entry::directory(nothing)))]
    );

    // A change of kind, each way, is one edit.
    let result = basis.remove(&path("f")).unwrap();
    let result = tree_of(&result, &["f/now/a/dir"]);
    assert_eq!(edits(&basis, &result), [set(&result, "f")]);
    assert_eq!(edits(&result, &basis), [set(&basis, "f")]);
    let result = basis.insert(&path("d"), Entry::symlink("keep")).unwrap();
    assert_eq!(edits(&basis, &result), [set(&result, "d")]);
    assert_eq!(edits(&result, &basis), [set(&basis, "d")]);

    // Only the executable bit.
    let content = basis.content(&path("f")).unwrap();
    let result = basis
        .insert(&path("f"), Entry::executable(content))
        .unwrap();
    assert_eq!(
        edits(&basis, &result),
        [("f".to_owned(), Some(Entry::executable(content)))]
    );

    // A rename: the old path removed, the new one set to the same entry.
    let result = basis.rename(&path("d"), &path("keep/moved")).unwrap();
    assert_eq!(
        edits(&basis, &result),
        [removed("d"), ("keep/moved".to_owned(), entry(&basis, "d"))]
    );
}

/// A change map of several map nodes, built and replayed in path order.
#[test]
fn wide_change_maps() {
    let (cas, _) = store();
    let x = Entry::file(file::store(&*cas, PROFILE, b"x").unwrap());
    let y = Entry::file(file::store(&*cas, PROFILE, b"y").unwrap());
    let name = |i: usize| path(&format!("d{}/e{}/f{i:04}", i % 7, i % 3));
    let basis = Tree::build(
        cas.clone(),
        PROFILE,
        (0..3000).map(|i| (name(i), x.clone())),
    )
    .unwrap();
    // Change every other file, remove every fifth, and add some.
    let changed = (0..3000)
        .filter(|i| i % 2 == 0)
        .map(|i| (name(i), Some(y.clone())));
    let gone = (0..3000).filter(|i| i % 10 == 1).map(|i| (name(i), None));
    let added = (3000..3300).map(|i| (name(i), Some(x.clone())));
    let result = basis.edit(changed.chain(gone).chain(added)).unwrap();

    let (cid, delta) = diff(&basis, &result).unwrap();
    let changes = Map::open(cas.clone(), delta.changes);
    changes.verify().unwrap();
    assert_eq!(changes.len().unwrap(), 1500 + 300 + 300);
    // More than one node: the root is a branch.
    assert!(closure::walk(&*cas, [delta.changes], |_| false).count() > 10);
    let listed: Vec<_> = delta
        .edits(cas.clone())
        .unwrap()
        .map(|edit| edit.unwrap().0)
        .collect();
    assert!(listed.is_sorted_by(|a, b| a < b));
    assert_eq!(apply(&basis, &delta).unwrap().root(), result.root());
    assert_eq!(Delta::load(&*cas, cid).unwrap(), delta);
    // Undoing it gives the basis again, edit for edit on the same paths.
    let (_, undo) = diff(&result, &basis).unwrap();
    assert_eq!(apply(&result, &undo).unwrap().root(), basis.root());
    let undone: Vec<_> = undo
        .edits(cas.clone())
        .unwrap()
        .map(|edit| edit.unwrap().0)
        .collect();
    assert_eq!(undone, listed);
    apply(&basis, &delta).unwrap().verify().unwrap();
}

/// Comparing two trees reads the directories that differ, and no others.
#[test]
fn diff_reads_follow_the_changes() {
    let cas = Arc::new(Recording::default());
    let dyn_cas: Arc<dyn Cas> = cas.clone();
    let x = Entry::file(file::store(&*dyn_cas, PROFILE, b"x").unwrap());
    let files = (0..10).flat_map(|d| (0..400).map(move |i| format!("d{d}/sub/f{i:03}")));
    let files = files.chain(["work/src/lemma".into(), "work/src/other".into()]);
    let basis = Tree::build(
        dyn_cas.clone(),
        PROFILE,
        files.map(|p| (path(&p), x.clone())),
    )
    .unwrap();
    let result = basis.write(&path("work/src/lemma"), b"y", false).unwrap();

    let (basis, result) = (
        Tree::open(dyn_cas.clone(), PROFILE, basis.root()),
        Tree::open(dyn_cas.clone(), PROFILE, result.root()),
    );
    cas.take();
    let (_, delta) = diff(&basis, &result).unwrap();
    let reads = cas.take();
    // Both versions of the three directories on the way, and the change map
    // that was written.
    assert!(reads.len() <= 7, "{} reads", reads.len());
    for d in 0..10 {
        let unchanged = basis.subtree(&path(&format!("d{d}"))).unwrap().root();
        assert!(!reads.contains(&unchanged.into()));
    }
    cas.take();
    let fresh = Tree::open(dyn_cas.clone(), PROFILE, basis.root());
    let (_, unchanged) = diff(&fresh, &fresh).unwrap();
    assert!(unchanged.is_empty());
    assert_eq!(cas.take(), [fresh.root().into(), unchanged.changes.into()]);
    let fresh = Tree::open(dyn_cas.clone(), PROFILE, basis.root());
    assert_eq!(apply(&fresh, &unchanged).unwrap().root(), fresh.root());
    assert_eq!(cas.take(), [fresh.root().into(), unchanged.changes.into()]);
    // Replay reads the same three directories, and the change map.
    let replayed = apply(&Tree::open(dyn_cas, PROFILE, basis.root()), &delta).unwrap();
    assert_eq!(replayed.root(), result.root());
    assert!(cas.take().len() <= 8);
}

#[test]
fn composition() {
    let (cas, empty) = store();
    let o = tree_of(&empty, &["a", "d/x", "d/y"]);
    let p = o.write(&path("a"), b"edited", false).unwrap();
    let p = p.rename(&path("d"), &path("e")).unwrap();
    let q = p.write(&path("a"), b"a", false).unwrap();
    let q = q.remove(&path("e/y")).unwrap();
    let delta = |from: &Tree, to: &Tree| diff(from, to).unwrap();
    let ((_, op), (_, pq), oq) = (delta(&o, &p), delta(&p, &q), delta(&o, &q));

    // The composition is the direct delta, the same record: the edit of `a`
    // that the second delta undoes is not in it.
    assert_eq!(compose(cas.clone(), &op, &pq).unwrap(), oq);
    let paths: Vec<_> =
        oq.1.edits(cas.clone())
            .unwrap()
            .map(|edit| edit.unwrap().0.to_string())
            .collect();
    assert_eq!(paths, ["d", "e"]);
    // Composing with the delta that changes nothing gives the delta back.
    let (_, pp) = delta(&p, &p);
    assert_eq!(compose(cas.clone(), &op, &pp).unwrap().1, op);
    let (_, oo) = delta(&o, &o);
    assert_eq!(compose(cas.clone(), &oo, &op).unwrap().1, op);
    // A delta and its undoing compose to no changes.
    let (_, po) = delta(&p, &o);
    assert_eq!(compose(cas.clone(), &op, &po).unwrap().1, oo);
    // Three deltas compose the same way grouped either way.
    let r = q.make_directory(&path("d")).unwrap();
    let (_, qr) = delta(&q, &r);
    let left = compose(cas.clone(), &compose(cas.clone(), &op, &pq).unwrap().1, &qr).unwrap();
    let right = compose(cas.clone(), &op, &compose(cas.clone(), &pq, &qr).unwrap().1).unwrap();
    assert_eq!(left, right);
    assert_eq!(left, delta(&o, &r));

    // Deltas that do not meet, or are of different profiles.
    assert!(matches!(
        compose(cas.clone(), &pq, &op),
        Err(Error::BasisMismatch { expected, found }) if expected == q.root() && found == o.root()
    ));
    let other = Delta {
        profile: Profile::new(16, 10).unwrap(),
        ..pq
    };
    assert!(matches!(
        compose(cas.clone(), &op, &other),
        Err(Error::ProfileMismatch { .. })
    ));
    let small = Tree::empty(cas, Profile::new(16, 10).unwrap()).unwrap();
    assert!(matches!(
        diff(&o, &small),
        Err(Error::ProfileMismatch { .. })
    ));
}

/// A replica with the basis needs only what the delta adds.
#[test]
fn transfer() {
    let (cas, empty) = store();
    let basis = tree_of(&empty, &["a", "d/x", "d/y", "bulk/one", "bulk/two"]);
    let result = basis
        .write(&path("d/x"), b"a new file", false)
        .unwrap()
        .rename(&path("bulk"), &path("moved"))
        .unwrap()
        .remove(&path("a"))
        .unwrap();
    let (cid, delta) = diff(&basis, &result).unwrap();

    let replica = MemoryCas::default().into_dyn();
    let whole = closure::copy(&*cas, &*replica, [basis.root()]).unwrap();
    assert_eq!(whole.blocks, 8, "five files and three directories");
    // Copying again moves nothing.
    assert_eq!(
        closure::copy(&*cas, &*replica, [basis.root()])
            .unwrap()
            .blocks,
        0
    );

    // The new file, the change map and the record: the renamed directory is
    // already there, and is not sent again.
    let sent = closure::delta_transfer(&*cas, &*replica, cid).unwrap();
    assert_eq!(sent.blocks, 3);
    assert_eq!(
        closure::delta_transfer(&*cas, &*replica, cid)
            .unwrap()
            .blocks,
        0
    );
    let replayed = apply(
        &Tree::open(replica.clone(), PROFILE, basis.root()),
        &Delta::load(&*replica, cid).unwrap(),
    );
    let replayed = replayed.unwrap();
    assert_eq!(replayed.root(), result.root());
    replayed.verify().unwrap();
    assert_eq!(replayed.read(&path("moved/two")).unwrap(), "bulk/two");

    // A replica with the delta but without what an edit links to replays
    // it, since replay does not read files; checking the result then names
    // the block that is missing.
    let partial = MemoryCas::default().into_dyn();
    closure::copy(&*cas, &*partial, [basis.root()]).unwrap();
    let skip_file = result.content(&path("d/x")).unwrap().link.cid();
    let skipped = closure::walk(&*cas, [delta.changes, cid], |link| {
        *link == skip_file || *link == delta.basis || *link == delta.result
    });
    for block in skipped {
        let (link, bytes) = block.unwrap();
        partial.put(bytes).unwrap();
        assert_ne!(link, skip_file);
    }
    let replayed = apply(&Tree::open(partial, PROFILE, basis.root()), &delta).unwrap();
    assert_eq!(replayed.root(), result.root());
    let error = replayed.verify().unwrap_err();
    assert_eq!(error.missing_block(), Some(skip_file), "{error}");
}

#[test]
fn closures() {
    let (cas, empty) = store();
    let small = Profile::new(4, 2).unwrap();
    let content = file::store(&*cas, small, &[7; 100]).unwrap();
    // 100 bytes of one value: seven chunks, six of them the same block.
    let blocks: Vec<_> = closure::walk(&*cas, [content.link.cid()], |_| false)
        .map(Result::unwrap)
        .collect();
    let kinds: Vec<_> = blocks
        .iter()
        .map(|(cid, _)| cid.codec() == Codec::Drisl.code())
        .collect();
    assert_eq!(
        kinds,
        [true, true, false, true, false],
        "a root, two nodes, two distinct chunks"
    );
    assert_eq!(blocks[0].0, content.link.cid());
    // Links are listed in order, with repeats; a raw block has none.
    let root_links = closure::links(blocks[0].0, &blocks[0].1).unwrap();
    assert_eq!(root_links, [blocks[1].0, blocks[3].0]);
    let node_links = closure::links(blocks[1].0, &blocks[1].1).unwrap();
    assert_eq!(node_links, [blocks[2].0; 4]);
    assert_eq!(closure::links(blocks[2].0, &blocks[2].1).unwrap(), []);

    // A skipped block hides what is under it; a root listed twice comes once.
    let skip = blocks[1].0;
    let rest: Vec<_> = closure::walk(&*cas, [content.link.cid(), content.link.cid()], |cid| {
        *cid == skip
    })
    .map(|block| block.unwrap().0)
    .collect();
    assert_eq!(rest, [blocks[0].0, blocks[3].0, blocks[2].0, blocks[4].0]);

    // Blocks that are not what their CID says.
    let garbage = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"\xff");
    assert!(matches!(
        closure::links(garbage, b"\xff"),
        Err(Error::Malformed { .. })
    ));
    let sha = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"x");
    assert!(matches!(
        closure::links(sha, b"x"),
        Err(Error::Malformed { .. })
    ));
    let foreign = Value::List(vec![Value::Link(sha)]).encode().unwrap();
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &foreign);
    assert!(matches!(
        closure::links(cid, &foreign),
        Err(Error::Malformed { .. })
    ));
    // A missing block stops the walk with its CID.
    let absent = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"absent");
    let tree = empty
        .insert(
            &path("gone"),
            Entry::file(covalence_cas_vfs::Content {
                link: absent.try_into().unwrap(),
                size: 6,
            }),
        )
        .unwrap();
    let mut walk = closure::walk(&*cas, [tree.root()], |_| false);
    assert!(walk.next().unwrap().is_ok());
    assert_eq!(
        walk.next().unwrap().unwrap_err().missing_block(),
        Some(absent)
    );
    assert!(walk.next().is_none());
    let target = MemoryCas::default();
    assert_eq!(
        closure::copy(&*cas, &target, [tree.root()])
            .unwrap_err()
            .missing_block(),
        Some(absent)
    );
}

/// A store that fails every write once it has taken `budget` of them.
struct Filling {
    cas: MemoryCas,
    budget: AtomicUsize,
}

impl Get for Filling {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.cas.get_unchecked(key)
    }
}

impl AsyncGet for Filling {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Filling {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        let left = self.budget.load(Relaxed);
        if left == 0 {
            return Err(CasError::Backend {
                source: "the disk is full".into(),
            });
        }
        self.budget.store(left - 1, Relaxed);
        self.cas.put(bytes)
    }
}

impl AsyncPut for Filling {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Filling {}

/// A copy that is cut short leaves only blocks whose links are all there,
/// so running it again finishes the job.
#[test]
fn an_interrupted_copy_can_be_run_again() {
    let (cas, _) = store();
    let small = Profile::new(4, 2).unwrap();
    let tree = Tree::empty(cas.clone(), small).unwrap();
    let tree = (0..40u8).fold(tree, |tree, i| {
        let bytes: Vec<u8> = (0..i).map(|j| i ^ j).collect();
        tree.write(&path(&format!("d{}/e{}/f{i}", i % 3, i % 2)), &bytes, false)
            .unwrap()
    });
    let all: Vec<_> = closure::walk(&*cas, [tree.root()], |_| false)
        .map(|block| block.unwrap().0)
        .collect();

    for budget in 0..all.len() {
        let target = Filling {
            cas: MemoryCas::default(),
            budget: AtomicUsize::new(budget),
        };
        let error = closure::copy(&*cas, &target, [tree.root()]).unwrap_err();
        assert!(matches!(error, Error::Cas { .. }), "{error}");
        assert_eq!(target.cas.len(), budget);
        // Every block that arrived has everything under it.
        for cid in &all {
            if target.has(&(*cid).into()).unwrap() {
                let under = closure::walk(&target, [*cid], |_| false);
                assert!(
                    under.into_iter().all(|block| block.is_ok()),
                    "budget {budget}"
                );
            }
        }
        assert!(!target.has(&tree.root().into()).unwrap());
        // With room again, the same copy sends the rest, and only the rest.
        target.budget.store(usize::MAX, Relaxed);
        let rest = closure::copy(&*cas, &target, [tree.root()]).unwrap();
        assert_eq!(rest.blocks as usize, all.len() - budget);
        Tree::open(Arc::new(target), small, tree.root())
            .verify()
            .unwrap();
    }
}
