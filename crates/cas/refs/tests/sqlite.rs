//! What a SQLite file adds: other tables beside the refs.
#![cfg(feature = "sqlite")]

use std::{collections::HashSet, sync::Barrier, thread};

use covalence_cas_refs::{
    Error, Refs, Root,
    sqlite::{SqliteRefs, Table},
};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Get, Put};
use covalence_lib_cid::{Cid, Codec, HashFn};
use covalence_lib_sqlite::{Connection, Transaction};

#[test]
fn blocks_and_refs_share_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let blocks = SqliteCas::open(&path).unwrap();
    let refs = SqliteRefs::open(&path).unwrap();
    let cid: Cid = blocks.put("hello".into()).unwrap();
    refs.create("main", cid.cast().unwrap()).unwrap();
    drop((blocks, refs));
    let refs = SqliteRefs::open(&path).unwrap();
    let blocks = SqliteCas::open(&path).unwrap();
    let head = refs.get("main").unwrap().unwrap();
    let cid: Cid = head.root.into();
    assert_eq!(blocks.get(&cid).unwrap().unwrap(), "hello");
}

/// Handles that create the file at the same time agree on its epoch.
#[test]
fn first_opens_can_race() {
    for _ in 0..50 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refs.db");
        let start = Barrier::new(8);
        let epochs: HashSet<u64> = thread::scope(|scope| {
            let openers: Vec<_> = (0..8)
                .map(|n| {
                    let (start, path) = (&start, &path);
                    scope.spawn(move || {
                        let root = Root::of(Codec::Raw, HashFn::Blake3, b"a");
                        start.wait();
                        let refs = SqliteRefs::open(path).unwrap();
                        refs.create(&n.to_string(), root).unwrap().version.epoch
                    })
                })
                .collect();
            openers
                .into_iter()
                .map(|opener| opener.join().unwrap())
                .collect()
        });
        assert_eq!(epochs.len(), 1);
    }
}

#[test]
fn a_table_follows_its_transaction() {
    let db = Connection::open_in_memory().unwrap();
    Table::init(&db, "heads").unwrap();
    let root = Root::of(Codec::Raw, HashFn::Blake3, b"a");
    let table = Table::new(&db, "heads", 1);
    let tx = Transaction::immediate(&db).unwrap();
    let head = Table::new(&tx, "heads", 1).create("main", root).unwrap();
    assert_eq!(table.get("main").unwrap(), Some(head));
    tx.rollback().unwrap();
    assert_eq!(table.get("main").unwrap(), None);

    // A row that no ref could have is an error, not a missing name.
    db.execute_batch("INSERT INTO heads VALUES ('main', x'00', 1)")
        .unwrap();
    assert!(matches!(table.get("main"), Err(Error::Backend { .. })));
}

#[test]
fn listing_heads_does_not_pay_for_a_lookup_per_row() {
    use std::{
        num::{NonZeroU32, NonZeroUsize},
        sync::atomic::Ordering,
    };

    let db = Connection::open_in_memory().unwrap();
    Table::init(&db, "heads").unwrap();
    let table = Table::new(&db, "heads", 1);
    for i in 0..20 {
        let name = format!("r{i:02}");
        table
            .create(&name, Root::of(Codec::Raw, HashFn::Blake3, name.as_bytes()))
            .unwrap();
    }
    // Count SQLite VM instructions, not elapsed time. Calibrate the budget
    // against point lookups on this same database and SQLite build.
    let ticks = db.count_progress(NonZeroU32::MIN).unwrap();
    let work = || ticks.swap(0, Ordering::Relaxed);
    let list = |n| {
        let page = table.list("r", "", NonZeroUsize::new(n).unwrap()).unwrap();
        assert_eq!(page.len(), n);
        (page, work())
    };
    let (_, small) = list(2);
    let (page, large) = list(20);
    for (name, head) in &page[2..] {
        assert_eq!(table.get(name).unwrap(), Some(*head));
    }
    let lookups = work();
    assert!(
        large < small + lookups,
        "2 rows: {small}, 20 rows: {large}, 18 lookups: {lookups}"
    );
}
