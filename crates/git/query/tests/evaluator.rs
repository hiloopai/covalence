use std::{cell::RefCell, collections::BTreeSet, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_set::TypedSet;
use covalence_git_object::{
    Absence, Kind, Lookup, MemoryObjects, Mode, ObjectFormat, Objects, Oid, TreeEntry, encode_tree,
    testing::{fixture, git, git_text, init, load, oracle},
    to_hex,
};
use covalence_git_query::{
    Answer, Error, Facts, Gap, Limits, Occurrence, Operation, Reason, RequestScope, Scope,
    directory_occurrences, dirs, history, query_id, roots, trees_at,
};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_data::Bytes;
use sha2::{Digest, Sha256};

struct CheckedReads<'a> {
    store: &'a MemoryObjects,
    ids: RefCell<BTreeSet<Oid>>,
}

impl<'a> CheckedReads<'a> {
    fn new(store: &'a MemoryObjects) -> Self {
        Self {
            store,
            ids: RefCell::default(),
        }
    }
}

impl Objects for CheckedReads<'_> {
    fn format(&self) -> ObjectFormat {
        self.store.format()
    }
    fn get(&self, id: &Oid) -> Result<Lookup, covalence_git_object::Error> {
        assert!(self.ids.borrow_mut().insert(*id), "re-read {}", to_hex(id));
        self.store.get(id)
    }
}

fn exact<Row: std::fmt::Debug>(answer: Answer<Row>) -> Facts<Row> {
    let Answer::Complete(facts) = answer else {
        panic!("expected complete, got {answer:?}")
    };
    facts
}

fn partial<Row: std::fmt::Debug>(answer: Answer<Row>) -> (Facts<Row>, BTreeSet<Gap>) {
    let Answer::Partial { known, frontier } = answer else {
        panic!("expected partial, got {answer:?}")
    };
    (known, frontier)
}

fn row(commit: Oid, path: &[u8], tree: Oid) -> Occurrence {
    Occurrence {
        commit,
        path: Bytes::copy_from_slice(path),
        tree,
    }
}

#[test]
fn stock_git_oracle() {
    let format = ObjectFormat::Sha1;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path();
    init(repo, format);
    git(
        repo,
        &["unpack-objects", "-q"],
        &std::fs::read(fixture("oracle-trees.pack")).unwrap(),
    );
    let objects = load(repo, format);
    assert_eq!(objects.len(), oracle::TREES_PACK_OBJECTS);
    let inputs = oracle::COMMITS
        .map(|id| format.from_hex(id).unwrap())
        .into();
    let cas = Arc::new(MemoryCas::default());
    let limits = Limits::default();

    let reader = CheckedReads::new(&objects);
    let root_set = exact(roots(&reader, cas.clone(), &inputs, limits).unwrap());
    let expected_roots = oracle::ROOTS.map(|id| format.from_hex(id).unwrap()).into();
    assert_eq!(root_set.rows, expected_roots);
    assert_eq!(reader.ids.into_inner(), inputs);

    let reader = CheckedReads::new(&objects);
    let directories = exact(dirs(&reader, cas.clone(), &inputs, limits).unwrap());
    assert_eq!(directories.rows.len(), oracle::DIRECTORIES);
    let mut hasher = Sha256::new();
    for id in &directories.rows {
        hasher.update(id.digest());
    }
    assert_eq!(hex::encode(hasher.finalize()), oracle::DIRECTORY_SET_SHA256);
    assert_eq!(reader.ids.into_inner().len(), oracle::TREES_PACK_OBJECTS);

    let reader = CheckedReads::new(&objects);
    let crates = exact(trees_at(&reader, cas.clone(), &inputs, &[b"crates"], limits).unwrap());
    assert_eq!(
        crates.rows,
        [format.from_hex(oracle::AT_CRATES).unwrap()].into()
    );
    assert_eq!(reader.ids.into_inner(), &inputs | &expected_roots);
    assert_eq!(
        exact(trees_at(&objects, cas.clone(), &inputs, &[], limits).unwrap()),
        root_set
    );

    let mut expected = BTreeSet::new();
    for commit in &inputs {
        let revision = to_hex(commit);
        let tree = git_text(repo, &["rev-parse", &format!("{revision}^{{tree}}")], b"");
        expected.insert(row(*commit, b"", format.from_hex(&tree).unwrap()));
        for entry in git(repo, &["ls-tree", "-rdz", &revision], b"")
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let tab = entry.iter().position(|&byte| byte == b'\t').unwrap();
            let id = std::str::from_utf8(&entry[..tab])
                .unwrap()
                .split(' ')
                .next_back()
                .unwrap();
            expected.insert(row(
                *commit,
                &entry[tab + 1..],
                format.from_hex(id).unwrap(),
            ));
        }
    }
    let reader = CheckedReads::new(&objects);
    assert_eq!(
        exact(directory_occurrences(&reader, cas.clone(), &inputs, limits).unwrap()).rows,
        expected
    );
    assert_eq!(reader.ids.into_inner().len(), oracle::TREES_PACK_OBJECTS);
    let reachable: BTreeSet<_> = git_text(repo, &["rev-list", oracle::COMMITS[0]], b"")
        .lines()
        .map(|line| format.from_hex(line).unwrap())
        .collect();
    assert_eq!(
        exact(
            history(
                &CheckedReads::new(&objects),
                cas,
                &[format.from_hex(oracle::COMMITS[0]).unwrap()].into(),
                limits
            )
            .unwrap()
        )
        .rows,
        reachable
    );
}

