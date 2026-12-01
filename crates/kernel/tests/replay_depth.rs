use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, Error, KernelLimits, KernelSession};
use serde_json::json;
use std::sync::Arc;

fn chain(session: &mut KernelSession, count: usize) -> Cid {
    let mut cid = session.intern_json(&json!({"$type":"vc.cov.proof#eqRefl","term":{"$type":"vc.cov.tm#boolLit","value":true}}).to_string()).unwrap();
    for _ in 1..count {
        cid = session
            .intern_json(
                &json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":cid.to_string()}})
                    .to_string(),
            )
            .unwrap();
    }
    cid
}

#[test]
fn fresh_certificate_depth_does_not_consume_the_native_thread_stack() {
    let cas = Arc::new(MemoryCas::default());
    let mut writer = KernelSession::new(cas.clone());
    let proof = chain(&mut writer, 180);
    assert_eq!(
        writer.checked_len(),
        0,
        "stored certificates confer no truth"
    );
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            let mut fresh = KernelSession::new(cas);
            let result = fresh.replay(&proof).unwrap();
            assert_eq!(result.proof, proof);
            assert_eq!(fresh.checked_len(), 180);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn iterative_scheduling_still_enforces_depth_and_node_budgets() {
    let cas = Arc::new(MemoryCas::default());
    let mut writer = KernelSession::new(cas.clone());
    let proof = chain(&mut writer, 25);
    let mut depth = KernelSession::with_limits(
        cas.clone(),
        KernelLimits {
            max_proof_depth: 24,
            ..KernelLimits::default()
        },
    );
    assert!(matches!(depth.replay(&proof), Err(Error::Depth)));
    assert_eq!(depth.checked_len(), 0);
    let mut nodes = KernelSession::with_limits(
        cas,
        KernelLimits {
            max_proof_nodes: 24,
            ..KernelLimits::default()
        },
    );
    assert!(matches!(nodes.replay(&proof), Err(Error::Limit)));
    assert_eq!(nodes.checked_len(), 0);
}
