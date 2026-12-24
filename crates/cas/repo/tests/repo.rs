use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use covalence_cas_client::record::{self, Record};
use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_refs::{self as refs, Head, MemoryRefs, Refs, Root, Version, sqlite::SqliteRefs};
use covalence_cas_repo::{
    Commit, Error, Link, LtHash, MAX_RECORD_BYTES, RecordPath, Repo, Snapshot, Swap, Write,
};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, GetExt, Put};
use covalence_lib_dasl::Value;

const NOTE: &str = "com.example.note";

fn typed(collection: &str, text: &str) -> Value {
    Value::Map(BTreeMap::from([
        ("$type".into(), Value::String(collection.into())),
        ("text".into(), Value::String(text.into())),
    ]))
}

fn note(text: &str) -> Value {
    typed(NOTE, text)
}

fn path(rkey: &str) -> RecordPath {
    format!("{NOTE}/{rkey}").parse().unwrap()
}

fn repo(cas: Arc<dyn Cas>, refs: Arc<dyn Refs>) -> Repo {
    let space = "at:space/did:plc:org/com.example.group/default";
    let author = "did:plc:amy".parse().unwrap();
    Repo::new(cas, refs, "amy", space.parse().unwrap(), author)
}

fn memory() -> (Arc<dyn Cas>, Repo) {
    let cas = MemoryCas::default().into_dyn();
    let repo = repo(cas.clone(), Arc::new(MemoryRefs::default()));
    (cas, repo)
}

fn paths(snapshot: &Snapshot, collection: Option<&str>) -> Vec<String> {
    let collection = collection.map(|nsid| nsid.parse().unwrap());
    let records = snapshot.list(collection.as_ref()).unwrap();
    records.map(|entry| entry.unwrap().0.to_string()).collect()
}

fn conflict<T>(result: Result<T, Error>) -> (Option<String>, Option<Link>) {
    match result {
        Err(Error::Conflict { path, current }) => (path.map(|path| path.to_string()), current),
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("expected a conflict"),
    }
}

#[test]
fn a_call_makes_all_of_its_writes_or_none() {
    let (cas, repo) = memory();
    assert!(repo.head().unwrap().is_none());
    let first = repo
        .apply([Write::create(path("a"), note("one"))], None)
        .unwrap()
        .snapshot;
    let one = first.get(&path("a")).unwrap().unwrap();
    let blocks = || cas.stats().unwrap();
    let before = blocks();

    // Each refusal names the record and what was there, and stores nothing.
    let refused = [
        Write::create(path("a"), note("two")),
        Write::delete(path("a")).swap(Swap::Is(first.cid())),
    ];
    for write in refused {
        let writes = [Write::create(path("b"), note("b")), write];
        let expected = (Some(path("a").to_string()), Some(one));
        assert_eq!(conflict(repo.apply(writes, None)), expected);
    }
    let missing = Write::delete(path("b")).swap(Swap::Is(one));
    let expected = (Some(path("b").to_string()), None);
    assert_eq!(conflict(repo.apply([missing], None)), expected);
    let twice = [Write::delete(path("a")), Write::put(path("a"), note("x"))];
    let error = repo.apply(twice, None).unwrap_err();
    assert!(matches!(error, Error::Duplicate { path: at } if at == path("a")));
    assert_eq!(repo.head().unwrap().unwrap().cid(), first.cid());

    // Records that already are as written make no commit.
    let same = [Write::put(path("a"), note("one")), Write::delete(path("b"))];
    let applied = repo.apply(same, None).unwrap();
    assert!(applied.ops.is_empty());
    assert_eq!(applied.snapshot.cid(), first.cid());
    assert_eq!(blocks(), before);

    let writes = [
        Write::put(path("b"), note("b")),
        Write::put(path("a"), note("two")).swap(Swap::Is(one)),
    ];
    let applied = repo.apply(writes, Some(first.cid())).unwrap();
    let second = applied.snapshot;
    let changed: Vec<_> = applied.ops.iter().map(|op| op.path.clone()).collect();
    assert_eq!(changed, [path("a"), path("b")]);
    assert_eq!(
        (applied.ops[0].prev, applied.ops[1].prev),
        (Some(one), None)
    );
    assert!(second.commit().rev > first.commit().rev);
    assert_eq!(second.read(&path("a")).unwrap(), Some(note("two")));

    // The first state still reads as it was.
    assert_eq!(first.read(&path("a")).unwrap(), Some(note("one")));
    assert_eq!(first.read(&path("b")).unwrap(), None);
    // A writer that decided from an old state is refused, even for a record
    // that did not change.
    let stale = repo.apply([Write::put(path("c"), note("c"))], Some(first.cid()));
    assert_eq!(conflict(stale), (None, Some(second.cid())));
}