fn tree(store: &mut MemoryObjects, entries: &[(Mode, &[u8], Oid)]) -> Oid {
    let entries: Vec<_> = entries
        .iter()
        .map(|&(mode, name, id)| TreeEntry { mode, name, id })
        .collect();
    store.insert(
        Kind::Tree,
        encode_tree(store.format(), &entries).unwrap().into(),
    )
}

fn commit(store: &mut MemoryObjects, tree: Oid, parents: &[Oid], message: &str) -> Oid {
    let parents: String = parents
        .iter()
        .map(|parent| format!("parent {}\n", to_hex(parent)))
        .collect();
    store.insert(
        Kind::Commit,
        format!(
            "tree {}\n{parents}author A <a@a> 1 +0000\ncommitter A <a@a> 1 +0000\n\n{message}",
            to_hex(&tree)
        )
        .into(),
    )
}

fn scope(view: &[u8], snapshot: &[u8]) -> RequestScope {
    let pin = |bytes: &[u8]| Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes);
    RequestScope {
        view: pin(view),
        snapshot: pin(snapshot),
    }
}

#[test]
fn equal_results_do_not_alias_distinct_git_requests() {
    let format = ObjectFormat::Sha256;
    let mut objects = MemoryObjects::new(format);
    let leaf = tree(&mut objects, &[]);
    let root = tree(
        &mut objects,
        &[(Mode::TREE, b"\xfe", leaf), (Mode::TREE, b"\xff", leaf)],
    );
    let first = commit(&mut objects, root, &[], "first");
    let second = commit(&mut objects, root, &[], "second");
    let commits = BTreeSet::from([first, second]);
    let cas = Arc::new(MemoryCas::default());
    let limits = Limits::default();
    let original = scope(b"grant A", b"snapshot A");
    let id = |scope, inputs: &BTreeSet<Oid>, op: Operation<'_>| {
        query_id(cas.clone(), scope, format, inputs, op).unwrap()
    };
    let roots_id = id(original, &commits, Operation::Roots);
    let roots_result = exact(roots(&objects, cas.clone(), &commits, limits).unwrap()).cid;
    let at = |path: &[&[u8]]| {
        exact(trees_at(&objects, cas.clone(), &commits, path, limits).unwrap()).cid
    };
    assert_eq!(roots_result, at(&[]));
    assert_eq!(at(&[b"\xfe"]), at(&[b"\xff"]));
    assert_eq!(
        roots_result,
        exact(roots(&objects, cas.clone(), &[first].into(), limits).unwrap()).cid
    );
    assert_eq!(
        roots_id,
        id(original, &[second, first, first].into(), Operation::Roots)
    );
    let distinct = [
        roots_id,
        id(original, &commits, Operation::Dirs),
        id(original, &commits, Operation::History),
        id(original, &commits, Operation::DirectoryOccurrences),
        id(original, &commits, Operation::TreesAt(&[])),
        id(original, &commits, Operation::TreesAt(&[b"\xfe"])),
        id(original, &commits, Operation::TreesAt(&[b"\xff"])),
        id(original, &commits, Operation::TreesAt(&[b"ab", b"c"])),
        id(original, &commits, Operation::TreesAt(&[b"a", b"bc"])),
        id(original, &[first].into(), Operation::Roots),
        id(scope(b"grant B", b"snapshot A"), &commits, Operation::Roots),
        id(scope(b"grant A", b"snapshot B"), &commits, Operation::Roots),
    ];
    assert_eq!(BTreeSet::from(distinct).len(), distinct.len());
}

