//! Snapshots stored in a SQLite CAS and opened read-only.

use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, Get, Put};
use covalence_lib_cid::Cid;
use covalence_lib_dasl::Value;
use covalence_sqlite_cas::verify::{Manifest, Verification};
use covalence_sqlite_search::{
    Change, Checkpoint, DocId, Entry, Error, Index, Query, Schema, Snapshot, SnapshotOptions,
    Tokenizer, Update,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn schema() -> Schema {
    Schema::new(["title", "body"]).unwrap()
}

fn id(n: u8) -> DocId {
    DocId::new([n; 32]).unwrap()
}

/// A put of a DASL record projected with `schema`, which may leave `body`
/// out.
fn put(schema: &Schema, n: u8, seq: u64, title: &str, body: &str) -> Update {
    let record = Value::Map(
        [("title", title), ("body", body)]
            .map(|(k, v)| (k.to_owned(), Value::String(v.into())))
            .into(),
    );
    let document = schema.project(&record).unwrap();
    let source = record.cid().unwrap().into();
    Update {
        id: id(n),
        seq,
        change: Change::Put { source, document },
    }
}

fn checkpoint(seq: u64) -> Checkpoint {
    let source = Value::Integer(seq as i64).cid().unwrap().into();
    Checkpoint { seq, source }
}

#[test]
fn snapshots_in_a_sqlite_store_answer_as_the_index_did() -> Result {
    let dir = tempfile::tempdir()?;
    let store = dir.path().join("store.db");
    let schema = schema();
    let mut index = Index::open(dir.path().join("search.db"), schema.clone())?;
    index.apply(
        checkpoint(1),
        [
            put(&schema, 1, 1, "Walnut", "tree nut"),
            put(&schema, 2, 1, "Almond", "stone fruit nut"),
        ],
    )?;
    let cid = index.snapshot(&SqliteCas::open(&store)?)?;

    // Later changes to the index do not reach the snapshot.
    index.apply(checkpoint(2), [put(&schema, 3, 1, "Hazel", "nut")])?;

    // Read it back through a store opened read-only.
    let cas: Arc<dyn Cas> = Arc::new(SqliteCas::open_read_only(&store)?);
    let snapshot = Snapshot::open(
        cas.clone(),
        &cid,
        SnapshotOptions::default(),
        schema.clone(),
    )?;
    assert_eq!(snapshot.cid(), &cid);
    assert_eq!(snapshot.checkpoint()?, Some(checkpoint(1)));
    let nuts = snapshot.search(&Query::words("nut"), 10)?;
    assert_eq!(nuts.len(), 2);
    assert!(snapshot.search(&Query::words("hazel"), 10)?.is_empty());
    assert!(matches!(
        snapshot.entry(&id(1))?,
        Some(Entry::Live { seq: 1, .. })
    ));
    assert_eq!(snapshot.entry(&id(3))?, None);

    // Range reads checked against a manifest give the same answers.
    let bytes = cas.get(&cid)?.expect("stored");
    let memory = Arc::new(MemoryCas::default());
    let database: Cid = memory.put(bytes.clone())?;
    let manifest = Manifest::blake3(4096, &bytes)?;
    let options = SnapshotOptions::new().verification(Verification::manifest(manifest));
    let ranged = Snapshot::open(memory, &database, options, schema)?;
    assert_eq!(ranged.search(&Query::words("nut"), 10)?, nuts);
    Ok(())
}

#[test]
fn snapshots_check_the_expected_schema() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    let cas = Arc::new(MemoryCas::default());
    let cid = index.snapshot(&*cas)?;
    for other in [
        Schema::new(["title"])?,
        schema.clone().with_tokenizer(Tokenizer::Porter),
    ] {
        let error = Snapshot::open(cas.clone(), &cid, SnapshotOptions::default(), other);
        assert!(matches!(error, Err(Error::Layout { .. })));
    }

    // A SQLite file that is not an index is refused as one.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("other.db");
    covalence_lib_sqlite::Connection::open(&path)?.execute_batch("CREATE TABLE t (x)")?;
    let other: Cid = cas.put(std::fs::read(&path)?.into())?;
    let error = Snapshot::open(
        cas.clone(),
        &other,
        SnapshotOptions::default(),
        schema.clone(),
    );
    assert!(matches!(error, Err(Error::Layout { .. })));

    // A CID the store lacks fails as the snapshot reader reports it.
    let missing: Cid = Value::Integer(404).cid()?.into();
    let error = Snapshot::open(cas, &missing, SnapshotOptions::default(), schema);
    assert!(matches!(error, Err(Error::Snapshot { .. })));
    Ok(())
}

/// Text that only a deleted or replaced version held, and text outside the
/// allowlist, is not in a snapshot's bytes.
#[test]
fn snapshots_hold_no_deleted_or_unlisted_text() -> Result {
    let schema = Schema::new(["title"])?;
    let mut index = Index::open_in_memory(schema.clone())?;
    let updates = (1..=20).map(|n| put(&schema, n, 1, &format!("keep{n} xylophonic"), "unlisted"));
    index.apply(checkpoint(1), updates)?;
    // Each in its own batch, as a stream of small changes would arrive.
    for n in 1..=20 {
        let only = if n == 1 { "quokka" } else { "" };
        let edit = put(&schema, n, 2, &format!("keep{n} marimba {only}"), "");
        index.apply(checkpoint(1 + u64::from(n)), [edit])?;
    }
    index.apply(
        checkpoint(30),
        [Update {
            id: id(1),
            seq: 3,
            change: Change::Delete,
        }],
    )?;
    let cas = MemoryCas::default();
    let cid = index.snapshot(&cas)?;
    let bytes = cas.get(&cid)?.expect("stored");
    let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    assert!(contains(b"marimba"), "live tokens are stored");
    assert!(!contains(b"xylophonic"), "replaced tokens are gone");
    assert!(!contains(b"quokka"), "deleted tokens are gone");
    assert!(!contains(b"unlisted"), "unlisted fields are never stored");
    Ok(())
}
