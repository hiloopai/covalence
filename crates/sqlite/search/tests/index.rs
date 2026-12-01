//! Update, checkpoint, projection and query rules of a local index.

use std::collections::BTreeMap;

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::Cid;
use covalence_lib_dasl::Value;
use covalence_sqlite_search::{
    Change, Checkpoint, DocId, Entry, Error, Index, Outcome, Query, Schema, Snapshot,
    SnapshotOptions, Tokenizer, Update,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn schema() -> Schema {
    Schema::new(["title", "body"]).unwrap()
}

fn id(n: u8) -> DocId {
    DocId::new([n; 32]).unwrap()
}

/// A source record and its CID, as a consumer would read it from a store.
fn record(title: &str, body: &str) -> (Value, Cid) {
    let value = Value::Map(BTreeMap::from([
        ("title".into(), Value::String(title.into())),
        ("body".into(), Value::String(body.into())),
        ("secret".into(), Value::String("hunter2secret".into())),
    ]));
    let cid = value.cid().unwrap().into();
    (value, cid)
}

fn put(schema: &Schema, n: u8, seq: u64, title: &str, body: &str) -> Update {
    let (value, source) = record(title, body);
    Update {
        id: id(n),
        seq,
        change: Change::Put {
            source,
            document: schema.project(&value).unwrap(),
        },
    }
}

fn delete(n: u8, seq: u64) -> Update {
    Update {
        id: id(n),
        seq,
        change: Change::Delete,
    }
}

fn checkpoint(seq: u64) -> Checkpoint {
    let source = Value::Integer(seq as i64).cid().unwrap().into();
    Checkpoint { seq, source }
}

fn ids(index: &Index, words: &str) -> Vec<DocId> {
    let hits = index.search(&Query::words(words), 100).unwrap();
    hits.into_iter().map(|hit| hit.id).collect()
}

#[test]
fn edits_replace_text_and_keep_identity() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    let first = put(&schema, 1, 1, "Apples", "red fruit");
    let outcomes = index.apply(checkpoint(1), [first.clone()])?;
    assert_eq!(outcomes, [Outcome::Applied]);
    assert_eq!(ids(&index, "apples"), [id(1)]);

    // Replaying the same update changes nothing.
    assert_eq!(index.apply(checkpoint(1), [first])?, [Outcome::Unchanged]);

    // An edit replaces the old text.
    let edit = put(&schema, 1, 2, "Pears", "green fruit");
    assert_eq!(
        index.apply(checkpoint(2), [edit.clone()])?,
        [Outcome::Applied]
    );
    assert!(ids(&index, "apples").is_empty());
    assert_eq!(ids(&index, "pears"), [id(1)]);
    let Change::Put { source, .. } = edit.change else {
        unreachable!()
    };
    assert_eq!(index.entry(&id(1))?, Some(Entry::Live { seq: 2, source }));

    // The edit's hit names the version that matched.
    let hits = index.search(&Query::words("green"), 10)?;
    assert_eq!((hits[0].seq, hits[0].source), (2, source));
    Ok(())
}

#[test]
fn stale_updates_are_ignored() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    index.apply(checkpoint(1), [put(&schema, 1, 5, "Newer", "")])?;
    let outcomes = index.apply(checkpoint(2), [put(&schema, 1, 4, "Older", "")])?;
    assert_eq!(outcomes, [Outcome::Stale]);
    assert_eq!(ids(&index, "newer"), [id(1)]);
    assert!(ids(&index, "older").is_empty());
    Ok(())
}

#[test]
fn deletes_leave_tombstones_that_block_resurrection() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    index.apply(checkpoint(1), [put(&schema, 1, 1, "Kiwi", "")])?;
    assert_eq!(
        index.apply(checkpoint(2), [delete(1, 2)])?,
        [Outcome::Applied]
    );
    assert!(ids(&index, "kiwi").is_empty());
    assert_eq!(index.entry(&id(1))?, Some(Entry::Deleted { seq: 2 }));

    // A replayed delete is unchanged, and an older put is stale.
    let outcomes = index.apply(
        checkpoint(2),
        [delete(1, 2), put(&schema, 1, 1, "Kiwi", "")],
    )?;
    assert_eq!(outcomes, [Outcome::Unchanged, Outcome::Stale]);
    assert!(ids(&index, "kiwi").is_empty());

    // A newer put recreates the document under the same ID.
    let outcomes = index.apply(checkpoint(3), [put(&schema, 1, 3, "Kiwi again", "")])?;
    assert_eq!(outcomes, [Outcome::Applied]);
    assert_eq!(ids(&index, "kiwi"), [id(1)]);
    Ok(())
}

