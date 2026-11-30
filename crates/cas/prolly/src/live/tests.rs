use std::{
    ops::Bound,
    sync::{
        Barrier,
        atomic::{AtomicIsize, Ordering},
    },
    thread,
};

use covalence_cas_sqlite::SqliteCas;
use covalence_lib_dasl::DecodeProfile;
use covalence_lib_sqlite::Connection;
use tempfile::tempdir;

use super::*;

fn key(n: u32) -> Bytes {
    n.to_be_bytes().to_vec().into()
}

fn value(n: u32) -> Bytes {
    [n.to_le_bytes().as_slice(), b"\0\xff\r\ntest bytes"]
        .concat()
        .into()
}

fn seed(n: u32) -> impl Iterator<Item = Mutation> {
    (0..n).map(|i| Mutation::Put(key(i), value(i)))
}

fn blocks(kv: &LiveKv, root: Cid<Bdasl>) -> BTreeMap<Cid, Bytes> {
    let mut walk = Closure::new(&*kv.0.reader, [root]);
    let mut all = BTreeMap::new();
    while let Some((cid, bytes)) = walk.next_block().unwrap() {
        all.insert(cid, bytes);
    }
    all
}

#[test]
fn diverging_histories_keep_exact_bytes_and_share_subtrees() {
    let kv = LiveKv::memory().unwrap();
    kv.apply(seed(1024).chain([Mutation::Put(Bytes::new(), Bytes::new())]))
        .unwrap();
    let base = kv.snapshot();
    let left = kv
        .fork(
            &base,
            [
                Mutation::Put(key(11), value(1024)),
                Mutation::Delete(key(12)),
                Mutation::Put(key(11), value(1025)),
            ],
        )
        .unwrap();
    let right = kv
        .fork(
            &base,
            [
                Mutation::Put(key(800), value(1026)),
                Mutation::Delete(key(801)),
            ],
        )
        .unwrap();

    kv.put(key(11), value(1027)).unwrap();
    kv.delete(key(801)).unwrap();
    assert_eq!(kv.get(&key(11)).unwrap(), Some(value(1027)));
    assert_eq!(kv.get_at(base.root(), &[]).unwrap(), Some(Bytes::new()));
    assert_eq!(kv.get_at(base.root(), &key(11)).unwrap(), Some(value(11)));
    assert_eq!(left.get(&key(11)).unwrap(), Some(value(1025)));
    assert_eq!(left.get(&key(12)).unwrap(), None);
    assert_eq!(left.get(&key(800)).unwrap(), Some(value(800)));
    assert_eq!(right.get(&key(11)).unwrap(), Some(value(11)));
    assert_eq!(right.get(&key(800)).unwrap(), Some(value(1026)));
    assert_eq!(right.get(&key(801)).unwrap(), None);
    assert_eq!(
        kv.scan_at(
            left.root(),
            (Bound::Included(&key(10)[..]), Bound::Excluded(&key(14)[..]))
        )
        .unwrap(),
        [
            (key(10), value(10)),
            (key(11), value(1025)),
            (key(13), value(13))
        ]
    );

    let a = blocks(&kv, base.root());
    let l = blocks(&kv, left.root());
    let r = blocks(&kv, right.root());
    assert_ne!(left.root(), right.root());
    assert!(
        a.keys()
            .any(|cid| names_node(cid) && l.contains_key(cid) && r.contains_key(cid))
    );
    assert!(
        l.keys()
            .any(|cid| names_node(cid) && !a.contains_key(cid) && !r.contains_key(cid))
    );
    assert!(
        r.keys()
            .any(|cid| names_node(cid) && !a.contains_key(cid) && !l.contains_key(cid))
    );
}

fn names_node(cid: &Cid) -> bool {
    cid.format() == covalence_lib_cid::Format::DRISL_BLAKE3
}

struct TestRemote {
    file: std::path::PathBuf,
    cas: SqliteCas,
    remaining: AtomicIsize,
    writes: Mutex<Vec<Cid>>,
}

impl TestRemote {
    fn open(path: &Path, before_failure: isize) -> Self {
        Self {
            file: path.to_owned(),
            cas: SqliteCas::open(path).unwrap(),
            remaining: AtomicIsize::new(before_failure),
            writes: Mutex::default(),
        }
    }
}

impl Get for TestRemote {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        self.cas.get_unchecked(cid)
    }
}

impl AsyncGet for TestRemote {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}

impl Put for TestRemote {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        if self.remaining.fetch_sub(1, Ordering::Relaxed) == 0 {
            return Err(covalence_cas_trait::Error::Io {
                source: std::io::Error::other("injected upload interruption"),
            });
        }
        let cid = self.cas.put(bytes)?;
        self.writes.lock().unwrap().push(cid);
        Ok(cid)
    }
}