#[test]
fn request_format_is_explicit_even_for_empty_inputs_and_invalid_inputs_are_not_stored() {
    let cas = Arc::new(MemoryCas::default());
    let scope = scope(b"view", b"snapshot");
    let sha1 = ObjectFormat::Sha1;
    let sha256 = ObjectFormat::Sha256;
    let mixed = [
        sha1.hash_object(Kind::Commit, b"one"),
        sha256.hash_object(Kind::Commit, b"two"),
    ]
    .into();
    assert!(matches!(
        query_id(cas.clone(), scope, sha1, &mixed, Operation::History),
        Err(Error::Object {
            source: covalence_git_object::Error::Format { .. }
        })
    ));
    let empty = BTreeSet::new();
    for invalid in [b"".as_slice(), b"..", b".", b"a/b", b"a\0b"] {
        assert!(matches!(
            query_id(
                cas.clone(),
                scope,
                sha1,
                &empty,
                Operation::TreesAt(&[invalid])
            ),
            Err(Error::Path)
        ));
    }
    assert!(cas.is_empty());
    let id = |format| query_id(cas.clone(), scope, format, &empty, Operation::History).unwrap();
    assert_ne!(id(sha1), id(sha256));
}

#[test]
fn scoped_absences_preserve_shared_paths_and_never_cross_gitlinks() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let mut objects = MemoryObjects::new(format);
        let absent = format.hash_object(Kind::Blob, b"not fetched");
        let leaf = tree(&mut objects, &[]);
        let shared = tree(
            &mut objects,
            &[
                (Mode::TREE, b"deep", leaf),
                (Mode::SUBMODULE, b"repo", absent),
            ],
        );
        let root = tree(
            &mut objects,
            &[
                (Mode::TREE, b"a", shared),
                (Mode::TREE, b"\xff", shared),
                (Mode::SYMLINK, b"symlink", absent),
                (Mode::FILE, b"file", absent),
            ],
        );
        let first = commit(&mut objects, root, &[], "one");
        let other = commit(&mut objects, leaf, &[], "two");
        let merge = commit(&mut objects, root, &[first, other], "merge");
        let inputs: BTreeSet<_> = [first, merge].into();
        let cas = Arc::new(MemoryCas::default());
        let limits = Limits::default();
        let expected: BTreeSet<_> = inputs
            .iter()
            .flat_map(|&id| {
                [
                    row(id, b"", root),
                    row(id, b"a", shared),
                    row(id, b"\xff", shared),
                    row(id, b"a/deep", leaf),
                    row(id, b"\xff/deep", leaf),
                ]
            })
            .collect();
        let reader = CheckedReads::new(&objects);
        let complete = exact(directory_occurrences(&reader, cas.clone(), &inputs, limits).unwrap());
        assert_eq!(complete.rows, expected);
        assert_eq!(
            reader.ids.into_inner(),
            [first, merge, root, shared, leaf].into()
        );
        let index = TypedSet::open(cas.clone(), complete.cid).unwrap();
        assert_eq!(index.kind(), "git.directory-occurrence.v1");
        assert!(
            index.rows().contains(
                &[
                    merge.to_bytes().as_slice(),
                    b"\xff/deep\0",
                    &leaf.to_bytes()
                ]
                .concat()[..]
            )
        );

        objects.mark_absent(shared, Absence::Denied);
        objects.mark_absent(other, Absence::Shallow);
        let (known, gaps) = partial(
            history(
                &CheckedReads::new(&objects),
                cas.clone(),
                &[merge].into(),
                limits,
            )
            .unwrap(),
        );
        assert_eq!(known.rows, [first, other, merge].into());
        assert_eq!(
            gaps,
            [Gap {
                scope: Scope::Commit(other),
                reason: Reason::Absent(Absence::Shallow)
            }]
            .into()
        );
        let (known, gaps) = partial(
            directory_occurrences(&CheckedReads::new(&objects), cas.clone(), &inputs, limits)
                .unwrap(),
        );
        assert_eq!(
            known.rows,
            expected
                .into_iter()
                .filter(|item| item.tree != leaf)
                .collect()
        );
        assert_eq!(
            gaps,
            known
                .rows
                .iter()
                .filter(|row| row.tree == shared)
                .map(|row| Gap {
                    scope: Scope::Prefix(row.clone()),
                    reason: Reason::Absent(Absence::Denied)
                })
                .collect()
        );
        let (known, gaps) =
            partial(dirs(&CheckedReads::new(&objects), cas.clone(), &inputs, limits).unwrap());
        assert_eq!(known.rows, [root, shared].into());
        assert_eq!(
            gaps,
            [Gap {
                scope: Scope::Tree(shared),
                reason: Reason::Absent(Absence::Denied)
            }]
            .into()
        );
        let (known, gaps) = partial(
            trees_at(
                &CheckedReads::new(&objects),
                cas.clone(),
                &inputs,
                &[b"\xff", b"deep"],
                limits,
            )
            .unwrap(),
        );
        assert!(known.rows.is_empty());
        assert_eq!(
            gaps,
            inputs
                .iter()
                .map(|&commit| Gap {
                    scope: Scope::Prefix(row(commit, b"\xff", shared)),
                    reason: Reason::Absent(Absence::Denied)
                })
                .collect()
        );
        assert_eq!(
            exact(trees_at(&objects, cas.clone(), &inputs, &[b"a"], limits).unwrap()).rows,
            [shared].into()
        );
        for name in [b"file".as_slice(), b"symlink", b"not here"] {
            assert!(
                exact(trees_at(&objects, cas.clone(), &inputs, &[name], limits).unwrap())
                    .rows
                    .is_empty()
            );
        }
        objects.remove(&root);
        assert_eq!(
            exact(roots(&objects, cas.clone(), &inputs, limits).unwrap()).rows,
            [root].into()
        );
        let (known, gaps) = partial(dirs(&objects, cas, &inputs, limits).unwrap());
        assert_eq!(known.rows, [root].into());
        assert_eq!(
            gaps,
            [Gap {
                scope: Scope::Tree(root),
                reason: Reason::Absent(Absence::Missing)
            }]
            .into()
        );
    }
}

