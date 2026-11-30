//! Trees: building, lookup, listing, walking and editing, on hand-picked
//! cases. `tests/laws.rs` covers the same operations with generated inputs.

use std::sync::{Arc, Mutex};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_cas_vfs::{
    Entry, Error, FileLink, MAX_NAME, MAX_TARGET, Path, Profile, Tree, file, is_name,
};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Cid32, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

const PROFILE: Profile = Profile::CANDIDATE;

fn path(text: &str) -> Path {
    Path::parse(text).unwrap()
}

fn empty() -> (Arc<dyn Cas>, Tree) {
    let cas = MemoryCas::default().into_dyn();
    let tree = Tree::empty(cas.clone(), PROFILE).unwrap();
    (cas, tree)
}

fn file_entry(cas: &Arc<dyn Cas>, text: &str) -> Entry {
    Entry::file(file::store(&**cas, PROFILE, text.as_bytes()).unwrap())
}

fn paths(tree: &Tree) -> Vec<String> {
    let walk = tree.walk().unwrap();
    walk.map(|item| item.unwrap().0.to_string()).collect()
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

#[test]
fn names() {
    for name in [
        &b"a"[..],
        b"...",
        b".a",
        b"a b",
        b"\x01",
        b"\xff\xfe",
        &[b'n'; MAX_NAME],
    ] {
        assert!(is_name(name), "{name:?}");
        assert_eq!(Path::from_names([name]).unwrap().name(), Some(name));
    }
    for name in [
        &b""[..],
        b".",
        b"..",
        b"a/b",
        b"/",
        b"a\0",
        b"\0",
        &[b'n'; MAX_NAME + 1],
    ] {
        assert!(!is_name(name), "{name:?}");
        assert!(matches!(Path::from_names([name]), Err(Error::Name { .. })));
        assert!(matches!(Path::root().join(name), Err(Error::Name { .. })));
    }
    for text in ["", "/", "a/", "/a", "a//b", "a/./b", "a/../b", ".", ".."] {
        assert!(
            matches!(Path::parse(text), Err(Error::Name { .. })),
            "{text:?}"
        );
    }
    // A key is checked name by name; the empty key is the root.
    assert!(Path::from_key(Bytes::new()).unwrap().is_root());
    assert_eq!(Path::from_key(&b"a\0b"[..]).unwrap(), path("a/b"));
    for key in [&b"\0"[..], b"a\0", b"\0a", b"a\0\0b", b"a\0.\0b", b"a/b"] {
        assert!(
            matches!(Path::from_key(key), Err(Error::Name { .. })),
            "{key:?}"
        );
    }
}

#[test]
fn path_order_is_depth_first() {
    // Names that sort around the separators.
    let sorted = [
        "a", "a/a", "a/a/z", "a/b", "a\x01", "a-b", "a.b", "a0", "ab", "b",
    ];
    let paths: Vec<Path> = sorted.iter().map(|text| path(text)).collect();
    assert!(paths.is_sorted(), "{paths:?}");
    let a = &paths[0];
    for (i, other) in paths.iter().enumerate() {
        // Exactly the paths under `a` come right after it.
        assert_eq!(other.is_under(a), (1..=3).contains(&i), "{other}");
        assert_eq!(other.starts_with(a), i <= 3, "{other}");
        assert!(other.is_under(&Path::root()));
    }
    assert!(!Path::root().is_under(&Path::root()));
    assert_eq!(path("a/b/c").parent(), Some(path("a/b")));
    assert_eq!(path("a").parent(), Some(Path::root()));
    assert_eq!(Path::root().parent(), None);
    assert_eq!((path("a/b/c").depth(), Path::root().depth()), (3, 0));
    assert_eq!(path("a/b").to_slash(), b"a/b");
    assert_eq!(
        Path::parse(b"a\\b/\xff \x7f").unwrap().to_string(),
        "a\\x5cb/\\xff \\x7f"
    );
}

#[test]
fn build_lookup_list_walk() {
    let (cas, tree) = empty();
    let (x, y) = (file_entry(&cas, "x"), file_entry(&cas, "y"));
    let nothing = tree.root();
    let entries = [
        (path("b/deep/er/x"), x.clone()),
        (path("a"), y.clone()),
        (path("b/link"), Entry::symlink("deep/er/x")),
        (path("b/empty"), Entry::directory(nothing)),
        (path("b/deep/tool"), Entry::executable(x.as_file().unwrap())),
    ];
    let built = Tree::build(cas.clone(), PROFILE, entries.clone()).unwrap();
    built.verify().unwrap();
    assert_eq!(
        paths(&built),
        [
            "a",
            "b",
            "b/deep",
            "b/deep/er",
            "b/deep/er/x",
            "b/deep/tool",
            "b/empty",
            "b/link"
        ]
    );

    // The order of the entries does not matter, nor how the tree was made.
    let mut reversed = entries.clone();
    reversed.reverse();
    assert_eq!(
        Tree::build(cas.clone(), PROFILE, reversed).unwrap().root(),
        built.root()
    );
    let inserted = entries.iter().fold(tree.clone(), |tree, (path, entry)| {
        tree.insert(path, entry.clone()).unwrap()
    });
    assert_eq!(inserted.root(), built.root());
    let detour = inserted
        .insert(&path("b/deep/er/more/z"), y.clone())
        .unwrap()
        .remove(&path("b/deep/er/more"))
        .unwrap();
    assert_eq!(detour.root(), built.root());

    // Lookup: entries, directories, the root, and what is absent.
    assert_eq!(built.lookup(&path("a")).unwrap(), Some(y.clone()));
    assert_eq!(built.lookup(&path("b/deep/er/x")).unwrap(), Some(x.clone()));
    assert_eq!(
        built.lookup(&Path::root()).unwrap(),
        Some(Entry::directory(built.root()))
    );
    let deep = built.lookup(&path("b/deep")).unwrap().unwrap();
    assert_eq!(
        built.subtree(&path("b/deep")).unwrap().root(),
        deep.as_directory().unwrap()
    );
    for absent in [
        "c",
        "a/x",
        "b/deep/er/x/y",
        "b/link/x",
        "b/empty/x",
        "b/deep/missing/x",
    ] {
        assert_eq!(built.lookup(&path(absent)).unwrap(), None, "{absent}");
    }
    assert_eq!(built.read(&path("b/deep/tool")).unwrap(), "x");
    assert!(matches!(
        built.read(&path("b/link")),
        Err(Error::NotAFile { .. })
    ));
    assert!(matches!(
        built.read(&path("b/none")),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        built.subtree(&path("a")),
        Err(Error::NotADirectory { .. })
    ));
    assert!(matches!(
        built.subtree(&path("c")),
        Err(Error::NotFound { .. })
    ));

    // Listing, whole and in pages.
    let names = |entries: Vec<(Bytes, Entry)>| -> Vec<Bytes> {
        entries.into_iter().map(|(name, _)| name).collect()
    };
    let b = path("b");
    assert_eq!(
        names(built.list(&b, None, 10).unwrap()),
        ["deep", "empty", "link"]
    );
    assert_eq!(names(built.list(&b, None, 2).unwrap()), ["deep", "empty"]);
    assert_eq!(names(built.list(&b, Some(b"empty"), 2).unwrap()), ["link"]);
    assert_eq!(names(built.list(&b, Some(b"e"), 1).unwrap()), ["empty"]);
    assert!(built.list(&b, Some(b"link"), 2).unwrap().is_empty());
    assert!(built.list(&b, None, 0).unwrap().is_empty());
    assert!(built.list(&path("b/empty"), None, 5).unwrap().is_empty());
    assert_eq!(
        names(built.list(&Path::root(), None, 5).unwrap()),
        ["a", "b"]
    );
    assert!(matches!(
        built.list(&path("a"), None, 5),
        Err(Error::NotADirectory { .. })
    ));
}

#[test]
fn empty_directories_are_kept() {
    let (cas, tree) = empty();
    let nothing = tree.root();
    assert!(tree.is_empty());
    assert_eq!(nothing, Map::empty(cas.clone()).unwrap().root());

    // Removing the last entry leaves the directory, down to the root.
    let one = tree.write(&path("a/b/c"), b"c", false).unwrap();
    let emptied = one.remove(&path("a/b/c")).unwrap();
    assert_eq!(paths(&emptied), ["a", "a/b"]);
    assert_eq!(
        emptied.lookup(&path("a/b")).unwrap(),
        Some(Entry::directory(nothing))
    );
    assert_ne!(emptied.root(), nothing);
    let made = tree.make_directory(&path("a/b")).unwrap();
    assert_eq!(made.root(), emptied.root());
    // An empty directory and no directory are different trees.
    assert_ne!(made.remove(&path("a/b")).unwrap().root(), made.root());
    assert!(made.remove(&path("a")).unwrap().is_empty());
    emptied.verify().unwrap();
}

#[test]
fn edits_that_change_nothing() {
    let (cas, tree) = empty();
    let x = file_entry(&cas, "x");
    let tree = tree.insert(&path("d/x"), x.clone()).unwrap();
    assert_eq!(
        tree.insert(&path("d/x"), x.clone()).unwrap().root(),
        tree.root()
    );
    assert_eq!(tree.remove(&path("d/y")).unwrap().root(), tree.root());
    // A removal under a directory that is not there makes no directory.
    assert_eq!(tree.remove(&path("e/f/g")).unwrap().root(), tree.root());
    assert_eq!(tree.edit([]).unwrap().root(), tree.root());
    assert_eq!(
        tree.rename(&path("d"), &path("d")).unwrap().root(),
        tree.root()
    );
    let both = [(path("d/x"), Some(x)), (path("q/r"), None)];
    assert_eq!(tree.edit(both).unwrap().root(), tree.root());
}

#[test]
fn edits_are_all_or_nothing() {
    let (cas, tree) = empty();
    let (x, y) = (file_entry(&cas, "x"), file_entry(&cas, "y"));
    let tree = tree
        .insert(&path("d/x"), x.clone())
        .unwrap()
        .insert(&path("f"), x.clone())
        .unwrap();

    // Two edits of one path, and an edit under an edited path.
    let twice = [(path("d/x"), Some(y.clone())), (path("d/x"), None)];
    assert!(matches!(tree.edit(twice), Err(Error::Conflict { path: p }) if p == path("d/x")));
    for under in [Some(y.clone()), None] {
        let nested = [(path("d/new/z"), under), (path("d/new"), Some(x.clone()))];
        assert!(
            matches!(tree.edit(nested), Err(Error::Conflict { path: p }) if p == path("d/new/z"))
        );
    }
    // Through a file, to set or to remove.
    for entry in [Some(y.clone()), None] {
        let through = [(path("a"), Some(y.clone())), (path("f/x/y"), entry)];
        assert!(
            matches!(tree.edit(through), Err(Error::NotADirectory { path: p }) if p == path("f"))
        );
    }
    // The root path has no entry, and entries are checked.
    assert!(matches!(
        tree.edit([(Path::root(), None)]),
        Err(Error::Entry { .. })
    ));
    let bad = Entry::symlink("");
    assert!(matches!(
        tree.insert(&path("a"), bad),
        Err(Error::Entry { .. })
    ));
    // A rename of nothing, or into itself.
    assert!(matches!(
        tree.rename(&path("no"), &path("yes")),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        tree.rename(&path("d"), &path("d/in")),
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(
        tree.rename(&path("d/x"), &path("d")),
        Err(Error::Conflict { .. })
    ));
    assert_eq!(paths(&tree), ["d", "d/x", "f"]);
    tree.verify().unwrap();
}

#[test]
fn rename_moves_without_reading() {
    let cas = Arc::new(Recording::default());
    let dyn_cas: Arc<dyn Cas> = cas.clone();
    let x = file_entry(&dyn_cas, "x");
    let entries = (0..300).map(|i| (path(&format!("src/deep/f{i:03}")), x.clone()));
    let tree = Tree::build(
        dyn_cas.clone(),
        PROFILE,
        entries.chain([(path("top"), x.clone())]),
    )
    .unwrap();
    let deep = tree.lookup(&path("src/deep")).unwrap().unwrap();

    let tree = Tree::open(dyn_cas, PROFILE, tree.root());
    cas.take();
    let moved = tree
        .rename(&path("src/deep"), &path("lib/far/deep"))
        .unwrap();
    let reads = cas.take();
    // The moved directory's nodes are linked, not read.
    assert!(!reads.contains(&deep.as_directory().unwrap().into()));
    assert!(reads.len() <= 8, "{} reads", reads.len());
    assert_eq!(moved.lookup(&path("lib/far/deep")).unwrap(), Some(deep));
    assert_eq!(moved.lookup(&path("src/deep")).unwrap(), None);
    assert_eq!(paths(&moved).len(), 300 + 5);
    // Over an existing entry: the destination is replaced.
    let over = moved.rename(&path("top"), &path("lib/far")).unwrap();
    assert_eq!(over.lookup(&path("lib/far")).unwrap(), Some(x));
    assert_eq!(paths(&over), ["lib", "lib/far", "src"]);
}

/// One small file overwritten, beside `others` unrelated directories of 500
/// files each: the blocks read, and the blocks stored.
fn single_edit_cost(others: usize) -> (usize, usize) {
    let cas = Arc::new(Recording::default());
    let dyn_cas: Arc<dyn Cas> = cas.clone();
    let x = file_entry(&dyn_cas, "x");
    let entries = (0..others).flat_map(|d| (0..500).map(move |i| format!("d{d}/f{i:03}")));
    let entries = entries
        .chain(["work/src/lemma".to_owned()])
        .map(|p| (path(&p), x.clone()));
    let tree = Tree::build(dyn_cas.clone(), PROFILE, entries).unwrap();

    let tree = Tree::open(dyn_cas.clone(), PROFILE, tree.root());
    cas.take();
    let before = cas.cas.len();
    let edited = tree.write(&path("work/src/lemma"), b"y", false).unwrap();
    // Only the directories on the path are read: each one's old node, and
    // the node that replaces it, which the map reads back once written.
    let on_path = |tree: &Tree| {
        let directory = |text: &str| tree.subtree(&path(text)).unwrap().root();
        [tree.root(), directory("work"), directory("work/src")].map(Cid32::from)
    };
    let (reads, expected) = (cas.take(), [on_path(&tree), on_path(&edited)].concat());
    assert!(reads.iter().all(|read| expected.contains(read)));
    let stored = cas.cas.len() - before;
    cas.take();
    // The delta is found the same way, and has the one edit.
    let (_, delta) = tree.diff(&edited).unwrap();
    assert!(cas.take().len() <= 3);
    assert_eq!(delta.edits(dyn_cas).unwrap().count(), 1);
    (reads.len(), stored)
}

/// The work of a single edit follows the path that changed: it is the same
/// beside one unrelated directory and beside ten.
#[test]
fn a_single_edit_follows_one_path() {
    // Six reads: two per directory on the path. Four blocks stored: one node
    // per directory, and the new file. Nothing is walked or stored for the
    // other directories.
    assert_eq!(single_edit_cost(1), (6, 4));
    assert_eq!(single_edit_cost(10), (6, 4));
}

#[test]
fn entries_are_checked() {
    let (cas, tree) = empty();
    let small = file::store(&*cas, PROFILE, b"small").unwrap();
    let raw = small.link.cid();
    let drisl = raw.with_codec(Codec::Drisl);
    let none = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"");
    let sha = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"small");
    let big = 1 + PROFILE.chunk_size() as i64;
    let int = Value::Integer;
    let list = Value::List;
    let target = |len: usize| Value::Bytes(vec![b't'; len].into());

    let good = [
        list(vec![int(0), Value::Link(raw), int(5)]),
        list(vec![int(1), Value::Link(none), int(0)]),
        list(vec![int(0), Value::Link(raw), int(big - 1)]),
        list(vec![int(0), Value::Link(drisl), int(big)]),
        list(vec![int(0), Value::Link(drisl), int(i64::MAX)]),
        list(vec![int(2), target(1)]),
        list(vec![int(2), target(MAX_TARGET)]),
        list(vec![int(2), Value::Bytes(Bytes::from_static(b"\xff/../x"))]),
        list(vec![int(3), Value::Link(drisl)]),
    ];
    for value in &good {
        let entry = Entry::from_value(PROFILE, value).unwrap();
        assert_eq!(&entry.to_value(), value);
        entry.check(PROFILE).unwrap();
    }
    let bad = [
        // Not a list, or a list of the wrong shape.
        Value::Null,
        Value::Integer(0),
        Value::Link(raw),
        list(vec![]),
        list(vec![int(0)]),
        list(vec![int(0), Value::Link(raw)]),
        list(vec![int(0), Value::Link(raw), int(5), int(0)]),
        list(vec![int(2), target(1), int(0)]),
        list(vec![int(3), Value::Link(drisl), int(0)]),
        list(vec![int(3)]),
        // Other kinds, and kinds that are not integers.
        list(vec![int(4), Value::Link(raw), int(5)]),
        list(vec![int(-1), Value::Link(raw), int(5)]),
        list(vec![Value::String("file".into()), Value::Link(raw), int(5)]),
        list(vec![Value::Bool(false), Value::Link(raw), int(5)]),
        // Sizes and links that do not fit each other.
        list(vec![int(0), Value::Link(raw), int(-1)]),
        list(vec![int(0), Value::Link(raw), int(0)]),
        list(vec![int(0), Value::Link(drisl), int(0)]),
        list(vec![int(0), Value::Link(raw), int(big)]),
        list(vec![int(0), Value::Link(drisl), int(big - 1)]),
        list(vec![int(0), Value::Link(sha), int(5)]),
        list(vec![int(0), Value::Bytes(raw.to_bytes().into()), int(5)]),
        list(vec![int(0), Value::Link(raw), Value::String("5".into())]),
        // Targets: empty, too long, with a zero byte, or not bytes.
        list(vec![int(2), target(0)]),
        list(vec![int(2), target(MAX_TARGET + 1)]),
        list(vec![int(2), Value::Bytes(Bytes::from_static(b"a\0b"))]),
        list(vec![int(2), Value::String("target".into())]),
        list(vec![int(2), Value::Link(raw)]),
        // Directories that link to something that is not a map node.
        list(vec![int(3), Value::Link(raw)]),
        list(vec![int(3), Value::Link(sha)]),
    ];
    for value in &bad {
        assert!(
            matches!(Entry::from_value(PROFILE, value), Err(Error::Entry { .. })),
            "{value:?}"
        );
        // A directory holding such a value fails where it is read.
        let map = Map::build(cas.clone(), [("name".into(), value.clone())]).unwrap();
        let stored = tree.at(map.root());
        let malformed = |result: Result<(), Error>| {
            matches!(result, Err(Error::MalformedEntry { directory, name, .. })
                if directory == map.root() && name == "name")
        };
        assert!(
            malformed(stored.lookup(&path("name")).map(drop)),
            "{value:?}"
        );
        assert!(
            malformed(stored.lookup(&path("name/x")).map(drop)),
            "{value:?}"
        );
        assert!(
            malformed(stored.list(&Path::root(), None, 9).map(drop)),
            "{value:?}"
        );
        assert!(
            stored.walk().unwrap().any(|item| item.is_err()),
            "{value:?}"
        );
        assert!(malformed(stored.verify()), "{value:?}");
        assert!(malformed(tree.diff(&stored).map(drop)), "{value:?}");
        assert!(malformed(stored.diff(&tree).map(drop)), "{value:?}");
        assert!(malformed(stored.lookup(&path("other")).map(drop)));
    }
    // Keys that are not names are malformed too.
    for key in [
        &b""[..],
        b".",
        b"..",
        b"a/b",
        b"a\0b",
        &[b'n'; MAX_NAME + 1],
    ] {
        let map = Map::build(
            cas.clone(),
            [(Bytes::copy_from_slice(key), good[0].clone())],
        );
        let root = map.unwrap().root();
        let stored = tree.at(root);
        assert!(
            matches!(stored.verify(), Err(Error::MalformedEntry { .. })),
            "{key:?}"
        );
        assert!(stored.walk().unwrap().any(|item| item.is_err()), "{key:?}");
        assert!(matches!(stored.lookup(&path("other")),
            Err(Error::MalformedEntry { directory, name, .. })
            if directory == root && name.as_ref() == key
        ));
    }
}

