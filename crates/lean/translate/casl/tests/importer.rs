//! Tests for casl-lean. The ignored tests are the acceptance tests of the skeleton: they pass
//! once the lexer, parser, printer, analysis and emitter replace their `todo!()`s.

use std::path::PathBuf;

use covalence_lean_translate_casl::analysis::{FinSig, Mor};
use covalence_lean_translate_casl::{coverage, db, emit, parser, printer, vendor};

fn repo() -> PathBuf {
    PathBuf::from(std::env::var_os("SILMARIL_ROOT").expect("set SILMARIL_ROOT"))
}

fn vendor_dir() -> PathBuf {
    repo().join("vendor/hets-lib")
}

const FILES: &[&str] = &["Basic/RelationsAndOrders.casl", "Basic/Algebra_I.casl"];

#[test]
#[ignore = "requires SILMARIL_ROOT with pinned vendor/hets-lib data"]
fn vendored_files_match_manifest() {
    let m = vendor::check(&vendor_dir()).expect("manifest check");
    assert_eq!(m.commit, "7bed416952e7000e2fa37f0b6071b5291b299b77");
    assert_eq!(m.files.len(), FILES.len());
}

#[test]
fn schema_applies() {
    let conn = db::open(None).expect("in-memory database with schema");
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(tables >= 10);
}

#[test]
fn module_names() {
    assert_eq!(
        emit::module_name("Basic/Algebra_I.casl"),
        "Silmaril.Logic.Institution.Hets.Lib.AlgebraI"
    );
    assert_eq!(
        emit::module_name("Basic/RelationsAndOrders.casl"),
        "Silmaril.Logic.Institution.Hets.Lib.RelationsAndOrders"
    );
}

fn mon_sig() -> FinSig {
    FinSig {
        sorts: vec!["Elem".into()],
        ops: vec![("e".into(), vec![], 0), ("__*__".into(), vec![0, 0], 0)],
        preds: vec![],
    }
}

fn ring_sig() -> FinSig {
    FinSig {
        sorts: vec!["Elem".into()],
        ops: vec![
            ("0".into(), vec![], 0),
            ("__+__".into(), vec![0, 0], 0),
            ("e".into(), vec![], 0),
            ("__*__".into(), vec![0, 0], 0),
        ],
        preds: vec![],
    }
}

/// The view `AbelianGroup_in_Ring_add` is the composite of the renaming and the inclusion, as
/// in `AlgebraIProofs.viewMor_eq`.
#[test]
fn view_morphism_is_composite() {
    let add = FinSig {
        sorts: vec!["Elem".into()],
        ops: vec![("0".into(), vec![], 0), ("__+__".into(), vec![0, 0], 0)],
        preds: vec![],
    };
    let ren = Mor {
        sorts: vec![0],
        ops: vec![0, 1],
        preds: vec![],
    };
    let incl = Mor {
        sorts: vec![0],
        ops: vec![0, 1],
        preds: vec![],
    };
    let view = Mor {
        sorts: vec![0],
        ops: vec![0, 1],
        preds: vec![],
    };
    assert!(ren.well_typed(&mon_sig(), &add));
    assert!(incl.well_typed(&add, &ring_sig()));
    assert!(view.well_typed(&mon_sig(), &ring_sig()));
    assert_eq!(ren.then(&incl).then(&Mor::id(&ring_sig())), view);
    // Mapping `e` to `__+__` is ill-typed.
    let bad = Mor {
        sorts: vec![0],
        ops: vec![1, 1],
        preds: vec![],
    };
    assert!(!bad.well_typed(&mon_sig(), &ring_sig()));
}

#[test]
fn coverage_table_nonempty() {
    assert!(
        coverage::COVERAGE
            .iter()
            .any(|(_, s, _)| *s == coverage::Status::Emitted)
    );
}

#[test]
#[ignore = "skeleton: lexer, parser and printer are todo!()"]
fn roundtrip_vendored_files() {
    for f in FILES {
        let src = std::fs::read_to_string(vendor_dir().join(f)).unwrap();
        let lib = parser::parse(&src).unwrap();
        let again = parser::parse(&printer::print_library(&lib)).unwrap();
        assert_eq!(lib, again, "{f}");
    }
}

#[test]
#[ignore = "skeleton: database build and emitter are todo!()"]
fn emitted_lean_matches_golden() {
    let conn = db::open(None).unwrap();
    db::build(&conn, &vendor_dir()).unwrap();
    for (f, golden) in [
        ("Basic/RelationsAndOrders.casl", "RelationsAndOrders.lean"),
        ("Basic/Algebra_I.casl", "AlgebraI.lean"),
    ] {
        let want = std::fs::read_to_string(
            repo()
                .join("Silmaril/Logic/Institution/Hets/Lib")
                .join(golden),
        )
        .unwrap();
        assert_eq!(emit::emit_module(&conn, f).unwrap(), want, "{f}");
    }
}
