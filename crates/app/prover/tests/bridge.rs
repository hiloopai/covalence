mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use common::{Fixture, bad_id, decided, fixture, proof_id, request};
use covalence_app_prover::{ArchiveProver, Error, Outcome};
use covalence_cas_checked::{
    Authority, ExportOptions, ExportReceipt, GraphLimits, Legacy, NativeLinkDispatch, Operation,
    Scope, View, checked_export,
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Get};
use covalence_lib_cid::Cid;
use covalence_lib_dasl::Value;
use covalence_lib_sqlite::Connection;

const MAX_BYTES: usize = 1 << 20;

fn scope() -> Scope {
    Scope::new(
        "reader".into(),
        "library".into(),
        "projection-at-a".into(),
        1,
        Instant::now() + Duration::from_secs(60),
    )
    .with_public_id("export-scope-1".into())
    .unwrap()
}

fn allow() -> Arc<dyn Authority> {
    Arc::new(|_: &Scope, _: Operation, _: &Cid| Ok(()))
}

fn archive(cas: Arc<dyn Cas>, f: &Fixture, path: &Path) -> ExportReceipt {
    let view = View::new(scope(), allow(), Arc::new(Legacy::local(cas)));
    let dispatch = NativeLinkDispatch::new(
        &|profile| {
            matches!(
                profile,
                None | Some(
                    "vc.cov.prolly.leaf"
                        | "vc.cov.prolly.branch"
                        | "vc.cov.commit.v1"
                        | "vc.cov.object-index.v1"
                        | "vc.cov.prover.checker.v1"
                        | "vc.cov.prover.theory.v1"
                )
            )
        },
        &|value| matches!(value, Value::List(_) | Value::Map(_)),
    );
    checked_export(
        &view,
        f.a,
        GraphLimits {
            max_blocks: 64,
            max_bytes: MAX_BYTES,
            max_depth: 16,
            max_references: 128,
            max_links_per_block: 64,
            max_work: 1024,
        },
        &dispatch,
        ExportOptions {
            additional_roots: &[f.checker],
            selector: "proof library and checker",
            profile_version: "1",
            policy_id: "bridge-fixture",
            policy_version: "1",
            selection_version: "1",
            safe_cut_id: None,
        },
        path,
    )
    .unwrap()
    .0
}