impl AsyncPut for TestRemote {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for TestRemote {
    fn has(&self, cid: &Cid) -> Result<bool, covalence_cas_trait::Error> {
        self.cas.has(cid)
    }
}

impl PromotionTarget for TestRemote {
    fn cas(&self) -> &dyn Cas {
        self
    }

    fn persist(&self) -> Result<(), covalence_cas_trait::Error> {
        let db = Connection::open(&self.file).map_err(|e| cas_error(e.into()))?;
        db.execute_batch("PRAGMA synchronous = FULL")
            .map_err(|e| cas_error(e.into()))?;
        let busy: i64 = db
            .query_one_with("PRAGMA wal_checkpoint(FULL)", (), |row| row.column(0))
            .map_err(|e| cas_error(e.into()))?;
        if busy != 0 {
            return Err(covalence_cas_trait::Error::Io {
                source: std::io::Error::other("remote checkpoint remained busy"),
            });
        }
        Ok(())
    }
}

#[test]
fn interrupted_promotion_retries_missing_blocks_and_persists_verified_receipt() {
    let kv = LiveKv::memory().unwrap();
    kv.apply(seed(128)).unwrap();
    let pin = kv.snapshot();
    let closure = blocks(&kv, pin.root());
    let path = tempdir().unwrap();
    let file = path.path().join("remote.sqlite");
    let remote = TestRemote::open(&file, 5);
    assert!(
        kv.promote(pin.root(), &remote)
            .unwrap_err()
            .to_string()
            .contains("injected upload interruption")
    );
    let partial = remote.writes.lock().unwrap().clone();
    assert_eq!(partial.len(), 5);
    assert!(
        partial
            .iter()
            .all(|cid| closure.keys().any(|block| block.same_multihash(cid)))
    );
    assert!(!remote.cas.has(&pin.root().into()).unwrap());
    drop(remote);

    let remote = TestRemote::open(&file, -1);
    let receipt = kv.promote(pin.root(), &remote).unwrap();
    assert_eq!(receipt.root, pin.root());
    assert_eq!(receipt.already_present, 5);
    assert_eq!(receipt.uploaded_blocks, (closure.len() - 5) as u64);
    let expected_bytes: usize = closure
        .iter()
        .filter(|(cid, _)| !partial.iter().any(|there| cid.same_multihash(there)))
        .map(|(_, bytes)| bytes.len())
        .sum();
    assert_eq!(receipt.uploaded_bytes, expected_bytes as u64);
    let writes = remote.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), closure.len() - 5 + 1);
    assert!(!writes.iter().any(|cid| partial.contains(cid)));
    drop(remote);

    let reopened = SqliteCas::open(&file).unwrap();
    for (cid, bytes) in &closure {
        assert_eq!(reopened.get_fact(cid).unwrap().unwrap().bytes(), bytes);
    }
    let receipt_cid: Cid = receipt.receipt.into();
    let record = reopened.get_fact(&receipt_cid).unwrap().unwrap();
    assert!(Value::decode_with_profile(record.bytes(), DecodeProfile::Strict).is_err());
    let Value::Map(record) =
        Value::decode_with_profile(record.bytes(), DecodeProfile::Bdasl).unwrap()
    else {
        panic!("receipt map")
    };
    assert_eq!(record["root"], Value::Link(pin.root()));
    assert_eq!(
        record["closureDigest"],
        Value::Bytes(receipt.closure_digest.digest().to_vec().into())
    );
    assert!(receipt.verified_at_ms > 0);
}

