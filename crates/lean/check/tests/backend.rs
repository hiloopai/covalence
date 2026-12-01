#![cfg(feature = "nanoda")]
use covalence_lean_check::{
    AllowedAxiom, BackendIdentity, Checker, Nanoda, Outcome, Policy, Request,
};
use covalence_lean_export::{Export, Limits};
use std::{path::PathBuf, time::Duration};
fn export() -> Export {
    Export::parse(br#"{"meta":{"exporter":{"name":"covalence","version":"0"},"lean":{"version":"4.29.0","githash":"0000000000000000000000000000000000000000"},"format":{"version":"3.1.0"}}}
{"str":{"pre":0,"str":"P"},"in":1}
{"sort":0,"ie":0}
{"axiom":{"name":1,"levelParams":[],"type":0,"isUnsafe":false}}
"#,Limits::default()).unwrap()
}
fn backend(executable: PathBuf) -> Nanoda {
    Nanoda {
        executable,
        identity: BackendIdentity {
            name: "test".into(),
            digest: "test-identity".into(),
        },
        threads: 1,
    }
}
fn policy() -> Policy {
    Policy {
        allowed_axioms: vec![AllowedAxiom::from_trusted_export(&export(), "P").unwrap()],
        nat_extension: false,
        string_extension: false,
    }
}
#[cfg(unix)]
#[test]
fn isolates_exit_failures_timeouts_and_spawn_errors() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checker");
    let ex = export();
    let p = policy();
    let invoke = |exe| {
        backend(exe).check(Request {
            export: &ex,
            policy: &p,
            timeout: Duration::from_secs(1),
        })
    };
    assert!(matches!(
        invoke(dir.path().join("missing")),
        Outcome::Failed(_)
    ));
    for (script, expected) in [
        ("#!/bin/sh\nexit 0\n", Outcome::Accepted),
        ("#!/bin/sh\nexit 1\n", Outcome::Failed(String::new())),
        ("#!/bin/sh\nexec sleep 10\n", Outcome::TimedOut),
    ] {
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            std::mem::discriminant(&invoke(path.clone())),
            std::mem::discriminant(&expected)
        );
    }
}
#[test]
#[ignore = "requires NANODA_BIN pointing to the pinned nanoda 0.4.30 executable"]
fn real_nanoda_policy() {
    let b = backend(
        std::env::var_os("NANODA_BIN")
            .expect("set NANODA_BIN")
            .into(),
    );
    let ex = export();
    let mut p = policy();
    assert_eq!(
        b.check(Request {
            export: &ex,
            policy: &p,
            timeout: Duration::from_secs(10)
        }),
        Outcome::Accepted
    );
    p.allowed_axioms.clear();
    assert!(matches!(
        b.check(Request {
            export: &ex,
            policy: &p,
            timeout: Duration::from_secs(10)
        }),
        Outcome::Rejected(_)
    ));
}

#[test]
#[ignore = "requires NANODA_BIN pointing to the pinned nanoda 0.4.30 executable"]
fn real_nanoda_checks_types() {
    let b = backend(
        std::env::var_os("NANODA_BIN")
            .expect("set NANODA_BIN")
            .into(),
    );
    let input = export();
    let mut events: Vec<_> = input.events().iter().map(|e| e.json().clone()).collect();
    events.pop();
    events.push(serde_json::json!({"def":{"name":1,"levelParams":[],"type":0,"value":0,"hints":"opaque","safety":"safe","all":[1]}}));
    let invalid = Export::from_events(events).unwrap();
    assert!(matches!(
        b.check(Request {
            export: &invalid,
            policy: &policy(),
            timeout: Duration::from_secs(10)
        }),
        Outcome::Failed(_)
    ));
}

fn events(export: &Export) -> Vec<serde_json::Value> {
    export.events().iter().map(|e| e.json().clone()).collect()
}