#[test]
fn lookup_checks_only_the_selected_map_path() {
    let cas = Arc::new(Recording::default());
    let entries =
        (0..3000).map(|index| (path(&format!("file-{index:04}")), Entry::symlink("target")));
    let tree = Tree::build(cas.clone(), PROFILE, entries).unwrap();
    cas.take();

    for name in ["file-0010", "file-0010-missing"] {
        let entry = Map::open(cas.clone(), tree.root())
            .get(name.as_bytes())
            .unwrap();
        let map_reads = cas.take();
        assert!(map_reads.len() > 1);
        let found = Tree::open(cas.clone(), PROFILE, tree.root())
            .lookup(&path(name))
            .unwrap();
        assert_eq!(found.is_some(), entry.is_some());
        assert_eq!(cas.take(), map_reads);
    }
}

#[test]
fn verify_reads_what_lookups_trust() {
    let (cas, tree) = empty();
    let tree = tree.write(&path("ok/file"), b"fine", false).unwrap();
    // A subtree whose map root is not in the store, and one that is not a
    // canonical map, grafted in by link.
    let gone = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"never stored");
    let missing = tree.insert(&path("bad"), Entry::directory(gone)).unwrap();
    assert_eq!(missing.read(&path("ok/file")).unwrap(), "fine");
    let error = missing.verify().unwrap_err();
    assert_eq!(error.missing_block(), Some(gone), "{error}");
    let error = missing.lookup(&path("bad/x")).unwrap_err();
    assert_eq!(error.missing_block(), Some(gone), "{error}");

    let not_a_map = Value::List(vec![]).encode().unwrap();
    let junk: Cid<Bdasl> = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &not_a_map);
    cas.put(not_a_map.into()).unwrap();
    let malformed = tree.insert(&path("bad"), Entry::directory(junk)).unwrap();
    assert!(matches!(malformed.verify(), Err(Error::Map { .. })));
    assert_eq!(malformed.verify().unwrap_err().missing_block(), None);

    // A file whose content is not in the store.
    let content = file::store(&MemoryCas::default(), PROFILE, b"elsewhere").unwrap();
    let dangling = tree
        .insert(&path("ok/dangling"), Entry::file(content))
        .unwrap();
    assert_eq!(dangling.content(&path("ok/dangling")).unwrap(), content);
    let error = dangling.verify().unwrap_err();
    assert_eq!(error.missing_block(), Some(content.link.cid()), "{error}");
    tree.verify().unwrap();
}

