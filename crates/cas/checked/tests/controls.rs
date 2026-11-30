use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use covalence_cas_checked::offline::{Archive, SourceInventory, copy};
use covalence_cas_checked::{
    Authority, Error, Evidence, Prefetch, Provider, Query, Scope, Unchecked, View, WalkLimits,
};
use covalence_lib_cid::{Blake3, Cid, Format};
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::Connection;

const LIMITS: WalkLimits = WalkLimits {
    blocks: 8,
    bytes: 65536,
    depth: 4,
    references: 8,
};
const CAP: u64 = 32768;

fn scope(s: &str) -> Scope {
    Scope::new(
        s.into(),
        "ns".into(),
        "snapshot".into(),
        1,
        Instant::now() + Duration::from_secs(60),
    )
}

fn allow(_: &Scope, _: covalence_cas_checked::Operation, _: &Cid) -> Result<(), Error> {
    Ok(())
}

fn name(bytes: &[u8]) -> Cid {
    Blake3::of(bytes).into()
}

struct Origin {
    calls: AtomicUsize,
    rows: Vec<(Cid, Bytes)>,
}

impl Provider for Origin {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(covalence_cas_checked::Operation::Read)?;
        self.calls.fetch_add(1, Relaxed);
        self.rows
            .iter()
            .find(|(key, _)| *key == query.key())
            .map(|(_, bytes)| {
                if bytes.len() > query.max_bytes() {
                    return Err(Error::Budget);
                }
                Ok(Evidence::Unchecked(Unchecked(bytes.clone())))
            })
            .transpose()
    }
}

fn origin(rows: impl IntoIterator<Item = (Cid, Bytes)>) -> Arc<Origin> {
    Arc::new(Origin {
        calls: AtomicUsize::new(0),
        rows: rows.into_iter().collect(),
    })
}

fn vectors() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/cache-compaction.json"
    ))
    .unwrap()
}

fn replace_payload(path: &Path, cid: Cid, table: &str, payload: &[u8]) {
    Connection::open(path)
        .unwrap()
        .execute(
            &format!("UPDATE {table} SET payload=?1 WHERE cid=?2"),
            covalence_lib_sqlite::rusqlite::params![payload, cid.to_string()],
        )
        .unwrap();
}

#[test]
fn disk_vectors_verify_reopened_bytes_and_reauthorize() {
    for case in vectors()["cache"].as_array().unwrap() {
        let case_id = case["case"].as_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("cache");
        let key = name(b"A");
        let origin = origin([(key, Bytes::from_static(b"A"))]);
        let live = Arc::new(AtomicBool::new(true));
        let authority: Arc<dyn Authority> = Arc::new({
            let live = live.clone();
            move |_: &Scope, _, _: &Cid| {
                if live.load(Relaxed) {
                    Ok(())
                } else {
                    Err(Error::Denied)
                }
            }
        });
        let first = || {
            View::new(scope("first"), authority.clone(), origin.clone())
                .with_disk_cache(&db, CAP)
                .unwrap()
        };
        if case_id != "absent" {
            let view = first();
            assert!(view.get(key, 1).unwrap().is_some());
            assert!(matches!(view.get(key, 0), Err(Error::Budget)));
            assert!(
                View::new(scope("first"), authority.clone(), origin.clone())
                    .with_disk_cache(&db, CAP)
                    .is_err()
            );
        }
        if case_id == "wrong" {
            replace_payload(&db, key, "entries", b"B");
        }
        if case_id == "revoked" {
            live.store(false, Relaxed);
        }
        if case_id == "other-partition" {
            assert!(matches!(
                View::new(scope("second"), authority.clone(), origin.clone())
                    .with_disk_cache(&db, CAP),
                Err(Error::Denied)
            ));
        }
        origin.calls.store(0, Relaxed);
        let view = first();
        let view = if case_id == "other-partition" {
            view.with_scope(scope("second"))
        } else {
            view
        };
        let answer = view.get_unchecked(key, 1);
        if case_id == "revoked" {
            assert!(matches!(answer, Err(Error::Denied)));
            assert_eq!(origin.calls.load(Relaxed), 0);
        } else {
            assert_eq!(answer.unwrap().unwrap().0.as_ref(), b"A");
            assert_eq!(
                origin.calls.load(Relaxed),
                usize::from(!case["hit"].as_bool().unwrap()),
                "{case_id}"
            );
        }
    }
}

