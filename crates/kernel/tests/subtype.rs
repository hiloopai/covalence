mod support;
use covalence_kernel::{Tm, Ty, Value, Var};
fn value(json: String) -> Value {
    Value::from_json(&json).unwrap()
}
#[test]
fn subtype_law_certificates_replay_a_real_closed_witness_and_reject_claims() {
    let mut source = support::session();
    let n = Var::new("n", Ty::nat()).unwrap();
    let predicate = Tm::lambda(n, Tm::bool(true));
    let witness = Tm::nat(0u8);
    let application = Tm::app(predicate.clone(), witness.clone()).unwrap();
    let reduction = source
        .submit(value(format!(
            r#"{{"$type":"vc.cov.proof#termReduce","term":{}}}"#,
            application.value().to_json().unwrap()
        )))
        .unwrap();
    let reverse = source
        .submit(value(format!(
            r#"{{"$type":"vc.cov.proof#eqSymm","premise":{{"$link":"{}"}}}}"#,
            reduction.proof
        )))
        .unwrap();
    let truth = source
        .submit(value(r#"{"$type":"vc.cov.proof#truth"}"#.into()))
        .unwrap();
    let checked=source.submit(value(format!(r#"{{"$type":"vc.cov.proof#eqMp","equation":{{"$link":"{}"}},"premise":{{"$link":"{}"}}}}"#,reverse.proof,truth.proof))).unwrap();
    let make = |tag: &str, premise| {
        value(format!(
            r#"{{"$type":"vc.cov.proof#{tag}","predicate":{},"witness":{},"premise":{{"$link":"{premise}"}}}}"#,
            predicate.value().to_json().unwrap(),
            witness.value().to_json().unwrap()
        ))
    };
    let abs_rep = source.submit(make("subtypeAbsRep", checked.proof)).unwrap();
    let rep_abs = source.submit(make("subtypeRepAbs", checked.proof)).unwrap();
    let mut fresh = support::session();
    for (cid, bytes) in source.blocks() {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert_eq!(fresh.replay(&abs_rep.proof).unwrap(), abs_rep);
    assert_eq!(fresh.replay(&rep_abs.proof).unwrap(), rep_abs);
    let data = source.intern(checked.judgment).unwrap();
    assert!(source.submit(make("subtypeAbsRep", data)).is_err());
    let assumed = source
        .submit(value(format!(
            r#"{{"$type":"vc.cov.proof#id","term":{}}}"#,
            application.value().to_json().unwrap()
        )))
        .unwrap();
    assert!(source.submit(make("subtypeAbsRep", assumed.proof)).is_err());
    assert!(source.submit(make("subtypeRepAbs", truth.proof)).is_err());
}