#[test]
fn attach_links_existing_content() {
    let small = Profile::new(4, 2).unwrap();
    let cas = MemoryCas::default().into_dyn();
    let tree = Tree::empty(cas.clone(), small).unwrap();
    let bytes: Vec<u8> = (0..200).collect();
    let content = file::store(&*cas, small, &bytes).unwrap();
    let blocks = cas.stats().unwrap();
    let attached = tree.attach(&path("a/copy"), content.link, true).unwrap();
    assert_eq!(
        attached.lookup(&path("a/copy")).unwrap(),
        Some(Entry::executable(content))
    );
    assert_eq!(attached.read(&path("a/copy")).unwrap(), bytes);
    // Only the two directories were stored.
    let count = |stats: Value| match stats {
        Value::Map(stats) => stats["blocks"].clone(),
        _ => panic!("no block count"),
    };
    let Value::Integer(before) = count(blocks) else {
        panic!("no block count");
    };
    assert_eq!(count(cas.stats().unwrap()), Value::Integer(before + 2));
    // A link to nothing, or to something that is not a file of the profile.
    let gone = Blake3::of(b"never stored");
    let error = tree.attach(&path("x"), gone.into(), false).unwrap_err();
    assert_eq!(error.missing_block(), Some(gone.into()));
    let too_long = Blake3::of(&bytes);
    let _: Cid32 = cas.put(bytes.clone().into()).unwrap();
    assert!(matches!(
        tree.attach(&path("x"), too_long.into(), false),
        Err(Error::Malformed { cid, .. }) if cid == Cid::<Bdasl>::from(too_long)
    ));
    // Cut as the profile cuts it, the flat blob is a file with the same
    // bytes, and its manifest is tied to the flat CID by reading them.
    let imported = file::import_flat(&*cas, small, too_long).unwrap();
    assert_eq!(imported, content);
    assert_eq!(file::flat(&*cas, small, imported).unwrap(), too_long);
    file::verify_flat(&*cas, small, imported, too_long).unwrap();
    assert!(matches!(
        file::verify_flat(&*cas, small, imported, gone),
        Err(Error::FlatMismatch { expected, found }) if expected == gone && found == too_long
    ));
    // A generic CID becomes a typed link only if it is a BLAKE3 one.
    let sha = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, &bytes);
    assert!(matches!(FileLink::try_from(sha), Err(Error::Entry { .. })));
    assert_eq!(
        FileLink::try_from(content.link.cid()).unwrap(),
        content.link
    );
    assert!(content.link.as_manifest().is_some() && content.link.as_flat().is_none());
}

