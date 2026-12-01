use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::KernelSession;
use covalence_wasm_runtime::{ComponentLimits, Error, run_component_many_with_limits};
use wasm_encoder::{
    CodeSection, ConstExpr, DataSection, ExportKind, ExportSection, Function, FunctionSection,
    Instruction, MemorySection, MemoryType, Module, TypeSection, ValType,
};

// A core canonical-ABI result with independently controlled list and string
// metadata. It does not call host inference: its valid result refers to an
// existing checked proof, so a result rejection must preserve that session.
fn result_component(records: &[[u32; 4]], shared_strings: &[u8]) -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32; 2], [ValType::I32]);
    types.ty().function([ValType::I32; 4], [ValType::I32]);
    types.ty().function([ValType::I32], []);
    module.section(&types);
    let mut functions = FunctionSection::new();
    functions.function(0).function(1).function(2);
    module.section(&functions);
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(1),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);
    let mut exports = ExportSection::new();
    exports.export("memory", ExportKind::Memory, 0);
    exports.export("covalence:kernel/proof@0.1.0#run-many", ExportKind::Func, 0);
    exports.export("cabi_realloc", ExportKind::Func, 1);
    exports.export(
        "cabi_post_covalence:kernel/proof@0.1.0#run-many",
        ExportKind::Func,
        2,
    );
    module.section(&exports);
    let mut run = Function::new([]);
    run.instruction(&Instruction::I32Const(0));
    run.instruction(&Instruction::End);
    let mut realloc = Function::new([]);
    realloc.instruction(&Instruction::I32Const(64_000));
    realloc.instruction(&Instruction::End);
    // Real Rust guests release their result memory in post-return. Poisoning
    // this fixture's string storage catches delayed reads of guest cursors.
    let mut post_return = Function::new([]);
    post_return.instruction(&Instruction::I32Const(32_768));
    post_return.instruction(&Instruction::I32Const(255));
    post_return.instruction(&Instruction::I32Const(8_192));
    post_return.instruction(&Instruction::MemoryFill(0));
    post_return.instruction(&Instruction::End);
    let mut code = CodeSection::new();
    code.function(&run)
        .function(&realloc)
        .function(&post_return);
    module.section(&code);

    let mut data = DataSection::new();
    let mut result = vec![0; 4]; // result::ok, padding to the list's alignment
    result.extend(32_u32.to_le_bytes());
    result.extend(u32::try_from(records.len()).unwrap().to_le_bytes());
    data.active(0, &ConstExpr::i32_const(0), result);
    let records = records
        .iter()
        .flat_map(|record| record.iter().flat_map(|field| field.to_le_bytes()))
        .collect::<Vec<_>>();
    data.active(0, &ConstExpr::i32_const(32), records);
    data.active(0, &ConstExpr::i32_const(32_768), shared_strings.to_vec());
    module.section(&data);

    let mut core = module.finish();
    let mut resolve = wit_parser::Resolve::default();
    let package = resolve.push_str(
        "results.wit",
        "package covalence:kernel@0.1.0; interface proof { record named-proof { name: string, proof: string, } run-many: func(args: string) -> result<list<named-proof>, string>; } world component { export proof; }",
    ).unwrap();
    let world = resolve.select_world(&[package], Some("component")).unwrap();
    wit_component::embed_component_metadata(
        &mut core,
        &resolve,
        world,
        wit_component::StringEncoding::UTF8,
    )
    .unwrap();
    wit_component::ComponentEncoder::default()
        .module(&core)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap()
}

#[test]
fn excessive_result_allocation_exhausts_transfer_fuel_before_record_strings_are_lifted() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let existing = session
        .submit_json(r#"{"$type":"vc.cov.proof#truth"}"#)
        .unwrap();
    let checked = session.checked_len();
    // The 1,000-record list itself fits inside guest memory, while every
    // string points outside it. Eager lifting would trap before checking the
    // configured count. Wasmtime must charge the owned Vec's allocation to the
    // separate transfer budget before allocation or string traversal.
    let records = vec![[u32::MAX, 1, u32::MAX, 1]; 1_000];
    let bytes = result_component(&records, &[]);
    let result = run_component_many_with_limits(
        &mut session,
        &bytes,
        "",
        ComponentLimits {
            max_results: 16,
            max_transfer_bytes: 10_000,
            ..Default::default()
        },
    );
    match result {
        Err(Error::Runtime { source }) => {
            assert!(format!("{source:#}").contains("fuel allocated for hostcalls"))
        }
        other => panic!("expected transfer fuel exhaustion before string traversal, got {other:?}"),
    }
    assert_eq!(session.checked_len(), checked);
    assert_eq!(session.replay(&existing.proof).unwrap(), existing);
}

#[test]
fn overlapping_strings_are_size_checked_and_owned_before_post_return() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let existing = session
        .submit_json(r#"{"$type":"vc.cov.proof#truth"}"#)
        .unwrap();
    let checked = session.checked_len();
    let proof = existing.proof.to_string();
    let proof_len = u32::try_from(proof.len()).unwrap();
    let mut shared = proof.as_bytes().to_vec();
    shared.resize(1_024, b'a');
    // Each field starts at the same address, preventing guest-memory size from
    // being mistaken for a bound on copies of overlapping result strings.
    for (name_len, returned_proof_len, label) in [(129, proof_len, "name"), (1, 257, "proof")] {
        let bytes = result_component(&[[32_768, name_len, 32_768, returned_proof_len]], &shared);
        let result =
            run_component_many_with_limits(&mut session, &bytes, "", ComponentLimits::default());
        match result {
            Err(Error::Guest { message }) => assert!(message.contains(label), "{message}"),
            other => panic!("expected an overlong {label} rejection, got {other:?}"),
        }
        assert_eq!(session.checked_len(), checked);
        assert_eq!(session.replay(&existing.proof).unwrap(), existing);
    }
    // The same ABI and overlapping storage work with permitted field lengths,
    // even though post-return poisons the guest bytes before call() returns.
    let bytes = result_component(&[[32_768, 1, 32_768, proof_len]], &shared);
    let accepted =
        run_component_many_with_limits(&mut session, &bytes, "", ComponentLimits::default())
            .unwrap();
    assert_eq!(accepted.entries.get(&proof[..1]), Some(&existing));
}

#[test]
fn every_copy_of_an_overlapping_string_consumes_transfer_fuel() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let existing = session
        .submit_json(r#"{"$type":"vc.cov.proof#truth"}"#)
        .unwrap();
    let checked = session.checked_len();
    // Only 4 KiB of guest string memory is used, but eight copies would cost
    // more than the host's 10,000-byte lifting budget. They must each be charged
    // before the corresponding owned copy, including repeated pointers.
    let records = [[32_768, 1, 32_768, 4_096]; 8];
    let bytes = result_component(&records, &vec![b'a'; 4_096]);
    let result = run_component_many_with_limits(
        &mut session,
        &bytes,
        "",
        ComponentLimits {
            max_transfer_bytes: 10_000,
            ..Default::default()
        },
    );
    match result {
        Err(Error::Runtime { source }) => {
            assert!(format!("{source:#}").contains("fuel allocated for hostcalls"))
        }
        other => panic!("expected overlapping-string transfer fuel exhaustion, got {other:?}"),
    }
    assert_eq!(session.checked_len(), checked);
    assert_eq!(session.replay(&existing.proof).unwrap(), existing);
}
