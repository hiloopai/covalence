use covalence_cas_memory::MemoryCas;
use covalence_ir_wasm::{Outcome, emit};
use covalence_kernel::{KernelSession, Receipt};
use covalence_lib_dasl::Value;
use covalence_proof_wasm::{Block, Bundle, generate, lower};
use covalence_wasm_runtime::{Error, run_component};
use std::sync::Arc;

fn fixture() -> Bundle {
    serde_json::from_str(include_str!("../../../../proofs/methane/bundle.json")).unwrap()
}

fn direct(bundle: &Bundle, session: &mut KernelSession) -> Receipt {
    for block in &bundle.blocks {
        let cid = if block.proof {
            session.submit_json(&block.json).unwrap().proof
        } else {
            session.intern_json(&block.json).unwrap()
        };
        assert_eq!(cid.to_string(), block.cid);
    }
    session.replay(&bundle.root.parse().unwrap()).unwrap()
}

#[test]
fn emitted_component_reconstructs_the_checked_certificate_in_a_fresh_session() {
    let bundle = fixture();
    let expected = direct(
        &bundle,
        &mut KernelSession::new(Arc::new(MemoryCas::default())),
    );
    let generated = generate(&bundle).unwrap();
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    let actual = run_component(&mut fresh, &generated.bytes, "", Some(&expected.judgment)).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(fresh.replay(&actual.proof).unwrap(), expected);
    assert_eq!(generate(&bundle).unwrap().bytes, generated.bytes);
}

#[test]
fn host_rejects_another_lhs_with_the_same_rhs_and_a_returned_data_cid() {
    let bundle = fixture();
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let expected = direct(&bundle, &mut session);
    let mut judgment: serde_json::Value =
        serde_json::from_str(&expected.judgment.to_json().unwrap()).unwrap();
    judgment["lhs"] = judgment["rhs"].clone();
    let different = Value::from_json(&judgment.to_string()).unwrap();
    let bytes = generate(&bundle).unwrap().bytes;
    assert!(matches!(
        run_component(
            &mut KernelSession::new(Arc::new(MemoryCas::default())),
            &bytes,
            "",
            Some(&different)
        ),
        Err(Error::JudgmentMismatch)
    ));

    let mut forged = bundle;
    forged.root = forged.blocks[0].cid.clone();
    let bytes = generate(&forged).unwrap().bytes;
    assert!(matches!(
        run_component(
            &mut KernelSession::new(Arc::new(MemoryCas::default())),
            &bytes,
            "",
            None
        ),
        Err(Error::Kernel { .. })
    ));
}

#[test]
fn import_errors_and_exact_string_mismatches_remain_guest_errors() {
    let mut invalid = fixture();
    invalid.blocks[0].proof = true; // A declaration is not an inference rule.
    let bytes = generate(&invalid).unwrap().bytes;
    assert!(matches!(
        run_component(
            &mut KernelSession::new(Arc::new(MemoryCas::default())),
            &bytes,
            "",
            None
        ),
        Err(Error::Guest { .. })
    ));

    for expected in ["wrong length".to_owned(), fixture().blocks[1].cid.clone()] {
        let mut wrong = fixture();
        wrong.blocks[0].cid = expected;
        let bytes = generate(&wrong).unwrap().bytes;
        assert!(matches!(
            run_component(
                &mut KernelSession::new(Arc::new(MemoryCas::default())),
                &bytes,
                "",
                None
            ),
            Err(Error::Guest { .. })
        ));
    }
}

#[test]
fn a_trap_preserves_prior_checked_state_and_does_not_produce_a_receipt() {
    let bundle = fixture();
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let expected = direct(&bundle, &mut session);
    let mut program = lower(&bundle);
    program.outcome = Outcome::Trap;
    let bytes = emit(&program).unwrap();
    assert!(matches!(
        run_component(&mut session, &bytes, "", Some(&expected.judgment)),
        Err(Error::Runtime { .. })
    ));
    assert_eq!(session.replay(&expected.proof).unwrap(), expected);
}

#[test]
fn canonical_abi_handles_unicode_and_memory_growth_without_compiling_a_guest() {
    let mut bundle = fixture();
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let expected = direct(&bundle, &mut session);
    let long_json = serde_json::to_string(&"🧪 Methane ".repeat(20_000)).unwrap();
    let cid = session.intern_json(&long_json).unwrap();
    bundle.blocks.push(Block {
        cid: cid.to_string(),
        json: long_json,
        proof: false,
    });
    let bytes = generate(&bundle).unwrap().bytes;
    let args = "λ".repeat(500_000); // Force the guest allocator to grow its memory.
    let actual = run_component(
        &mut KernelSession::new(Arc::new(MemoryCas::default())),
        &bytes,
        &args,
        Some(&expected.judgment),
    )
    .unwrap();
    assert_eq!(actual, expected);

    let mut program = lower(&bundle);
    let message = "unicode error λ🧪".repeat(10_000);
    program.outcome = Outcome::Error {
        message: message.clone(),
    };
    let bytes = emit(&program).unwrap();
    assert!(matches!(
        run_component(&mut KernelSession::new(Arc::new(MemoryCas::default())), &bytes, "", None),
        Err(Error::Guest { message: actual }) if actual == message
    ));
}