#[test]
fn bounded_shared_dag_does_not_expand_unreported_occurrences() {
    let mut objects = MemoryObjects::new(ObjectFormat::Sha1);
    let mut root = tree(&mut objects, &[]);
    for _ in 0..24 {
        root = tree(
            &mut objects,
            &[(Mode::TREE, b"a", root), (Mode::TREE, b"b", root)],
        );
    }
    let seed = commit(&mut objects, root, &[], "exponential occurrences");
    let inputs = [seed].into();
    let cas = Arc::new(MemoryCas::default());
    let limits = Limits::default();
    let reader = CheckedReads::new(&objects);
    let set = exact(
        dirs(
            &reader,
            cas.clone(),
            &inputs,
            Limits {
                rows: 25,
                reads: 26,
                ..limits
            },
        )
        .unwrap(),
    );
    assert_eq!(set.rows.len(), 25);
    assert_eq!(reader.ids.into_inner().len(), 26);
    for (bounds, reason, count) in [
        (Limits { rows: 30, ..limits }, Reason::Rows, 30),
        (Limits { reads: 1, ..limits }, Reason::Reads, 1),
        (Limits { steps: 4, ..limits }, Reason::Steps, 3),
        (
            Limits {
                body_bytes: 0,
                ..limits
            },
            Reason::BodyBytes,
            0,
        ),
        (
            Limits {
                path_bytes: 3,
                ..limits
            },
            Reason::PathBytes,
            3,
        ),
    ] {
        let reader = CheckedReads::new(&objects);
        let (known, gaps) =
            partial(directory_occurrences(&reader, cas.clone(), &inputs, bounds).unwrap());
        assert_eq!(known.rows.len(), count);
        assert_eq!(
            gaps,
            [Gap {
                scope: Scope::InputsFrom(seed),
                reason
            }]
            .into()
        );
        assert!(reader.ids.into_inner().len() <= bounds.reads);
    }
}