#[test]
fn isolated_check_and_replay_reproduce_all_generated_records() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let expected_request = request(&cas, f.a, proof_id(), f.checker);
    let (expected_verdict, verdict, _) = decided(&cas, expected_request);
    let expected = [expected_request, verdict.dependencies, expected_verdict]
        .map(|cid| (cid, cas.get(&cid.into()).unwrap().unwrap()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    let receipt = archive(cas, &f, &path);
    assert!(
        expected
            .iter()
            .all(|(cid, _)| !receipt.declared_blocks.contains(cid))
    );

    // The archive is the only copy of the source inputs left.
    let prover =
        ArchiveProver::open(path, receipt.cid().unwrap(), scope(), allow(), MAX_BYTES).unwrap();
    let (request, outcome) = prover.check(proof_id(), f.checker).unwrap();
    assert_eq!(request, expected_request);
    let Outcome::Decided { cid, verdict, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(cid, expected_verdict);
    assert!(verdict.accepted);
    for (cid, bytes) in expected {
        assert_eq!(prover.output(cid).unwrap(), Some(bytes));
    }
    assert!(prover.replay(expected_verdict).unwrap().reproduced());

    let (_, outcome) = prover.check(bad_id(), f.checker).unwrap();
    let Outcome::Decided { verdict, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(!verdict.accepted);
    assert!(verdict.reason.unwrap().contains("hypothesis mismatch"));
}

#[test]
fn missing_and_corrupt_declared_inputs_fail_before_the_check() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["missing", "corrupt"] {
        let cas = MemoryCas::default().into_dyn();
        let f = fixture(&cas);
        let path = dir.path().join(mode);
        let receipt = archive(cas, &f, &path);
        assert!(receipt.declared_blocks.contains(&f.lemmas));
        let db = Connection::open(&path).unwrap();
        let key: Cid = f.lemmas.into();
        let sql = if mode == "missing" {
            "DELETE FROM blocks WHERE cid=?"
        } else {
            "UPDATE blocks SET payload=zeroblob(raw_len) WHERE cid=?"
        };
        assert_eq!(db.execute_changed(sql, (key.to_string(),)).unwrap(), 1);
        drop(db);
        let result = ArchiveProver::open(path, receipt.cid().unwrap(), scope(), allow(), MAX_BYTES);
        if mode == "missing" {
            assert!(matches!(result, Err(Error::Missing { blocks }) if blocks == vec![f.lemmas]));
        } else {
            let vectors = checked_export_vectors();
            assert_eq!(
                result.is_ok(),
                vectors["corrupt_input_opens"].as_bool().unwrap()
            );
            assert!(matches!(result, Err(Error::Corrupt { cid }) if cid == f.lemmas));
        }
    }
}

#[test]
fn an_extra_physical_row_is_invisible_to_pin_and_check() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    let original = archive(cas, &f, &path);
    let mut receipt = original.clone();
    receipt.declared_blocks.retain(|cid| *cid != f.lemmas);
    let db = Connection::open(&path).unwrap();
    let key: Cid = f.lemmas.into();
    assert_eq!(
        db.query_one_with(
            "SELECT count(*) FROM blocks WHERE cid=?",
            (key.to_string(),),
            |row| row.column::<i64>(0)
        )
        .unwrap(),
        1
    );
    db.execute(
        "UPDATE checked_export SET receipt=? WHERE id=1",
        (receipt.encode().unwrap(),),
    )
    .unwrap();
    drop(db);

    assert!(matches!(
        ArchiveProver::open(&path, original.cid().unwrap(), scope(), allow(), MAX_BYTES),
        Err(Error::Archive {
            source: covalence_cas_checked::Error::Corrupt
        })
    ));
    let prover =
        ArchiveProver::open(path, receipt.cid().unwrap(), scope(), allow(), MAX_BYTES).unwrap();
    let (_, outcome) = prover.check(bad_id(), f.checker).unwrap();
    let vector = checked_export_vectors();
    assert_eq!(
        matches!(outcome, Outcome::Decided { .. }),
        vector["kernel_with_undeclared_input"].as_bool().unwrap(),
    );
    assert_eq!(
        outcome,
        Outcome::Missing {
            blocks: vec![f.lemmas]
        }
    );
}

#[test]
fn a_loaded_input_is_reauthorized_before_replay() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    let receipt = archive(cas, &f, &path);
    let revoked = Arc::new(AtomicBool::new(false));
    let authority: Arc<dyn Authority> = Arc::new({
        let revoked = revoked.clone();
        let lemma = Cid::from(f.lemmas);
        move |_: &Scope, _, key: &Cid| {
            if *key == lemma && revoked.load(Relaxed) {
                return Err(covalence_cas_checked::Error::Denied);
            }
            Ok(())
        }
    });
    let prover =
        ArchiveProver::open(path, receipt.cid().unwrap(), scope(), authority, MAX_BYTES).unwrap();
    let (_, Outcome::Decided { cid, .. }) = prover.check(proof_id(), f.checker).unwrap() else {
        panic!("proof should have run");
    };
    revoked.store(true, Relaxed);
    assert!(matches!(prover.replay(cid), Err(Error::Store {
        source: covalence_cas_trait::Error::Backend { source },
    }) if matches!(source.downcast_ref::<covalence_cas_checked::Error>(),
        Some(covalence_cas_checked::Error::Denied))));
}

fn checked_export_vectors() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/checked-export.json"
    ))
    .unwrap()
}

#[test]
fn bridge_requires_the_issuer_approved_scope_label() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    let receipt = archive(cas, &f, &path);
    let wrong = scope().with_public_id("another-projection".into()).unwrap();
    assert!(matches!(
        ArchiveProver::open(path, receipt.cid().unwrap(), wrong, allow(), MAX_BYTES),
        Err(Error::Archive {
            source: covalence_cas_checked::Error::Denied
        })
    ));
}