#[test]
fn a_delete_that_arrives_first_still_wins() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    // The delete at 7 arrives before the put at 6 that it removes.
    let outcomes = index.apply(
        checkpoint(1),
        [delete(1, 7), put(&schema, 1, 6, "Late", "")],
    )?;
    assert_eq!(outcomes, [Outcome::Applied, Outcome::Stale]);
    assert_eq!(index.entry(&id(1))?, Some(Entry::Deleted { seq: 7 }));
    assert!(ids(&index, "late").is_empty());
    Ok(())
}

#[test]
fn updates_in_one_batch_apply_in_order() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    let outcomes = index.apply(
        checkpoint(1),
        [
            put(&schema, 1, 1, "One", ""),
            put(&schema, 1, 3, "Three", ""),
            put(&schema, 1, 2, "Two", ""),
        ],
    )?;
    assert_eq!(
        outcomes,
        [Outcome::Applied, Outcome::Applied, Outcome::Stale]
    );
    assert_eq!(ids(&index, "three"), [id(1)]);
    assert!(ids(&index, "two").is_empty());
    Ok(())
}

#[test]
fn conflicting_versions_roll_back_the_batch() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    index.apply(checkpoint(1), [put(&schema, 1, 1, "Fig", "")])?;

    // Same document and seq, other source: nothing of the batch is kept.
    let error = index
        .apply(
            checkpoint(2),
            [
                put(&schema, 2, 1, "Date", ""),
                put(&schema, 1, 1, "Plum", ""),
            ],
        )
        .unwrap_err();
    assert!(matches!(error, Error::Conflict { seq: 1, .. }), "{error}");
    assert!(ids(&index, "date").is_empty());
    assert_eq!(index.entry(&id(2))?, None);
    assert_eq!(index.checkpoint()?, Some(checkpoint(1)));

    // A put and a delete at the same seq conflict too.
    let error = index.apply(checkpoint(2), [delete(1, 1)]).unwrap_err();
    assert!(matches!(error, Error::Conflict { .. }), "{error}");
    assert_eq!(ids(&index, "fig"), [id(1)]);
    Ok(())
}

#[test]
fn checkpoints_only_move_forward() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    assert_eq!(index.checkpoint()?, None);
    index.apply(checkpoint(5), [])?;

    let error = index
        .apply(checkpoint(4), [put(&schema, 1, 1, "Lime", "")])
        .unwrap_err();
    assert!(matches!(
        error,
        Error::CheckpointRegressed {
            stored: 5,
            given: 4
        }
    ));
    assert_eq!(index.entry(&id(1))?, None);

    let other = Checkpoint {
        seq: 5,
        source: checkpoint(6).source,
    };
    let error = index.apply(other, []).unwrap_err();
    assert!(matches!(error, Error::CheckpointConflict { seq: 5 }));

    // The same checkpoint again is a replay.
    index.apply(checkpoint(5), [put(&schema, 1, 1, "Lime", "")])?;
    assert_eq!(index.checkpoint()?, Some(checkpoint(5)));
    index.apply(checkpoint(9), [])?;
    assert_eq!(index.checkpoint()?, Some(checkpoint(9)));
    Ok(())
}

