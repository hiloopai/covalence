//! One suite for every store: what a caller may rely on without knowing which
//! store it has.
//!
//! A new store needs one more test at the end of this file. The S3 one uses a
//! server in this process, or one that `support/mod.rs` finds in the
//! environment.

use std::{
    collections::HashSet,
    num::NonZeroUsize,
    sync::{Arc, Barrier},
    thread,
};

use covalence_cas_refs::{Error, Head, MAX_NAME_BYTES, MemoryRefs, Refs, Root, Version};
use covalence_lib_cid::{Codec, HashFn};

#[cfg(feature = "s3")]
mod support;

fn root(data: &str) -> Root {
    Root::of(Codec::Drisl, HashFn::Blake3, data.as_bytes())
}

/// The head that a refused write found.
fn conflict<T: std::fmt::Debug>(result: Result<T, Error>) -> Option<Head> {
    match result {
        Err(Error::Conflict { current }) => current,
        other => panic!("expected a conflict, not {other:?}"),
    }
}

/// Every name under a prefix, read in pages of `limit`.
fn names(refs: &dyn Refs, prefix: &str, limit: usize) -> Vec<String> {
    let limit = NonZeroUsize::new(limit).unwrap();
    let mut names: Vec<String> = Vec::new();
    loop {
        let after = names.last().cloned().unwrap_or_default();
        let page = refs.list(prefix, &after, limit).unwrap();
        for (name, head) in &page {
            assert_eq!(refs.get(name).unwrap(), Some(*head));
        }
        names.extend(page.iter().map(|(name, _)| name.clone()));
        if page.len() < limit.get() {
            return names;
        }
        assert_eq!(page.len(), limit.get());
    }
}

