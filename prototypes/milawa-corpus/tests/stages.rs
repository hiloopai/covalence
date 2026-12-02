use std::{fs, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_proto_milawa_corpus::e4_iface::CorpusReader;
use covalence_proto_milawa_corpus::{
    EVENT_STAGES, Error, canonical_event_slice_order, classify_event_filename, ingest,
    ingest_stage_dir, ingest_stages, level_for_source_path,
};

/// Synthetic stage texts shaped like the upstream `Proofs/` layout.
///
/// Each `levelN` stage ends with its native SWITCH and a FINISH marker, and
/// `user` follows the last SWITCH. The `logic` stage is one exported list
/// with shared labels to show that stage syntax does not affect the root.
fn stages() -> [String; 13] {
    EVENT_STAGES.map(|stage| {
        let n = stage.name.to_ascii_uppercase();
        let mut text = format!(
            "; Synthetic {n} stage.\n\
             (DEFINE {n}.STEP (X) (CONS X '{n}) (RANK X) (WELL-FOUNDED X))\n\
             (VERIFY {n}.LEMMA (EQUAL ({n}.STEP X) (CONS X '{n})) (REFLEXIVITY (EQUAL X X)))\n\
             (SKOLEM {n}.WITNESS Y (X) ({n}.STEP X))\n"
        );
        if stage.name == "logic" {
            text = String::from(
                "(#1=(DEFINE LOGIC.STEP (X) (CONS X 'LOGIC) (RANK X) (WELL-FOUNDED X))\n\
                 (VERIFY LOGIC.LEMMA (EQUAL (LOGIC.STEP X) (CONS X 'LOGIC)) (REFLEXIVITY (EQUAL X X)))\n\
                 (SKOLEM LOGIC.WITNESS Y (X) (LOGIC.STEP X)))"
            );
        }
        if stage.opens_level() {
            text += &format!("(SWITCH {n}.PROOFP)\n");
        }
        // The last stage ends inside a comment without a trailing newline.
        text + &format!("(FINISH \"{}\") ; end", stage.name)
    })
}

fn memory() -> Arc<dyn Cas> {
    MemoryCas::default().into_dyn()
}

#[test]
fn canonical_order_matches_the_upstream_export() {
    let files: Vec<_> = canonical_event_slice_order()
        .iter()
        .map(|stage| stage.file)
        .collect();
    let mut expected = vec!["utilities.events", "logic.events"];
    let levels: Vec<_> = (2..=11).map(|n| format!("level{n}.events")).collect();
    expected.extend(levels.iter().map(String::as_str));
    expected.push("user.events");
    assert_eq!(files, expected);

    let levels: Vec<_> = EVENT_STAGES.iter().map(|stage| stage.level).collect();
    assert_eq!(levels, [1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 11]);
    let promotions = EVENT_STAGES.iter().filter(|s| s.opens_level()).count();
    assert_eq!(promotions, 10);
    for file in [
        "level1.events",
        "level02.events",
        "level12.events",
        "full.events",
    ] {
        assert_eq!(classify_event_filename(file), None, "{file}");
    }
}

#[test]
fn source_paths_group_user_with_level_eleven() {
    let cases = [
        ("bootstrap/utilities/top.lisp", 1),
        ("bootstrap/logic/top.lisp", 1),
        ("bootstrap/level2/level2.lisp", 2),
        ("bootstrap/level11/level11.lisp", 11),
        ("bootstrap/user/multiply.lisp", 11),
        ("bootstrap/user/symmetry/a", 11),
        ("bootstrap/jitawa/export.lisp", 1),
        ("bootstrap/proof-sizes.lsp", 1),
        ("ACL2/bootstrap/user/multiply.lisp", 11),
        ("ACL2/bootstrap/level7/a.lisp", 7),
        ("ACL2/levels/level10.lisp", 10),
        ("ACL2/logic/terms.lisp", 1),
        ("levels/level3-help.lisp", 3),
        ("levels/.sys/level8@useless-runes.lsp", 8),
        ("levels/cert.acl2", 1),
        ("Proofs/utilities.events", 1),
        ("Proofs/primitives.events", 1),
        ("Proofs/level9.events", 9),
        ("Proofs/level9/lemma.proof", 9),
        ("Proofs/user.events", 11),
        ("Proofs/user/lemma.proof", 11),
        ("Proofs/zip-proofs.sh", 1),
        ("level1/events", 1),
        ("level4/events", 4),
        ("user/events", 11),
        ("logic.events", 1),
        ("level6.events", 6),
        ("user.events", 11),
        ("level12.events", 1),
        ("README", 1),
    ];
    for (path, level) in cases {
        assert_eq!(level_for_source_path(path), level, "{path}");
    }
}

#[test]
fn split_stages_and_concatenated_export_have_the_same_root() {
    let stages = stages();
    let joined = stages.join("\n");
    let single = ingest(memory(), &joined).unwrap();
    let split = ingest_stages(memory(), &stages, &[]).unwrap();
    assert_eq!(split, single);
    assert_eq!(split.levels.len(), 11);
    assert_eq!(split.event_count, 13 * 4 + 10);

    let dir = tempfile::tempdir().unwrap();
    for (stage, text) in EVENT_STAGES.iter().zip(&stages) {
        fs::write(dir.path().join(stage.file), text).unwrap();
    }
    // Upstream also writes files and directories that the export ignores.
    fs::write(dir.path().join("primitives.events"), "(BOGUS").unwrap();
    fs::create_dir(dir.path().join("level2")).unwrap();
    fs::write(dir.path().join("level2/x.proof"), "(BOGUS").unwrap();
    let cas = memory();
    let from_dir = ingest_stage_dir(cas.clone(), dir.path(), &[]).unwrap();
    assert_eq!(from_dir, single);

    // Level 1 holds the kernel stages and the level2 events before its SWITCH.
    // Level 11 opens with LEVEL11.PROOFP and holds all of user.events.
    let world = |level| cas.epoch(from_dir.root, level).unwrap().world;
    let declared = |level, name: &str| {
        cas.declaration(&world(level), name.as_bytes())
            .unwrap()
            .is_some()
    };
    assert!(declared(1, "UTILITIES.STEP") && declared(1, "LEVEL2.LEMMA"));
    assert!(!declared(1, "LEVEL3.LEMMA") && declared(2, "LEVEL3.LEMMA"));
    assert!(!declared(10, "USER.LEMMA") && declared(11, "USER.LEMMA"));
    let last = cas.epoch(from_dir.root, 11).unwrap();
    // LEVEL11.PROOFP, FINISH "level11", then the four user.events forms.
    assert_eq!(last.event_count, 1 + 1 + 4);
    let promotion = cas.event(last.promotion.unwrap()).unwrap();
    let builder = promotion.arena().symbol(promotion.arguments()[0]);
    assert_eq!(
        (promotion.tag(), builder),
        ("SWITCH", Some("LEVEL11.PROOFP"))
    );
}

fn stage_failure(result: Result<impl std::fmt::Debug, Error>) -> (&'static str, String) {
    match result.unwrap_err() {
        Error::Stage { file, source } => (file, source.to_string()),
        other => panic!("expected a stage error, got {other}"),
    }
}

#[test]
fn misplaced_or_missing_stages_are_rejected() {
    let mut stages = stages();
    stages[5] = stages[5].replace("(SWITCH LEVEL5.PROOFP)", "");
    let (file, reason) = stage_failure(ingest_stages(memory(), &stages, &[]));
    assert_eq!(file, "level5.events");
    assert!(reason.contains("exactly the SWITCH"), "{reason}");

    let mut stages = self::stages();
    stages[12] += "\n(SWITCH USER.PROOFP)";
    let (file, reason) = stage_failure(ingest_stages(memory(), &stages, &[]));
    assert_eq!(file, "user.events");
    assert!(reason.contains("must not contain"), "{reason}");

    let mut stages = self::stages();
    stages[1] += "\n(SWITCH 2 C (CERTIFY C))";
    let (file, _) = stage_failure(ingest_stages(memory(), &stages, &[]));
    assert_eq!(file, "logic.events");

    let mut stages = self::stages();
    stages[8] += "\n(VERIFY";
    let (file, reason) = stage_failure(ingest_stages(memory(), &stages, &[]));
    assert_eq!(file, "level8.events");
    assert!(reason.contains("input byte"), "{reason}");

    let dir = tempfile::tempdir().unwrap();
    for (stage, text) in EVENT_STAGES.iter().zip(&self::stages()) {
        if stage.name != "user" {
            fs::write(dir.path().join(stage.file), text).unwrap();
        }
    }
    let (file, reason) = stage_failure(ingest_stage_dir(memory(), dir.path(), &[]));
    assert_eq!(file, "user.events");
    assert!(reason.contains("user.events"), "{reason}");
}