#[test]
fn only_allowlisted_fields_are_searchable() -> Result {
    let schema = Schema::new(["title"])?;
    let mut index = Index::open_in_memory(schema.clone())?;
    // `body` and `secret` are in the source but not in the schema.
    index.apply(checkpoint(1), [put(&schema, 1, 1, "Quince", "orchard")])?;
    assert_eq!(ids(&index, "quince"), [id(1)]);
    assert!(ids(&index, "orchard").is_empty());
    assert!(ids(&index, "hunter2secret").is_empty());

    // Allowlisted fields must hold text.
    let typed = Value::Map(BTreeMap::from([("title".into(), Value::Integer(1))]));
    assert!(matches!(
        schema.project(&typed),
        Err(Error::Projection { .. })
    ));
    assert!(matches!(
        schema.project(&Value::String("title".into())),
        Err(Error::Projection { .. })
    ));
    assert!(matches!(
        schema.document([("body", "x")]),
        Err(Error::UnknownField { .. })
    ));
    Ok(())
}

#[test]
fn documents_must_come_from_the_index_schema() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema)?;
    let other = Schema::new(["title"])?;
    let update = put(&other, 1, 1, "Melon", "");
    let error = index.apply(checkpoint(1), [update]).unwrap_err();
    assert!(matches!(error, Error::SchemaMismatch));
    Ok(())
}

#[test]
fn reopening_checks_the_schema_and_keeps_state() -> Result {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("search.db");
    let schema = schema();
    {
        let mut index = Index::open(&path, schema.clone())?;
        index.apply(checkpoint(1), [put(&schema, 1, 1, "Cherry", "")])?;
    }
    let index = Index::open(&path, schema.clone())?;
    assert_eq!(ids(&index, "cherry"), [id(1)]);
    assert_eq!(index.checkpoint()?, Some(checkpoint(1)));
    drop(index);

    for other in [
        Schema::new(["title"])?,
        Schema::new(["body", "title"])?,
        schema.with_tokenizer(Tokenizer::Porter),
    ] {
        let error = Index::open(&path, other).unwrap_err();
        assert!(matches!(error, Error::Layout { .. }), "{error}");
    }

    // A database with other tables is not taken over.
    let foreign = dir.path().join("foreign.db");
    covalence_lib_sqlite::Connection::open(&foreign)?
        .execute_batch("CREATE TABLE search_meta (x INTEGER)")?;
    assert!(matches!(
        Index::open(&foreign, Schema::new(["title"])?),
        Err(Error::Layout { .. })
    ));
    Ok(())
}

#[test]
fn sqlite_keywords_are_searchable_fields() -> Result {
    let fields = ["from", "select", "values", "order", "and", "body"];
    let schema = Schema::new(fields)?;
    assert_eq!(schema.fields().collect::<Vec<_>>(), fields);

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("search.db");
    let mut index = Index::open(&path, schema.clone())?;
    let mut updates = Vec::new();
    for (field, n) in [("body", 1), ("from", 2), ("and", 3)] {
        let value = Value::Map(BTreeMap::from([(
            field.into(),
            Value::String("basil".into()),
        )]));
        updates.push(Update {
            id: id(n),
            seq: 1,
            change: Change::Put {
                source: value.cid()?.into(),
                document: schema.project(&value)?,
            },
        });
    }
    assert_eq!(index.apply(checkpoint(1), updates)?, [Outcome::Applied; 3]);
    let query = Query::words("basil").in_fields(["from", "and"]);
    let hits = index.search(&query, 2)?;
    assert_eq!(
        hits.iter().map(|hit| &hit.id).collect::<Vec<_>>(),
        [&id(2), &id(3)]
    );
    drop(index);

    let mut index = Index::open(&path, schema.clone())?;
    assert_eq!(index.search(&query, 1)?, hits[..1]);

    let cas = MemoryCas::default().into_dyn();
    let cid = index.snapshot(&*cas)?;
    let snapshot = Snapshot::open(cas, &cid, SnapshotOptions::default(), schema)?;
    assert_eq!(snapshot.search(&query, 1)?, hits[..1]);
    Ok(())
}

#[test]
fn internal_column_names_are_rejected_by_schema() {
    for field in ["rank", "rowid", "oid", "_rowid_", "search_text", "id"] {
        assert!(
            matches!(Schema::new([field]), Err(Error::Schema { .. })),
            "{field}"
        );
    }
}