/// The contract. `open` gives another handle on the same, empty store, which
/// holds names of up to `longest` bytes.
fn conforms(longest: usize, open: &(dyn Fn() -> Box<dyn Refs> + Sync)) {
    let refs = open();
    let refs = &*refs;

    // A name without a head is absent, and only `create` gives it one.
    let foreign = Version {
        epoch: 7,
        generation: 0,
    };
    assert_eq!(refs.get("main").unwrap(), None);
    assert_eq!(
        conflict(refs.compare_and_swap("main", foreign, root("a"))),
        None
    );
    assert_eq!(conflict(refs.delete("main", foreign)), None);
    assert_eq!(names(refs, "", 10), [""; 0]);
    let first = refs.create("main", root("a")).unwrap();
    assert_eq!(first.root, root("a"));
    assert_eq!(refs.get("main").unwrap(), Some(first));
    assert_eq!(conflict(refs.create("main", root("b"))), Some(first));
    assert_eq!(conflict(refs.create("main", root("a"))), Some(first));

    // Only the current version moves it, once, and every handle sees that.
    let second = open()
        .compare_and_swap("main", first.version, root("b"))
        .unwrap();
    assert_eq!(second.root, root("b"));
    assert_eq!(refs.get("main").unwrap(), Some(second));
    assert_eq!(
        conflict(refs.compare_and_swap("main", first.version, root("c"))),
        Some(second)
    );
    assert_eq!(conflict(refs.delete("main", first.version)), Some(second));

    // Neither an earlier root nor a deletion brings an earlier version back.
    let third = refs
        .compare_and_swap("main", second.version, root("a"))
        .unwrap();
    let fourth = refs
        .compare_and_swap("main", third.version, root("a"))
        .unwrap();
    refs.delete("main", fourth.version).unwrap();
    assert_eq!(open().get("main").unwrap(), None);
    assert_eq!(names(refs, "", 10), [""; 0]);
    assert_eq!(conflict(refs.delete("main", fourth.version)), None);
    assert_eq!(
        conflict(refs.compare_and_swap("main", fourth.version, root("a"))),
        None
    );
    let fifth = refs.create("main", root("a")).unwrap();
    let versions = [first, second, third, fourth, fifth].map(|head| head.version);
    assert_eq!(HashSet::from(versions).len(), versions.len());
    for old in &versions[..4] {
        assert_eq!(
            conflict(refs.compare_and_swap("main", *old, root("c"))),
            Some(fifth)
        );
        assert_eq!(conflict(refs.delete("main", *old)), Some(fifth));
    }

    // A version from another life of the store fits nothing, and a version is
    // the same after a round trip through text.
    let Version { epoch, generation } = fifth.version;
    let forged = Version {
        epoch: epoch ^ 1,
        generation,
    };
    assert_eq!(
        conflict(refs.compare_and_swap("main", forged, root("c"))),
        Some(fifth)
    );
    let parsed = fifth.version.to_string().parse().unwrap();
    refs.delete("main", parsed).unwrap();

    // Any text of a legal length is a name, compared byte by byte.
    let longest = "é".repeat(longest / 2);
    let mut odd = [
        "/", "..", "A", "a", "a ", "a%", "a.b", "a/", "a/b", "a/b/c", "a/é", "a_b", "aZ", "a\0",
        "a\n", "ab", "é", "e\u{301}", "\u{ffff}", "🦀", &longest,
    ];
    for name in odd {
        assert_eq!(refs.create(name, root(name)).unwrap().root, root(name));
    }
    odd.sort_unstable();
    let long = "a".repeat(MAX_NAME_BYTES + 1);
    for name in ["", &long] {
        assert!(matches!(refs.get(name), Err(Error::Name)));
        assert!(matches!(refs.create(name, root("a")), Err(Error::Name)));
        assert!(matches!(
            refs.compare_and_swap(name, foreign, root("a")),
            Err(Error::Name)
        ));
        assert!(matches!(refs.delete(name, foreign), Err(Error::Name)));
    }

    // A listing has every match once and in order, whatever the page size.
    // Deleted names do not cut a page short.
    let gone = refs.get("a/b").unwrap().unwrap();
    refs.delete("a/b", gone.version).unwrap();
    for prefix in ["", "a", "a/", "a/b", "é", "%", "a_", "zz"] {
        let found = odd
            .iter()
            .copied()
            .filter(|name| name.starts_with(prefix) && *name != "a/b");
        let found: Vec<_> = found.collect();
        for limit in [1, 2, 3, 100] {
            assert_eq!(names(refs, prefix, limit), found, "{prefix:?} by {limit}");
        }
    }
    let after = |prefix, after| refs.list(prefix, after, NonZeroUsize::MIN).unwrap();
    assert_eq!(after("a/", "a/b")[0].0, "a/b/c");
    assert_eq!(after("a/", "A")[0].0, "a/");
    assert_eq!(after("a/", "b"), []);

    // Deleted names between two others do not end a page early.
    let sparse: Vec<_> = (0..12)
        .map(|number| format!("sparse/{number:02}"))
        .collect();
    for name in &sparse {
        let head = refs.create(name, root("a")).unwrap();
        if name != &sparse[0] && name != &sparse[11] {
            refs.delete(name, head.version).unwrap();
        }
    }
    for limit in [1, 2, 3] {
        assert_eq!(names(refs, "sparse/", limit), [&*sparse[0], &*sparse[11]]);
    }

    // Of the writers that start from one state, exactly one wins, and no
    // update is lost.
    const WRITERS: usize = 4;
    const ROUNDS: usize = 5;
    let barrier = Barrier::new(WRITERS);
    let won: Vec<Head> = thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let barrier = &barrier;
                scope.spawn(move || {
                    let refs = open();
                    let mine = |round| root(&format!("{writer}/{round}"));
                    let mut won = Vec::new();
                    barrier.wait();
                    if let Ok(head) = refs.create("race", mine(0)) {
                        won.push(head);
                    }
                    for round in 1..=ROUNDS {
                        let mut current = refs.get("race").unwrap().unwrap();
                        won.push(loop {
                            match refs.compare_and_swap("race", current.version, mine(round)) {
                                Ok(head) => break head,
                                lost => current = conflict(lost).unwrap(),
                            }
                        });
                    }
                    won
                })
            })
            .collect();
        writers
            .into_iter()
            .flat_map(|writer| writer.join().unwrap())
            .collect()
    });
    assert_eq!(won.len(), 1 + WRITERS * ROUNDS);
    let versions: HashSet<_> = won.iter().map(|head| head.version).collect();
    assert_eq!(versions.len(), won.len());
    let last = won.iter().max_by_key(|head| head.version.generation);
    assert_eq!(refs.get("race").unwrap().as_ref(), last);
}

#[test]
fn memory() {
    let refs = Arc::new(MemoryRefs::default());
    conforms(MAX_NAME_BYTES, &|| Box::new(refs.clone()));
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite() {
    use covalence_cas_refs::sqlite::SqliteRefs;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refs.db");
    conforms(MAX_NAME_BYTES, &|| {
        Box::new(SqliteRefs::open(&path).unwrap())
    });
}

#[cfg(feature = "s3")]
#[test]
fn s3() {
    use covalence_cas_refs::s3::S3Refs;

    // The server in this process names files after keys, so it needs short ones.
    let server = support::Server::start(|_| support::Reply::Send);
    conforms(64, &|| Box::new(S3Refs::new(server.store())));
}
