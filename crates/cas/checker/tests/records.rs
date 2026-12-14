//! Schema and identity boundaries for native checker records.

use covalence_cas_checker::{CheckRequest, CheckResult, CheckRun, OciChecker, Verdict};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;

fn block() -> Cid<Bdasl> {
    Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"proof")
}

fn with_field(mut value: Value, key: &str, replacement: Value) -> Value {
    let Value::Map(fields) = &mut value else {
        panic!("expected a record")
    };
    fields.insert(key.into(), replacement);
    value
}

#[test]
fn theorem_uses_the_named_input_format() {
    let checker = Value::String("checker".into()).cid().unwrap();
    let problem = Value::Integer(221).cid().unwrap();
    let solution = Value::Integer(13).cid().unwrap();
    let proof = block();
    let partial = CheckRequest::theorem(checker, problem, None, None);
    assert_eq!(partial.inputs, [("problem".into(), problem)].into());
    let full = CheckRequest::theorem(checker, problem, Some(solution), Some(proof));
    let named = CheckRequest {
        checker,
        inputs: [
            ("proof".into(), proof),
            ("solution".into(), solution),
            ("problem".into(), problem),
        ]
        .into(),
    };
    let wire = named.to_value().unwrap();
    assert_eq!(wire.cid().unwrap(), full.to_value().unwrap().cid().unwrap());
    assert_eq!(CheckRequest::from_value(wire).unwrap(), full);
}

#[test]
fn encoding_checks_links_and_names_even_after_edits() {
    let key = Value::Null.cid().unwrap();
    let mut request = CheckRequest::theorem(key, block(), None, None);
    request.inputs.insert("x".repeat(255), key);
    assert!(request.validate().is_ok());
    for bad in ["", "..", "a/b", r"a\b", "x\0y", "é", &"x".repeat(256)] {
        request.inputs.insert(bad.into(), key);
        assert!(request.to_value().is_err());
        request.inputs.remove(bad);
    }
    request.checker = block();
    assert!(request.to_value().is_err());
}

#[test]
fn oci_defaults_are_explicit_and_bounds_are_positive() {
    let mut checker = OciChecker::new(format!("sha256:{}", "a".repeat(64)));
    let wire = checker.to_value().unwrap();
    checker.command = Some(vec![]);
    assert_ne!(checker.to_value().unwrap(), wire);
    checker.image = "latest".into();
    assert!(checker.to_value().is_err());
    for bound in [
        "timeout_ms",
        "cpu_millicores",
        "memory_bytes",
        "pids",
        "output_bytes",
    ] {
        assert!(
            OciChecker::from_value(with_field(wire.clone(), bound, Value::Integer(0))).is_err()
        );
    }
    let Value::Map(mut fields) = wire else {
        panic!("expected a record")
    };
    assert_eq!(fields.remove("command"), Some(Value::Null));
    assert!(OciChecker::from_value(Value::Map(fields)).is_err());
}

#[test]
fn decoders_require_exact_tags_fields_and_types() {
    let key = Value::Null.cid().unwrap();
    let result = CheckResult {
        request: key,
        verdict: Verdict::Inconclusive,
        output: None,
        diagnostics: None,
        metrics: [("delta".into(), i64::MIN)].into(),
    };
    let wire = result.to_value().unwrap();
    assert_eq!(CheckResult::from_value(wire.clone()).unwrap(), result);
    for (field, bad) in [
        ("type", Value::String("covalence.check.result.v2".into())),
        ("verdict", Value::String("PASS".into())),
        ("request", Value::String(key.to_string())),
        ("output", Value::Link(block())),
        (
            "metrics",
            Value::Map([("delta".into(), Value::Bool(true))].into()),
        ),
        ("extra", Value::Null),
    ] {
        assert!(CheckResult::from_value(with_field(wire.clone(), field, bad)).is_err());
    }
    let run = CheckRun {
        result: wire.cid().unwrap(),
        exit_code: -1,
        elapsed_ms: 0,
        log: Some(block()),
        artifacts: Default::default(),
    }
    .to_value()
    .unwrap();
    assert!(CheckRun::from_value(with_field(run.clone(), "log", Value::Link(key))).is_err());
    assert!(CheckRun::from_value(with_field(run, "elapsed_ms", Value::Integer(-1))).is_err());
}