#[test]
fn records_are_typed_maps_of_a_limited_size() {
    let (_, repo) = memory();
    let wrapped = note("").encode().unwrap().len();
    let largest = "x".repeat(MAX_RECORD_BYTES - wrapped - 4);
    let create = |value| repo.apply([Write::create(path("a"), value)], None);
    for bad in [
        Value::Null,
        Value::Map(BTreeMap::new()),
        typed("com.example.other", "a"),
        note(&format!("{largest}x")),
    ] {
        assert!(matches!(create(bad), Err(Error::Record { .. })));
    }
    assert!(repo.head().unwrap().is_none());
    let snapshot = create(note(&largest)).unwrap().snapshot;
    assert_eq!(snapshot.read(&path("a")).unwrap(), Some(note(&largest)));
}

#[test]
fn operations_between_any_two_states_lead_from_one_digest_to_the_other() {
    let (_, repo) = memory();
    // A collection that another's name starts sorts by the whole path.
    let other: RecordPath = format!("{NOTE}.sub/a").parse().unwrap();
    let mut states = Vec::new();
    for step in 0..40_u32 {
        let mut writes = vec![Write::put(
            path(&(step * 7 % 13).to_string()),
            note(&step.to_string()),
        )];
        if step % 3 == 0 {
            writes.push(Write::delete(path(&(step % 13).to_string())));
        }
        if step % 5 == 0 {
            let value = typed(&format!("{NOTE}.sub"), &step.to_string());
            writes.push(Write::put(other.clone(), value));
        }
        writes.dedup_by(|a, b| a.path == b.path);
        states.push(repo.apply(writes, None).unwrap().snapshot);
    }
    let last = states.last().unwrap();
    for from in &states {
        for (from, to) in [(from, last), (last, from)] {
            let mut state = from.commit().state.clone();
            for op in to.ops_since(from).unwrap() {
                assert_ne!(op.cid, op.prev);
                op.apply_to(&mut state);
            }
            assert_eq!(state, to.commit().state);
            to.verify().unwrap();
        }
    }
    assert!(last.ops_since(last).unwrap().is_empty());
    let all = paths(last, None);
    assert!(all.is_sorted());
    assert_eq!(all[0], other.to_string());
    assert_eq!(paths(last, Some(NOTE)), all[1..]);
    assert!(paths(last, Some("com.example.not")).is_empty());
}