#[test]
fn evicts_least_recently_used_and_caps_file_across_reopen() {
    const CAP: u64 = 45056;
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("cache");
    let rows: Vec<_> = (0..4)
        .map(|i| {
            let bytes: Bytes = vec![i; if i < 3 { 11000 } else { 40000 }].into();
            (name(&bytes), bytes)
        })
        .collect();
    let origin = origin(rows.clone());
    let open = || {
        View::new(scope("p"), Arc::new(allow), origin.clone())
            .with_disk_cache(&db, CAP)
            .unwrap()
    };
    let view = open();
    for i in [0, 1, 0, 2, 3] {
        let (key, expected) = &rows[i];
        assert_eq!(view.get(*key, 40000).unwrap().unwrap().bytes(), expected);
        assert!(db.metadata().unwrap().len() <= CAP);
    }
    drop(view);
    let view = open();
    assert_eq!(origin.calls.load(Relaxed), 4);
    assert!(view.get(rows[0].0, 11000).unwrap().is_some());
    assert!(view.get(rows[2].0, 11000).unwrap().is_some());
    assert_eq!(origin.calls.load(Relaxed), 4);
    assert!(view.get(rows[1].0, 11000).unwrap().is_some());
    assert_eq!(origin.calls.load(Relaxed), 5);
    assert_eq!(tmp.path().read_dir().unwrap().count(), 1);
}

#[test]
fn archive_vectors_check_all_or_nothing_publication_and_exact_restore() {
    let root = name(b"root");
    let bytes: Bytes = vec![b'A'; 8096].into();
    let child = name(&bytes);
    for case in vectors()["archive"].as_array().unwrap() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("copy");
        let case_id = case["case"].as_str().unwrap();
        let mut rows = vec![(root, Bytes::from_static(b"root"))];
        match case_id {
            "different" => rows.push((child, Bytes::from_static(b"B"))),
            "missing" => (),
            _ => rows.push((child, bytes.clone())),
        }
        let view = View::new(scope("p"), Arc::new(allow), origin(rows));
        let links = |fact: &covalence_lib_cid::Fact,
                     visit: &mut dyn FnMut(Cid) -> Result<(), Error>| {
            if *fact.claim() == root {
                visit(child)?;
            }
            Ok(())
        };
        let limits = WalkLimits {
            blocks: if case_id == "interrupted" { 1 } else { 2 },
            ..LIMITS
        };
        let result = copy(&view, &[root], limits, None, links, |_| true, &archive);
        let published = case["published"].as_bool().unwrap();
        assert_eq!(result.is_ok(), published, "{case_id}: {result:?}");
        assert_eq!(archive.exists(), published);
        assert_eq!(
            tmp.path().read_dir().unwrap().count(),
            usize::from(published)
        );
        if !published {
            continue;
        }
        assert_eq!(result.unwrap().compressed_blocks, 1);
        assert!(copy(&view, &[root], limits, None, links, |_| false, &archive).is_err());
        let archived = View::new(
            scope("p"),
            Arc::new(allow),
            Arc::new(Archive::open(&archive).unwrap()),
        );
        let restored = archived
            .walk(&[root], LIMITS, links)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(restored[0].bytes().as_ref(), b"root");
        assert_eq!(restored[1].bytes(), &bytes);
        assert!(matches!(
            archived.get(child, bytes.len() - 1),
            Err(Error::Budget)
        ));
        drop(archived);
        replace_payload(&archive, child, "blocks", b"not a frame");
        let damaged = View::new(
            scope("p"),
            Arc::new(allow),
            Arc::new(Archive::open(&archive).unwrap()),
        );
        assert!(matches!(
            damaged.get_unchecked(child, bytes.len()),
            Err(Error::Corrupt)
        ));
    }
}

#[test]
fn inventory_vectors_distinguish_omitted_orphans_zero_and_unknown() {
    let mut payload = vec![b'A'; 8096];
    payload[..3].copy_from_slice(&[0x59, 0x1f, 0x9d]); // DRISL byte string of 8093 bytes.
    let reachable: Bytes = payload.into();
    let raw = name(&reachable);
    let typed = Cid::new(Format::DRISL_BLAKE3, raw.digest()).unwrap();
    let orphan_payload = Bytes::from_static(b"an unreachable source object");
    let orphan = name(&orphan_payload);
    let keys = [raw, orphan];
    let lengths = [reachable.len(), orphan_payload.len()];
    let read_ids = |ids: &serde_json::Value| {
        ids.as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_u64().unwrap() as usize)
            .collect::<Vec<_>>()
    };
    for case in vectors()["inventory"].as_array().unwrap() {
        let mut rows = vec![(typed, reachable.clone())];
        let has_orphan = case["case"] != "zero";
        if has_orphan {
            rows.push((orphan, orphan_payload.clone()));
        }
        let origin = origin(rows);
        let view = View::new(scope("p"), Arc::new(allow), origin.clone());
        let entries = (!case["source"].is_null()).then(|| {
            read_ids(&case["source"])
                .into_iter()
                .map(|id| (keys[id], lengths[id]))
                .collect()
        });
        for compress in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("copy");
            let before = origin.calls.load(Relaxed);
            let report = copy(
                &view,
                &[typed],
                LIMITS,
                entries.as_ref().map(|entries| SourceInventory {
                    entries,
                    key_for: |key| key.raw_blake3().map(Into::into),
                }),
                |_, _| Ok(()),
                |_| compress,
                &path,
            )
            .unwrap();
            assert_eq!(origin.calls.load(Relaxed) - before, 1); // Only the reachable object is read.
            assert_eq!(report.blocks, 1);
            assert_eq!(report.compressed_blocks, usize::from(compress));
            match report.unreachable {
                None => assert!(case["unreachable"].is_null()),
                Some(omitted) => {
                    assert_eq!(
                        omitted.cids,
                        read_ids(&case["unreachable"]["keys"])
                            .into_iter()
                            .map(|id| keys[id])
                            .collect::<Vec<_>>()
                    );
                    assert_eq!(omitted.bytes as u64, case["unreachable"]["bytes"]);
                }
            }
            let archive = View::new(
                scope("p"),
                Arc::new(allow),
                Arc::new(Archive::open(path).unwrap()),
            );
            assert!(archive.get(typed, LIMITS.bytes).unwrap().is_some());
            assert!(archive.get(raw, LIMITS.bytes).unwrap().is_none());
            assert!(archive.get(orphan, LIMITS.bytes).unwrap().is_none());
            let retained = view.get(orphan, LIMITS.bytes).unwrap();
            assert_eq!(
                retained.as_ref().map(|fact| fact.bytes()),
                has_orphan.then_some(&orphan_payload)
            );
        }
    }
}