#[test]
fn unicode61_folds_case_and_diacritics_but_does_not_stem() -> Result {
    let schema = Schema::new(["body"])?;
    let mut index = Index::open_in_memory(schema.clone())?;
    let document = schema.document([("body", "Café RUNNING Ærø")])?;
    let source = Value::Integer(1).cid()?.into();
    let change = Change::Put { source, document };
    index.apply(
        checkpoint(1),
        [Update {
            id: id(1),
            seq: 1,
            change,
        }],
    )?;
    assert_eq!(ids(&index, "cafe"), [id(1)]);
    assert_eq!(ids(&index, "CAFÉ"), [id(1)]);
    assert_eq!(ids(&index, "running"), [id(1)]);
    assert!(ids(&index, "run").is_empty());
    Ok(())
}

#[test]
fn porter_stems_english() -> Result {
    let schema = Schema::new(["body"])?.with_tokenizer(Tokenizer::Porter);
    let mut index = Index::open_in_memory(schema.clone())?;
    let document = schema.document([("body", "Running Cafés")])?;
    let source = Value::Integer(1).cid()?.into();
    let change = Change::Put { source, document };
    index.apply(
        checkpoint(1),
        [Update {
            id: id(1),
            seq: 1,
            change,
        }],
    )?;
    assert_eq!(ids(&index, "run"), [id(1)]);
    assert_eq!(ids(&index, "runs"), [id(1)]);
    assert_eq!(ids(&index, "cafe"), [id(1)]);
    Ok(())
}

#[test]
fn queries_quote_words_and_restrict_fields() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    index.apply(
        checkpoint(1),
        [
            put(&schema, 1, 1, "Orange", "citrus OR not"),
            put(&schema, 2, 1, "Lemon", "orange peel"),
        ],
    )?;
    // Every word must match.
    assert_eq!(ids(&index, "orange peel"), [id(2)]);
    // `OR` is a word here, not an operator.
    assert_eq!(ids(&index, "citrus OR"), [id(1)]);
    // Quotes, stars and colons are text too.
    assert!(ids(&index, "\"orange* title:x").is_empty());
    // Raw FTS5 syntax has operators.
    let raw = index.search(&Query::raw("citrus OR peel"), 10)?;
    assert_eq!(raw.len(), 2);
    assert!(matches!(
        index.search(&Query::raw("citrus AND"), 10),
        Err(Error::Sqlite { .. })
    ));

    let titled = index.search(&Query::words("orange").in_fields(["title"]), 10)?;
    assert_eq!(
        titled.into_iter().map(|h| h.id).collect::<Vec<_>>(),
        [id(1)]
    );
    let error = index
        .search(&Query::words("orange").in_fields(["secret"]), 10)
        .unwrap_err();
    assert!(matches!(error, Error::UnknownField { .. }));

    assert!(index.search(&Query::words("  "), 10)?.is_empty());
    // FTS5 ignores a word that has no tokens, such as punctuation.
    assert_eq!(ids(&index, "!!! peel"), [id(2)]);
    assert!(ids(&index, "!!!").is_empty());
    assert_eq!(index.search(&Query::words("orange"), 1)?.len(), 1);
    Ok(())
}

#[test]
fn equal_ranks_are_ordered_by_id() -> Result {
    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone())?;
    // Inserted in descending ID order, so rowids run the other way.
    let updates = (1..=5).rev().map(|n| put(&schema, n, 1, "Same", "words"));
    index.apply(checkpoint(1), updates)?;
    assert_eq!(ids(&index, "same"), (1..=5).map(id).collect::<Vec<_>>());
    Ok(())
}

#[test]
fn ids_and_sequences_are_bounded() {
    assert!(matches!(DocId::new([]), Err(Error::InvalidId { len: 0 })));
    assert!(DocId::new([0; DocId::MAX_LEN]).is_ok());
    assert!(DocId::new([0; DocId::MAX_LEN + 1]).is_err());

    let schema = schema();
    let mut index = Index::open_in_memory(schema.clone()).unwrap();
    let error = index
        .apply(checkpoint(1), [put(&schema, 1, u64::MAX, "Big", "")])
        .unwrap_err();
    assert!(matches!(error, Error::Sequence { .. }));
}