#[test]
fn writers_of_different_records_all_succeed() {
    const WRITERS: usize = 4;
    const RECORDS: usize = 8;
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("repo.db");
    let open = || {
        let cas = SqliteCas::open(&file).unwrap().into_dyn();
        repo(cas, Arc::new(SqliteRefs::open(&file).unwrap()))
    };
    open();
    thread::scope(|scope| {
        for writer in 0..WRITERS {
            let repo = open();
            scope.spawn(move || {
                for record in 0..RECORDS {
                    let path = path(&format!("{writer}-{record}"));
                    let write = Write::create(path, note(&record.to_string()));
                    assert_eq!(repo.apply([write], None).unwrap().ops.len(), 1);
                }
            });
        }
    });
    // Of writers of one record, only one creates it.
    let created: usize = thread::scope(|scope| {
        let create = |writer: usize| {
            let repo = open();
            move || {
                let write = Write::create(path("one"), note(&writer.to_string()));
                match repo.apply([write], None) {
                    Ok(_) => 1,
                    error => {
                        assert_eq!(conflict(error).0, Some(path("one").to_string()));
                        0
                    }
                }
            }
        };
        let threads: Vec<_> = (0..WRITERS).map(|n| scope.spawn(create(n))).collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert_eq!(created, 1);
    let head = open().head().unwrap().unwrap();
    head.verify().unwrap();
    assert_eq!(paths(&head, None).len(), WRITERS * RECORDS + 1);
}

/// Refs that lose every race, or a reply.
struct Faulty {
    refs: MemoryRefs,
    race: AtomicBool,
    lose_reply: AtomicBool,
}

impl Faulty {
    fn fault(&self, moved: Result<Head, refs::Error>) -> Result<Head, refs::Error> {
        if self.lose_reply.load(Ordering::Relaxed) {
            return Err(refs::Error::Backend {
                source: "timed out".into(),
            });
        }
        moved
    }
}

impl Refs for Faulty {
    fn get(&self, name: &str) -> Result<Option<Head>, refs::Error> {
        self.refs.get(name)
    }
    fn create(&self, name: &str, root: Root) -> Result<Head, refs::Error> {
        self.fault(self.refs.create(name, root))
    }
    fn compare_and_swap(
        &self,
        name: &str,
        expected: Version,
        root: Root,
    ) -> Result<Head, refs::Error> {
        if self.race.load(Ordering::Relaxed) {
            let current = self.refs.get(name)?;
            return Err(refs::Error::Conflict { current });
        }
        self.fault(self.refs.compare_and_swap(name, expected, root))
    }
    fn delete(&self, name: &str, expected: Version) -> Result<(), refs::Error> {
        self.refs.delete(name, expected)
    }
    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, refs::Error> {
        self.refs.list(prefix, after, limit)
    }
}

#[test]
fn a_lost_race_changes_nothing_and_a_lost_reply_is_not_retried() {
    let refs = Arc::new(Faulty {
        refs: MemoryRefs::default(),
        race: AtomicBool::new(false),
        lose_reply: AtomicBool::new(false),
    });
    let repo = repo(MemoryCas::default().into_dyn(), refs.clone());
    let put = |text: &str| repo.apply([Write::put(path("a"), note(text))], None);
    put("one").unwrap();

    refs.race.store(true, Ordering::Relaxed);
    let error = put("two").unwrap_err();
    assert!(matches!(
        error,
        Error::Ref {
            source: refs::Error::Conflict { .. }
        }
    ));
    let read = || repo.head().unwrap().unwrap().read(&path("a")).unwrap();
    assert_eq!(read(), Some(note("one")));
    refs.race.store(false, Ordering::Relaxed);

    // The write was applied, and the caller must read to learn that.
    refs.lose_reply.store(true, Ordering::Relaxed);
    let error = put("two").unwrap_err();
    assert!(matches!(
        error,
        Error::Ref {
            source: refs::Error::Backend { .. }
        }
    ));
    assert_eq!(read(), Some(note("two")));
}

#[test]
fn a_commit_has_one_form_and_is_bound_to_its_repository() {
    let refs: Arc<dyn Refs> = Arc::new(MemoryRefs::default());
    let cas = MemoryCas::default().into_dyn();
    let amy = repo(cas.clone(), refs.clone());
    let snapshot = amy
        .apply([Write::create(path("a"), note("one"))], None)
        .unwrap()
        .snapshot;

    let block = cas.get_fact(&snapshot.cid().into()).unwrap().unwrap();
    let Value::Map(fields) = Value::decode(block.bytes()).unwrap() else {
        panic!("expected a map");
    };
    let commit = snapshot.commit();
    let expected = [
        ("$type", Value::String("vc.cov.repo.commit".into())),
        ("records", Value::Link(commit.records.link())),
        ("repo", Value::String("did:plc:amy".into())),
        ("rev", Value::String(commit.rev.to_string())),
        (
            "space",
            Value::String("at:space/did:plc:org/com.example.group/default".into()),
        ),
        ("state", Value::Bytes(commit.state.state().to_vec().into())),
    ];
    assert_eq!(fields, expected.map(|(k, v)| (k.into(), v)).into());

    // Another repository's ref, or one of its states, is refused.
    let space = commit.space.clone();
    let bob = Repo::new(
        cas.clone(),
        refs,
        "amy",
        space.clone(),
        "did:plc:bob".parse().unwrap(),
    );
    assert!(matches!(bob.head(), Err(Error::Foreign { commit }) if commit == snapshot.cid()));
    let write = Write::put(path("a"), note("bob"));
    assert!(matches!(
        bob.apply([write.clone()], None),
        Err(Error::Foreign { .. })
    ));
    let own = Repo::new(
        cas.clone(),
        Arc::new(MemoryRefs::default()),
        "bob",
        space,
        "did:plc:bob".parse().unwrap(),
    );
    let other = own.apply([write], None).unwrap().snapshot;
    assert!(matches!(
        other.ops_since(&snapshot),
        Err(Error::Foreign { .. })
    ));

    // A block that is not a commit, and commits that do not fit their records.
    let store = |commit: &Commit| {
        cas.put(commit.encode().unwrap().into()).unwrap();
        Snapshot::open(cas.clone(), commit.link().unwrap().link()).unwrap()
    };
    let record = snapshot.get(&path("a")).unwrap().unwrap();
    assert!(Snapshot::open(cas.clone(), record).is_err());
    let forged = store(&Commit {
        state: LtHash::default(),
        ..commit.clone()
    });
    assert!(matches!(forged.verify(), Err(Error::Malformed { .. })));
    for (key, value) in [("no path", Value::Link(record)), ("a.b.c/d", Value::Null)] {
        let map = Map::build(cas.clone(), [(key.into(), value)]).unwrap();
        let forged = store(&Commit {
            records: map.root().try_into().unwrap(),
            ..commit.clone()
        });
        let entry = forged.list(None).unwrap().next().unwrap();
        assert!(matches!(entry, Err(Error::Malformed { .. })));
    }
}

#[test]
fn an_erased_record_is_missing_and_not_absent() {
    let (cas, repo) = memory();
    let first = repo
        .apply([Write::create(path("a"), note("private"))], None)
        .unwrap()
        .snapshot;
    let cid = first.get(&path("a")).unwrap().unwrap();
    let last = repo
        .apply([Write::delete(path("a"))], None)
        .unwrap()
        .snapshot;
    cas.erase(&[cid.raw_blake3().unwrap()]).unwrap();
    assert_eq!(last.read(&path("a")).unwrap(), None);
    // The old state still lists the record, and says that its block is gone.
    assert_eq!(first.get(&path("a")).unwrap(), Some(cid));
    assert!(matches!(
        first.read(&path("a")),
        Err(Error::Block { source: record::Error::Missing { link, .. } }) if link == cid
    ));
    first.verify().unwrap();
    // Writing it again stores it again.
    let write = Write::create(path("a"), note("private"));
    let again = repo.apply([write], None).unwrap().snapshot;
    assert_eq!(again.read(&path("a")).unwrap(), Some(note("private")));
}