#[test]
fn retry_suffix_and_distinct_row_limit() {
    let mut objects = MemoryObjects::new(ObjectFormat::Sha256);
    let root = tree(&mut objects, &[]);
    let inputs: BTreeSet<_> = ["a", "b", "c"]
        .map(|message| commit(&mut objects, root, &[], message))
        .into();
    let cas = Arc::new(MemoryCas::default());
    let limits = Limits {
        rows: 1,
        ..Limits::default()
    };
    let answer = exact(roots(&objects, cas.clone(), &inputs, limits).unwrap());
    assert_eq!(answer.rows, [root].into());
    let reader = CheckedReads::new(&objects);
    let (known, gaps) =
        partial(roots(&reader, cas.clone(), &inputs, Limits { steps: 1, ..limits }).unwrap());
    let second = *inputs.iter().nth(1).unwrap();
    assert_eq!(
        gaps,
        [Gap {
            scope: Scope::InputsFrom(second),
            reason: Reason::Steps
        }]
        .into()
    );
    assert_eq!(reader.ids.into_inner().len(), 1);
    let remaining = inputs.range(second..).copied().collect();
    let retry = exact(roots(&objects, cas.clone(), &remaining, limits).unwrap());
    assert_eq!(&retry.rows | &known.rows, answer.rows);
    assert_eq!(known.cid, answer.cid);
    let stored = TypedSet::open(cas.clone(), answer.cid).unwrap();
    assert_eq!(stored.kind(), "git.tree.v1");
    assert!(stored.rows().contains(root.to_bytes().as_slice()));
    let empty = BTreeSet::new();
    assert_ne!(
        exact(roots(&objects, cas.clone(), &empty, limits).unwrap()).cid,
        exact(history(&objects, cas, &empty, limits).unwrap()).cid
    );
}

#[test]
fn malformed_evidence_is_an_error_not_an_absence() {
    let mut objects = MemoryObjects::new(ObjectFormat::Sha256);
    let malformed = objects.insert(Kind::Tree, "bad tree".into());
    let first = commit(&mut objects, malformed, &[], "one");
    let second = commit(&mut objects, first, &[], "references commit as tree");
    let cas = Arc::new(MemoryCas::default());
    let limits = Limits::default();
    assert!(matches!(
        dirs(&objects, cas.clone(), &[first].into(), limits),
        Err(Error::Object { .. })
    ));
    assert!(
        matches!(dirs(&objects,cas.clone(),&[second].into(),limits),Err(Error::Kind{id, expected:Kind::Tree,actual:Kind::Commit}) if id == first)
    );
    let foreign = ObjectFormat::Sha1.hash_object(Kind::Commit, b"");
    assert!(matches!(
        roots(&objects, cas.clone(), &[foreign].into(), limits),
        Err(Error::Object {
            source: covalence_git_object::Error::Format { .. }
        })
    ));
    for invalid in [b"".as_slice(), b"a/b", b"x\0y", b"..", b"."] {
        assert!(matches!(
            trees_at(&objects, cas.clone(), &[first].into(), &[invalid], limits),
            Err(Error::Path)
        ));
    }
    let reader = CheckedReads::new(&objects);
    let (_, gaps) = partial(
        trees_at(
            &reader,
            cas,
            &[first].into(),
            &[b"wide"],
            Limits {
                path_bytes: 3,
                ..limits
            },
        )
        .unwrap(),
    );
    assert_eq!(
        gaps,
        [Gap {
            scope: Scope::InputsFrom(first),
            reason: Reason::PathBytes
        }]
        .into()
    );
    assert!(reader.ids.into_inner().is_empty());
}