#[test]
fn active_reader_pins_survive_concurrent_mutation_and_physical_gc() {
    let dir = tempdir().unwrap();
    for kv in [
        LiveKv::memory().unwrap(),
        LiveKv::open(dir.path().join("live.sqlite"), 4).unwrap(),
    ] {
        kv.apply(seed(96)).unwrap();
        let old = kv.snapshot();
        let root = old.root();
        let old_blocks = blocks(&kv, root);
        kv.put(key(11), value(300)).unwrap();
        let kept = kv.snapshot();

        let reader_pinned = Barrier::new(2);
        let after_gc = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                let active = kv.pin(root).unwrap();
                reader_pinned.wait();
                assert_eq!(active.get(&key(11)).unwrap(), Some(value(11)));
                after_gc.wait();
                assert_eq!(
                    active.scan(..).unwrap(),
                    (0..96).map(|i| (key(i), value(i))).collect::<Vec<_>>()
                );
            });

            reader_pinned.wait();
            drop(old);
            kv.apply([Mutation::Delete(key(0)), Mutation::Put(key(11), value(301))])
                .unwrap();
            assert!(kv.gc().unwrap() > 0);
            for (cid, bytes) in &old_blocks {
                assert_eq!(kv.0.store.get(cid).unwrap().as_ref(), Some(bytes));
            }
            after_gc.wait();
        });
        assert!(matches!(
            kv.get_at(root, &key(11)),
            Err(Error::Unpinned { .. })
        ));
        let head = kv.snapshot();
        let retained: HashSet<_> = [kept.root(), head.root()]
            .into_iter()
            .flat_map(|root| blocks(&kv, root).into_keys())
            .map(|cid| cid.raw_blake3().unwrap())
            .collect();
        assert!(kv.gc().unwrap() > 0);
        let mut removed = 0;
        for cid in old_blocks.keys() {
            if !retained.contains(&cid.raw_blake3().unwrap()) {
                assert!(kv.0.store.get(cid).unwrap().is_none());
                removed += 1;
            }
        }
        assert!(removed > 0);
        for raw in retained {
            assert!(kv.0.store.get(&raw.into()).unwrap().is_some());
        }
        assert_eq!(kept.get(&key(11)).unwrap(), Some(value(300)));
        assert_eq!(head.get(&key(11)).unwrap(), Some(value(301)));
        assert_eq!(kv.gc().unwrap(), 0);
    }
}

#[test]
fn sqlite_commit_failure_does_not_publish_blocks_or_head_and_success_reopens() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("live.sqlite");
    let kv = LiveKv::open(&path, 4).unwrap();
    assert!(matches!(LiveKv::open(&path, 4), Err(Error::Io { .. })));
    kv.apply(seed(100)).unwrap();
    let old = kv.snapshot();
    let before = kv.pack_stats().unwrap().unwrap();
    let fault = Connection::open(&path).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER commit_fault BEFORE UPDATE ON settings
                         BEGIN SELECT RAISE(ABORT, 'injected head write failure'); END;",
        )
        .unwrap();
    assert!(matches!(
        kv.put(key(84), value(700)),
        Err(super::Error::Sqlite { source })
            if source.code().primary() == covalence_lib_sqlite::ResultCode::CONSTRAINT
    ));
    assert_eq!(kv.snapshot().root(), old.root());
    assert_eq!(kv.pack_stats().unwrap().unwrap().blocks, before.blocks);
    assert_eq!(kv.get(&key(84)).unwrap(), Some(value(84)));
    fault.execute_batch("DROP TRIGGER commit_fault").unwrap();
    drop(fault);
    let committed = kv.put(key(84), value(700)).unwrap();
    assert_eq!(old.get(&key(84)).unwrap(), Some(value(84)));
    drop(old);
    drop(kv);
    assert!(matches!(
        LiveKv::open(&path, 3),
        Err(Error::DeltaDepth { .. })
    ));
    let reopened = LiveKv::open(&path, 4).unwrap();
    assert_eq!(reopened.snapshot().root(), committed);
    assert_eq!(reopened.get(&key(84)).unwrap(), Some(value(700)));
}