fn assert_rejected(export: Export, policy: &Policy) {
    let outcome = backend("unused".into()).check(Request {
        export: &export,
        policy,
        timeout: Duration::from_secs(1),
    });
    assert!(matches!(outcome, Outcome::Rejected(_)), "{outcome:?}");
}

#[test]
fn rejects_unapproved_changed_and_unsafe_axioms_before_spawn() {
    let mut empty = policy();
    empty.allowed_axioms.clear();
    assert_rejected(export(), &empty);
    for unsafe_field in [serde_json::json!(true), serde_json::json!("false")] {
        let mut changed = events(&export());
        changed[3]["axiom"]["isUnsafe"] = unsafe_field;
        assert_rejected(Export::from_events(changed).unwrap(), &policy());
    }

    let mut changed = events(&export());
    changed.insert(2, serde_json::json!({"succ":0,"il":1}));
    changed[3]["sort"] = 1.into();
    assert_rejected(Export::from_events(changed).unwrap(), &policy());
}

#[test]
fn rejects_duplicate_ambiguous_and_unresolved_declarations() {
    let mut duplicate = events(&export());
    duplicate.push(duplicate[3].clone());
    assert_rejected(Export::from_events(duplicate).unwrap(), &policy());

    let mut ambiguous = events(&export());
    ambiguous[1]["str"]["str"] = "A.B".into();
    assert_rejected(Export::from_events(ambiguous).unwrap(), &policy());

    let mut unresolved = events(&export());
    unresolved[2] = serde_json::json!({"const":{"name":1,"us":[]},"ie":0});
    unresolved.insert(
        2,
        serde_json::json!({"str":{"pre":0,"str":"Missing"},"in":2}),
    );
    unresolved[3]["const"]["name"] = 2.into();
    assert!(
        AllowedAxiom::from_trusted_export(&Export::from_events(unresolved).unwrap(), "P").is_err()
    );
}

fn with_dependency() -> Export {
    let mut input = events(&export());
    input.pop();
    input.extend([
        serde_json::json!({"str":{"pre":0,"str":"T"},"in":2}),
        serde_json::json!({"succ":0,"il":1}),
        serde_json::json!({"sort":1,"ie":1}),
        serde_json::json!({"def":{"name":2,"levelParams":[],"type":1,"value":0,"hints":"opaque","safety":"safe","all":[2]}}),
        serde_json::json!({"const":{"name":2,"us":[]},"ie":2}),
        serde_json::json!({"axiom":{"name":1,"levelParams":[],"type":2,"isUnsafe":false}}),
    ]);
    Export::from_events(input).unwrap()
}

#[test]
fn closure_binds_declaration_bodies_beyond_the_axiom_event_cid() {
    let trusted = with_dependency();
    let approval = AllowedAxiom::from_trusted_export(&trusted, "P").unwrap();
    let mut changed = events(&trusted);
    changed[6]["def"]["value"] = 1.into();
    let changed = Export::from_events(changed).unwrap();
    assert_eq!(
        trusted.to_dag().unwrap().event_cids().last(),
        changed.to_dag().unwrap().event_cids().last()
    );
    assert_ne!(
        approval,
        AllowedAxiom::from_trusted_export(&changed, "P").unwrap()
    );
    assert_rejected(
        changed,
        &Policy {
            allowed_axioms: vec![approval],
            ..policy()
        },
    );
}

#[test]
fn closure_digest_survives_table_renumbering() {
    let mut changed = events(&export());
    changed[1]["in"] = 2.into();
    changed[3]["axiom"]["name"] = 2.into();
    changed.insert(
        1,
        serde_json::json!({"str":{"pre":0,"str":"Unused"},"in":1}),
    );
    assert_eq!(
        AllowedAxiom::from_trusted_export(&export(), "P").unwrap(),
        AllowedAxiom::from_trusted_export(&Export::from_events(changed).unwrap(), "P").unwrap()
    );
}
