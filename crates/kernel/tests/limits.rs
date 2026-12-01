mod support;
use covalence_kernel::{Error, KernelLimits, KernelSession, Tm, Ty, Value, Var};
use std::sync::Arc;
#[test]
fn replay_and_block_budgets_fail_without_issuing_theorems() {
    let mut source = support::session();
    let p = Var::new("p", Ty::bool()).unwrap().term();
    let proof = source
        .intern(
            Value::from_json(&format!(
                r#"{{"$type":"vc.cov.proof#id","term":{}}}"#,
                p.value().to_json().unwrap()
            ))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(source.blocks().count(), 1);
    let cas = Arc::clone(source.cas());
    for limits in [
        KernelLimits {
            max_proof_depth: 0,
            ..Default::default()
        },
        KernelLimits {
            max_proof_nodes: 0,
            ..Default::default()
        },
        KernelLimits {
            max_block_bytes: 1,
            ..Default::default()
        },
    ] {
        let mut limited = KernelSession::with_limits(cas.clone(), limits);
        assert!(matches!(
            limited.replay(&proof),
            Err(Error::Limit | Error::Depth)
        ));
        assert_eq!(limited.checked_len(), 0);
    }
    let mut normal = KernelSession::new(cas);
    assert_eq!(normal.theorem(&proof).unwrap().seq().lhs, p);
    assert_eq!(normal.checked_len(), 1);
}
#[test]
fn reduction_budget_is_used_by_certificate_replay() {
    let mut source = support::session();
    let computation = Tm::succ(Tm::nat(0u8)).unwrap();
    let proof = source
        .intern(
            Value::from_json(&format!(
                r#"{{"$type":"vc.cov.proof#termReduce","term":{}}}"#,
                computation.value().to_json().unwrap()
            ))
            .unwrap(),
        )
        .unwrap();
    let mut limits = KernelLimits::default();
    limits.reduction.max_work = 0;
    let mut limited = KernelSession::with_limits(Arc::clone(source.cas()), limits);
    assert!(matches!(limited.replay(&proof), Err(Error::Limit)));
    assert_eq!(limited.checked_len(), 0);
    assert!(source.replay(&proof).is_ok());
}

#[test]
fn shared_conclusions_exhaust_judgment_budget_without_entering_cache() {
    use serde_json::json;

    let mut session = KernelSession::with_limits(
        Arc::new(covalence_cas_memory::MemoryCas::default()),
        KernelLimits {
            judgment: covalence_kernel::JudgmentLimits {
                max_nodes: 10,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let truth = session
        .submit_json(r#"{"$type":"vc.cov.proof#truth"}"#)
        .unwrap();
    let duplicate = |proof: covalence_kernel::Cid| {
        let link = json!({"$link":proof.to_string()});
        json!({"$type":"vc.cov.proof#allIntro","premises":[link,link]}).to_string()
    };
    let pair = session.submit_json(&duplicate(truth.proof)).unwrap();
    let four = session.submit_json(&duplicate(pair.proof)).unwrap();
    let eight = session.intern_json(&duplicate(four.proof)).unwrap();
    let count = session.checked_len();

    for _ in 0..2 {
        assert!(matches!(session.replay(&eight), Err(Error::Limit)));
        assert_eq!(session.checked_len(), count);
    }
    assert_eq!(session.replay(&four.proof).unwrap(), four);
}

#[test]
fn expanded_assumptions_exhaust_judgment_budget_without_entering_cache() {
    use serde_json::json;

    let mut session = KernelSession::with_limits(
        Arc::new(covalence_cas_memory::MemoryCas::default()),
        KernelLimits {
            judgment: covalence_kernel::JudgmentLimits {
                max_nodes: 10,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let alpha = Ty::variable("a").unwrap();
    let x = Var::new("x", alpha).unwrap().term();
    let lhs = Tm::eq(vec![x.clone(), x]).unwrap();
    let as_json = |value: Value| {
        serde_json::from_str::<serde_json::Value>(&value.to_json().unwrap()).unwrap()
    };
    let premise = session
        .submit_json(&json!({"$type":"vc.cov.proof#truth","lhs":as_json(lhs.value())}).to_string())
        .unwrap();

    // Instantiation shares a single replacement type across the occurrences
    // in the assumption. The Boolean literal conclusion stays unchanged.
    let pair = Ty::function(Ty::bool(), Ty::bool());
    let ty = Ty::function(pair.clone(), pair);
    let proof = session
        .intern_json(
            &json!({
                "$type":"vc.cov.proof#typeInst",
                "premise":{"$link":premise.proof.to_string()},
                "types":{"a": as_json(ty.value())}
            })
            .to_string(),
        )
        .unwrap();
    assert!(matches!(session.replay(&proof), Err(Error::Limit)));
    assert_eq!(session.checked_len(), 1);
    assert_eq!(session.replay(&premise.proof).unwrap(), premise);
}

#[test]
fn judgment_payload_limit_counts_literal_occurrences() {
    use serde_json::json;

    let mut session = KernelSession::with_limits(
        Arc::new(covalence_cas_memory::MemoryCas::default()),
        KernelLimits {
            judgment: covalence_kernel::JudgmentLimits {
                max_payload_bytes: 3,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // Reflexivity reports two occurrences of the same two-byte numeral.
    let term =
        serde_json::from_str::<serde_json::Value>(&Tm::nat(256u16).value().to_json().unwrap())
            .unwrap();
    assert!(matches!(
        session.submit_json(&json!({"$type":"vc.cov.proof#eqRefl","term":term}).to_string()),
        Err(Error::Limit)
    ));
    assert_eq!(session.checked_len(), 0);
}

#[test]
fn judgment_depth_is_checked_before_expansion() {
    use serde_json::json;

    let mut session = support::session();
    let mut proof = session
        .submit_json(r#"{"$type":"vc.cov.proof#truth"}"#)
        .unwrap()
        .proof;
    for _ in 0..62 {
        proof = session
            .submit_json(
                &json!({"$type":"vc.cov.proof#allIntro","premises":[{"$link":proof.to_string()}]})
                    .to_string(),
            )
            .unwrap()
            .proof;
    }
    let rejected = session
        .intern_json(
            &json!({"$type":"vc.cov.proof#allIntro","premises":[{"$link":proof.to_string()}]})
                .to_string(),
        )
        .unwrap();
    assert!(matches!(session.replay(&rejected), Err(Error::Limit)));
    assert_eq!(session.checked_len(), 63);
}