#[test]
fn inconsistent_inventory_prevents_publication() {
    let root = name(b"root");
    let view = View::new(
        scope("p"),
        Arc::new(allow),
        origin([(root, Bytes::from_static(b"root"))]),
    );
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("copy");
    let run = |entries: &BTreeMap<_, _>| {
        let result = copy(
            &view,
            &[root],
            LIMITS,
            Some(SourceInventory {
                entries,
                key_for: Some,
            }),
            |_, _| Ok(()),
            |_| false,
            &path,
        );
        assert!(!path.exists());
        result
    };
    assert!(matches!(run(&BTreeMap::new()), Err(Error::Incomplete)));
    assert!(matches!(
        run(&BTreeMap::from([(root, 3)])),
        Err(Error::Corrupt)
    ));
}

#[test]
fn distinguishes_prefetch_policies_and_bounds() {
    let root = name(b"root");
    let child = name(b"child");
    let origin = origin([
        (root, Bytes::from_static(b"root")),
        (child, Bytes::from_static(b"child")),
    ]);
    let view = View::new(scope("p"), Arc::new(allow), origin.clone());
    let links = |fact: &covalence_lib_cid::Fact,
                 visit: &mut dyn FnMut(Cid) -> Result<(), Error>| {
        if *fact.claim() == root {
            visit(child)?;
        }
        Ok(())
    };
    for (policy, wanted) in [
        (Prefetch::None, 0),
        (Prefetch::Hinted, 1),
        (Prefetch::Closure, 2),
    ] {
        origin.calls.store(0, Relaxed);
        let r = view
            .prefetch(policy, &[root], LIMITS, links, || true)
            .unwrap();
        assert_eq!(r.blocks, wanted);
        assert_eq!(origin.calls.load(Relaxed), wanted);
    }
    let mut first = true;
    let r = view
        .prefetch(Prefetch::Closure, &[root], LIMITS, links, || {
            std::mem::take(&mut first)
        })
        .unwrap();
    assert!(r.cancelled);
    assert_eq!(r.blocks, 1);
    assert!(matches!(
        view.prefetch(
            Prefetch::Closure,
            &[root],
            WalkLimits { bytes: 4, ..LIMITS },
            links,
            || true
        ),
        Err(Error::Budget)
    ));
}

#[test]
fn process_interruption_leaves_no_published_archive() {
    const OUT: &str = "COVALENCE_COPY_INTERRUPTION_DEST";
    if let Some(path) = std::env::var_os(OUT) {
        let rows = [
            (name(b"first"), Bytes::from_static(b"first")),
            (name(b"second"), Bytes::from_static(b"second")),
        ];
        let view = View::new(scope("p"), Arc::new(allow), origin(rows.clone()));
        let roots = rows.map(|(cid, _)| cid);
        let _ = copy(
            &view,
            &roots,
            LIMITS,
            None,
            |_, _| Ok(()),
            |cid| {
                if cid == &roots[1] {
                    // The first row was written and checked; do not run destructors.
                    std::process::exit(93);
                }
                true
            },
            path,
        );
        panic!("expected interruption");
    }
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("copy");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_interruption_leaves_no_published_archive",
        ])
        .env(OUT, &dest)
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(93), "{child:?}");
    assert!(!dest.exists());
    assert_eq!(tmp.path().read_dir().unwrap().count(), 1); // scratch only
}
