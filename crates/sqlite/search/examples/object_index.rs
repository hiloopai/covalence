//! Keep a search index in step with object-index snapshots, then publish a
//! read-only snapshot of it to a SQLite store.
//!
//! - Document IDs are the 32-byte object IDs.
//! - Each object's source CID is the content link in the index's primary
//!   object map, so a replayed snapshot is recognized without reading text.
//! - A change's sequence number, and the checkpoint, is the position of the
//!   object-index snapshot in the caller's own ordered history.
//!
//! Run with `cargo run -p covalence-sqlite-search --example object_index`.

use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{ObjectId, ObjectIndex};
use covalence_cas_prolly::Map;
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;
use covalence_sqlite_search::{
    Change, Checkpoint, DocId, Index, Query, Schema, Snapshot, SnapshotOptions, Update,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The updates that take `index` from the object map of `old` to that of
/// `new`, at sequence number `seq`.
fn updates(
    cas: &Arc<dyn Cas>,
    schema: &Schema,
    old: Option<&ObjectIndex>,
    new: &ObjectIndex,
    seq: u64,
) -> Result<Vec<Update>> {
    let new_map = Map::open(cas.clone(), new.objects_root());
    let old_map = match old {
        Some(old) => new_map.at(old.objects_root()),
        None => Map::empty(cas.clone())?,
    };
    let mut updates = Vec::new();
    for change in old_map.diff_iter(&new_map)? {
        let change = change?;
        let id = DocId::new(&change.key)?;
        let change = match change.new {
            Some(Value::Link(link)) => {
                let fact = cas.get_fact(&link.into())?.ok_or("missing object")?;
                Change::Put {
                    source: link.into(),
                    document: schema.project(&Value::from_fact(&fact)?)?,
                }
            }
            Some(_) => return Err("an object entry is not a link".into()),
            None => Change::Delete,
        };
        updates.push(Update { id, seq, change });
    }
    Ok(updates)
}

fn note(title: &str, body: &str) -> Value {
    Value::Map(BTreeMap::from([
        ("title".into(), Value::String(title.into())),
        ("body".into(), Value::String(body.into())),
        ("owner".into(), Value::String("not indexed".into())),
    ]))
}

fn main() -> Result {
    let cas = MemoryCas::default().into_dyn();
    let schema = Schema::new(["title", "body"])?;
    let mut index = Index::open_in_memory(schema.clone())?;

    let a = ObjectId(O256::from_array([1; 32]));
    let b = ObjectId(O256::from_array([2; 32]));
    let first = ObjectIndex::empty(cas.clone())?
        .put(a, &note("Garden plan", "tomatoes and beans"))?
        .put(b, &note("Shopping", "beans, rice"))?;
    let second = first.put(a, &note("Garden plan", "tomatoes and squash"))?;

    let mut previous = None;
    for (seq, state) in [(1, &first), (2, &second)] {
        let updates = updates(&cas, &schema, previous, state, seq)?;
        let checkpoint = Checkpoint {
            seq,
            source: state.root().into(),
        };
        let outcomes = index.apply(checkpoint, updates)?;
        println!("snapshot {seq}: {outcomes:?}");
        previous = Some(state);
    }
    // Applying the last snapshot again changes nothing.
    let again = updates(&cas, &schema, Some(&first), &second, 2)?;
    let checkpoint = Checkpoint {
        seq: 2,
        source: second.root().into(),
    };
    println!("replay: {:?}", index.apply(checkpoint, again)?);

    let beans = index.search(&Query::words("beans"), 10)?;
    println!(
        "beans: {:?}",
        beans.iter().map(|hit| &hit.id).collect::<Vec<_>>()
    );

    // Publish a snapshot to a SQLite store, and read it back read-only.
    let dir = tempfile::tempdir()?;
    let store = dir.path().join("store.db");
    let cid = index.snapshot(&SqliteCas::open(&store)?)?;
    let store: Arc<dyn Cas> = Arc::new(SqliteCas::open_read_only(&store)?);
    let snapshot = Snapshot::open(store, &cid, SnapshotOptions::default(), schema)?;
    let squash = snapshot.search(&Query::words("squash"), 10)?;
    println!(
        "snapshot {cid}: squash: {:?}",
        squash.iter().map(|hit| &hit.id).collect::<Vec<_>>()
    );
    assert_eq!(snapshot.checkpoint()?, index.checkpoint()?);
    Ok(())
}

#[test]
fn example_runs() -> Result {
    main()
}