fn slots(db: &Connection) -> BTreeMap<Blake3, (i64, Vec<u8>)> {
    db.prepare("SELECT cid, slot, record FROM blocks")
        .unwrap()
        .rows(())
        .unwrap()
        .map(|row| {
            let digest: Vec<u8> = row.column(0)?;
            let cid = Blake3::new(covalence_lib_cid::Format::BLAKE3, &digest).unwrap();
            Ok((cid, (row.column(1)?, row.column(2)?)))
        })
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn every_node_and_historical_root_survives_physical_delta_base_movement() {
    let dir = tempdir().unwrap();
    let plain_path = dir.path().join("plain.sqlite");
    let delta_path = dir.path().join("delta.sqlite");
    let plain = LiveKv::open(&plain_path, 0).unwrap();
    let delta = LiveKv::open(&delta_path, 4).unwrap();
    assert_eq!(
        plain.apply(seed(256)).unwrap(),
        delta.apply(seed(256)).unwrap()
    );
    let mut pins = vec![(plain.snapshot(), delta.snapshot())];
    for i in 0..48 {
        let edits = [
            Mutation::Put(key(12), value(300 + i)),
            Mutation::Put(key(13), value(400 + i)),
        ];
        if i % 7 == 6 {
            let (p, d) = &pins[(i / 2) as usize];
            pins.push((
                plain.fork(p, edits.clone()).unwrap(),
                delta.fork(d, edits).unwrap(),
            ));
        } else {
            assert_eq!(
                plain.apply(edits.clone()).unwrap(),
                delta.apply(edits).unwrap()
            );
            pins.push((plain.snapshot(), delta.snapshot()));
        }
    }
    let plain_db = Connection::open(&plain_path).unwrap();
    let delta_db = Connection::open(&delta_path).unwrap();
    let reference = slots(&plain_db);
    let before = slots(&delta_db);
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        reference.keys().collect::<Vec<_>>()
    );
    assert_eq!(before.values().map(|(_, bytes)| bytes[0]).max(), Some(4));

    let verify = || {
        for (&cid, (_, record)) in &reference {
            let reconstructed = delta.0.store.get(&cid.into()).unwrap().unwrap();
            assert_eq!(&reconstructed[..], &record[1..]);
            assert_eq!(Blake3::of(&reconstructed), cid);
        }
        for (p, d) in &pins {
            assert_eq!(p.root(), d.root());
            assert_eq!(
                plain.scan_at(p.root(), ..).unwrap(),
                delta.scan_at(d.root(), ..).unwrap()
            );
        }
    };
    verify();
    let repack = delta.compact().unwrap().unwrap();
    let after = slots(&delta_db);
    assert_eq!(repack.moved_blocks as usize, before.len());
    assert!(repack.moved_bases > 0);
    assert_ne!(repack.old_root_page, repack.new_root_page);
    for (cid, (old_slot, record)) in before {
        let (new_slot, new_record) = &after[&cid];
        assert_ne!(old_slot, *new_slot);
        assert_eq!(&record, new_record);
        if record[0] > 0 {
            let base = Blake3::new(covalence_lib_cid::Format::BLAKE3, &record[1..33]).unwrap();
            assert!(after.contains_key(&base));
        }
    }
    verify();
    assert!(delta.pack_stats().unwrap().unwrap().reads_by_depth[4] > 0);
    assert!(
        delta.pack_stats().unwrap().unwrap().reads_by_depth[5..]
            .iter()
            .all(|&n| n == 0)
    );
    let durable_head = delta.snapshot().root();
    drop(pins);
    drop(delta);
    let reopened = LiveKv::open(&delta_path, 4).unwrap();
    assert_eq!(reopened.snapshot().root(), durable_head);
    assert_eq!(
        reopened.get(&key(12)).unwrap(),
        plain.get(&key(12)).unwrap()
    );
}

#[test]
fn delta_base_corruption_and_disappearance_fail_checked_lookup() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("delta.sqlite");
    let kv = LiveKv::open(&path, 4).unwrap();
    kv.apply(seed(256)).unwrap();
    kv.put(key(12), value(512)).unwrap();
    let latest = kv.snapshot();
    assert_eq!(latest.get(&key(12)).unwrap(), Some(value(512)));

    let external = Connection::open(&path).unwrap();
    let rows = slots(&external);
    let (_, record) = &rows[&latest.root().raw_blake3().unwrap()];
    assert_eq!(record[0], 1);
    let base = &record[1..33];
    external
        .execute("UPDATE blocks SET record = x'00ff' WHERE cid = ?1", (base,))
        .unwrap();
    assert!(
        latest
            .get(&key(12))
            .unwrap_err()
            .to_string()
            .contains("BLAKE3 check")
    );
    external
        .execute("DELETE FROM blocks WHERE cid = ?1", (base,))
        .unwrap();
    assert!(
        latest
            .get(&key(12))
            .unwrap_err()
            .to_string()
            .contains("delta base is missing")
    );
    external
        .execute(
            "UPDATE blocks SET record = ?1 WHERE cid = ?2",
            ([&[5], &record[1..]].concat(), latest.root().digest()),
        )
        .unwrap();
    assert!(
        latest
            .get(&key(12))
            .unwrap_err()
            .to_string()
            .contains("invalid record header or delta depth")
    );
}

#[test]
fn collection_reanchors_live_deltas_before_deleting_dead_bases() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("delta.sqlite");
    let kv = LiveKv::open(&path, 8).unwrap();
    let old = kv.apply(seed(256)).unwrap();
    kv.put(key(12), value(512)).unwrap();
    kv.put(key(12), value(513)).unwrap();
    let pin = kv.snapshot();
    let expected = pin.scan(..).unwrap();
    let sql = Connection::open(&path).unwrap();
    let root = pin.root().raw_blake3().unwrap();
    assert_eq!(slots(&sql)[&root].1[0], 2);
    assert!(kv.gc().unwrap() > 0);
    let retained = slots(&sql);
    assert!(!retained.contains_key(&old.raw_blake3().unwrap()));
    assert_eq!(retained[&root].1[0], 0);
    assert_eq!(pin.scan(..).unwrap(), expected);
}