/// A quick model check of `file::edit`: resizes and patches of a file give
/// the content that storing the edited bytes gives. `tests/file.rs` tests it
/// at length.
#[test]
fn file_edit_matches_store() {
    let cas = MemoryCas::default();
    let profile = Profile::new(2, 1).unwrap();
    let pattern = |len: usize, seed: u8| -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31) ^ seed)
            .collect()
    };
    let sizes = [0usize, 1, 3, 4, 5, 8, 9, 16, 17, 31, 32, 33, 70];
    for &before in &sizes {
        let old = pattern(before, 7);
        let content = file::store(&cas, profile, &old).unwrap();
        for &after in &sizes {
            for offset in [0, after / 2, after.saturating_sub(6)] {
                let patch = pattern((after - offset).min(6), 99);
                let mut expected = old.clone();
                expected.resize(after, 0);
                expected[offset..offset + patch.len()].copy_from_slice(&patch);
                let patches = [(offset as u64, &patch[..])];
                let edited = file::edit(&cas, profile, content, after as u64, &patches).unwrap();
                let stored = file::store(&cas, profile, &expected).unwrap();
                assert_eq!(edited, stored, "{before} -> {after} at {offset}");
                // And with no patch: a plain resize.
                let mut resized = old.clone();
                resized.resize(after, 0);
                assert_eq!(
                    file::edit(&cas, profile, content, after as u64, &[]).unwrap(),
                    file::store(&cas, profile, &resized).unwrap(),
                    "{before} -> {after}"
                );
            }
        }
    }
    // A patch past the new end is refused, and so is a size of 2^63.
    let content = file::store(&cas, profile, b"abcdef").unwrap();
    assert!(matches!(
        file::edit(&cas, profile, content, 4, &[(3, b"xy")]),
        Err(Error::Entry { .. })
    ));
    assert!(matches!(
        file::edit(&cas, profile, content, 1 << 63, &[]),
        Err(Error::TooLarge)
    ));
    // A very long run of zeros costs a few blocks, not its length.
    let before = cas.len();
    let sparse = file::edit(&cas, profile, content, 1 << 40, &[]).unwrap();
    assert!(cas.len() - before < 100, "{} blocks", cas.len() - before);
    assert_eq!(
        file::read(&cas, profile, sparse, (1 << 40) - 3, 9).unwrap(),
        &[0u8; 3][..]
    );
    assert_eq!(
        file::read(&cas, profile, sparse, 4, 4).unwrap(),
        &b"ef\0\0"[..]
    );
}
