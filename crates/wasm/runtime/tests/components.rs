use covalence_cas_memory::MemoryCas;
use std::sync::Arc;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
};

use covalence_kernel::{KernelSession, Receipt};
use covalence_lib_dasl::Value;
use covalence_math_nat::{Nat, NatDefinitions, literal, variable};
use covalence_wasm_runtime::{
    ComponentLimits, Error, build_export, certificate_bundle, component_cid, run_component,
    run_component_with_limits,
};
use wasm_encoder::{
    CodeSection, ConstExpr, DataSection, ExportKind, ExportSection, Function, FunctionSection,
    Instruction, MemorySection, MemoryType, Module, TypeSection, ValType,
};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../../proofs/methane/bundle.json")).unwrap()
}

fn direct_swap(session: &mut KernelSession) -> Receipt {
    let bundle = fixture();
    for block in bundle["blocks"].as_array().unwrap() {
        let json = block["json"].as_str().unwrap();
        let cid = if block["proof"].as_bool().unwrap() {
            session.submit_json(json).unwrap().proof
        } else {
            session.intern_json(json).unwrap()
        };
        assert_eq!(cid.to_string(), block["cid"].as_str().unwrap());
    }
    session
        .replay(&bundle["root"].as_str().unwrap().parse().unwrap())
        .unwrap()
}

fn install_naturals(session: &mut KernelSession) -> NatDefinitions {
    NatDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string())).unwrap()
}

fn direct_nat_proof(session: &mut KernelSession, mode: &str) -> (Receipt, NatDefinitions) {
    let definitions = install_naturals(session);
    let infer = |json: &str| {
        session
            .submit_json(json)
            .map(|receipt| receipt.proof.to_string())
    };
    let proof = match mode {
        "nat-add-zero" => definitions.prove_add_zero(infer),
        "nat-mul-zero" => definitions.prove_mul_zero(infer),
        "nat-pow-zero" => definitions.prove_pow_zero(infer),
        _ => panic!("unknown natural-number lemma {mode}"),
    }
    .unwrap()
    .parse()
    .unwrap();
    (session.replay(&proof).unwrap(), definitions)
}

fn copy_and_replay(session: &mut KernelSession, receipt: &Receipt) -> Receipt {
    let bundle = certificate_bundle(session, &receipt.proof).unwrap();
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for block in bundle["blocks"].as_array().unwrap() {
        let value = Value::from_json(block["json"].as_str().unwrap()).unwrap();
        fresh
            .insert_block(
                block["cid"].as_str().unwrap().parse().unwrap(),
                value.encode().unwrap(),
            )
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    fresh.replay(&receipt.proof).unwrap()
}

fn memory_growth_component(proof: &str) -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32; 2], [ValType::I32]);
    types.ty().function([ValType::I32; 4], [ValType::I32]);
    module.section(&types);
    let mut functions = FunctionSection::new();
    functions.function(0).function(1);
    module.section(&functions);
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);
    let mut exports = ExportSection::new();
    exports.export("memory", ExportKind::Memory, 0);
    exports.export("covalence:kernel/proof@0.1.0#run", ExportKind::Func, 0);
    exports.export("cabi_realloc", ExportKind::Func, 1);
    module.section(&exports);
    let mut run = Function::new([]);
    run.instruction(&Instruction::I32Const(1024));
    run.instruction(&Instruction::MemoryGrow(0));
    run.instruction(&Instruction::Drop);
    // Without the host limit, this returns an existing valid certificate.
    run.instruction(&Instruction::I32Const(0));
    run.instruction(&Instruction::End);
    let mut realloc = Function::new([]);
    realloc.instruction(&Instruction::I32Const(1024));
    realloc.instruction(&Instruction::End);
    let mut code = CodeSection::new();
    code.function(&run).function(&realloc);
    module.section(&code);
    let mut data = DataSection::new();
    let mut result = vec![0; 4]; // result::ok tag
    result.extend(64_u32.to_le_bytes());
    result.extend(u32::try_from(proof.len()).unwrap().to_le_bytes());
    data.active(0, &ConstExpr::i32_const(0), result);
    data.active(0, &ConstExpr::i32_const(64), proof.as_bytes().to_vec());
    module.section(&data);
    let mut core = module.finish();
    let mut resolve = wit_parser::Resolve::default();
    let package = resolve
        .push_str(
            "limits.wit",
            "package covalence:kernel@0.1.0; interface proof { run: func(args: string) -> result<string, string>; } world component { export proof; }",
        )
        .unwrap();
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
fn uploaded_component_cannot_grow_past_host_limit_or_discard_checked_state() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let expected = direct_swap(&mut session);
    let bytes = memory_growth_component(&expected.proof.to_string());
    let rejected = run_component(&mut session, &bytes, "", Some(&expected.judgment));
    match rejected {
        Err(Error::Runtime { source }) => assert!(format!("{source:#}").contains("memory")),
        other => panic!("expected a memory-limit trap, got {other:?}"),
    }
    assert_eq!(session.replay(&expected.proof).unwrap(), expected);
}

#[test]
fn component_returns_checked_full_judgment_and_cannot_promote_data() {
    let bytes = fs::read(root().join("target/glu/methane/swap.wasm"))
        .expect("build the fixture with scripts/proofs/build.py before testing");
    let expected = direct_swap(&mut KernelSession::new(Arc::new(MemoryCas::default())));
    assert_eq!(
        expected.judgment.cid().unwrap().to_string(),
        "bafyr4ifro3eeix434erbdvm7qtuynyr2g676xhf4mqgcq7ksnyjus3n6ja"
    );
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let actual = run_component(&mut session, &bytes, "", Some(&expected.judgment)).unwrap();
    assert_eq!(actual, expected);

    // A guest returning an existing judgment block is not a checked certificate.
    let data = session.intern(expected.judgment.clone()).unwrap();
    let forged = run_component(&mut session, &bytes, &format!("return:{data}"), None);
    assert!(matches!(forged, Err(Error::Kernel { .. })));

    // Traps do not discard the host's session, or become a proof receipt.
    let trapped = run_component(&mut session, &bytes, "trap", None);
    assert!(matches!(trapped, Err(Error::Runtime { .. })));
    assert_eq!(session.replay(&actual.proof).unwrap(), actual);
    assert!(session.block(&data).is_ok());

    let mismatch = run_component(&mut session, &bytes, "", Some(&Value::Integer(0)));
    assert!(matches!(mismatch, Err(Error::JudgmentMismatch)));
}

#[test]
fn single_result_path_enforces_result_count_and_cid_length() {
    let bytes = fs::read(root().join("target/glu/methane/swap.wasm"))
        .expect("build the fixture with scripts/proofs/build.py before testing");
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let limits = ComponentLimits {
        max_results: 0,
        ..ComponentLimits::default()
    };
    assert!(matches!(
        run_component_with_limits(&mut session, &bytes, "", None, limits),
        Err(Error::Guest { message }) if message.contains("result count")
    ));
    assert_eq!(session.checked_len(), 0);
    let oversized = format!("return:{}", "x".repeat(257));
    assert!(matches!(
        run_component(&mut session, &bytes, &oversized, None),
        Err(Error::Guest { message }) if message.contains("CID exceeds")
    ));
    assert_eq!(session.checked_len(), 0);
}

#[test]
fn guest_defines_addition_from_recursion_and_proves_its_numeric_result() {
    use serde_json::json;
    let bytes = fs::read(root().join("target/glu/methane/swap.wasm"))
        .expect("build the Rust proof guest before testing");
    let mut native = KernelSession::new(Arc::new(MemoryCas::default()));
    let definitions = install_naturals(&mut native);
    let term = definitions.add(&literal(&Nat::from(3_u8)), &literal(&Nat::from(4_u8)));
    let direct = native
        .submit_json(&json!({"$type":"vc.cov.proof#natReduce","term":term}).to_string())
        .unwrap();
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let actual = run_component(&mut session, &bytes, "nat-add", None).unwrap();
    let expected = Value::from_json(
        &json!({"$type":"vc.cov.judgment",
            "lhs":{"$type":"vc.cov.tm#all","args":[]},
            "rhs":{"$type":"vc.cov.tm#eq","args":[term,literal(&Nat::from(7_u8))]}
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(actual, direct);
    assert_eq!(actual.judgment, expected);
    assert_eq!(session.replay(&actual.proof).unwrap(), actual);
    assert_eq!(copy_and_replay(&mut session, &actual), actual);
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    assert_eq!(
        run_component(&mut fresh, &bytes, "nat-add", Some(&expected)).unwrap(),
        actual
    );
    assert!(matches!(
        run_component(&mut fresh, &bytes, "nat-add", Some(&Value::Integer(7))),
        Err(Error::JudgmentMismatch)
    ));
    assert_eq!(fresh.replay(&actual.proof).unwrap(), actual);
}

#[test]
fn shared_native_and_guest_lemmas_prove_the_same_assumption_free_forall() {
    use serde_json::json;
    let bytes = fs::read(root().join("target/glu/methane/swap.wasm"))
        .expect("build the Rust proof guest before testing");
    for mode in ["nat-add-zero", "nat-mul-zero", "nat-pow-zero"] {
        let mut native = KernelSession::new(Arc::new(MemoryCas::default()));
        let (expected, definitions) = direct_nat_proof(&mut native, mode);
        let n = variable("n");
        let zero = literal(&Nat::ZERO);
        let (term, normal) = match mode {
            "nat-add-zero" => (definitions.add(&n, &zero), n.clone()),
            "nat-mul-zero" => (definitions.mul(&n, &zero), zero),
            "nat-pow-zero" => (definitions.pow(&n, &zero), literal(&Nat::from(1_u8))),
            _ => unreachable!(),
        };
        let rhs = covalence_math_hol::canonical_syntax(&json!({
            "$type":"vc.cov.tm#forall","var":n,
            "body":{"$type":"vc.cov.tm#eq","args":[term,normal]}
        }));
        let expected_json = json!({
            "$type":"vc.cov.judgment",
            "lhs":{"$type":"vc.cov.tm#all","args":[]},
            "rhs":rhs
        });
        let full_sequent = Value::from_json(&expected_json.to_string()).unwrap();
        assert_eq!(expected.judgment, full_sequent, "{mode}");

        let mut guest = KernelSession::new(Arc::new(MemoryCas::default()));
        let actual = run_component(&mut guest, &bytes, mode, Some(&full_sequent)).unwrap();
        assert_eq!(actual, expected, "{mode}: proof CID and full sequent");
        assert_eq!(guest.replay(&actual.proof).unwrap(), actual);
        assert_eq!(copy_and_replay(&mut guest, &actual), actual);

        let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
        assert_eq!(
            run_component(&mut fresh, &bytes, mode, Some(&full_sequent)).unwrap(),
            actual,
            "{mode}: deterministic fresh execution"
        );
        // The conclusion alone does not identify what a component proved.
        let mut wrong_assumptions = expected_json;
        wrong_assumptions["lhs"] = json!({"$type":"vc.cov.tm#all","args":[
            {"$type":"vc.cov.tm#var","name":"p","ty":{"$type":"vc.cov.ty#bool"}}
        ]});
        let wrong = Value::from_json(&wrong_assumptions.to_string()).unwrap();
        assert!(matches!(
            run_component(&mut fresh, &bytes, mode, Some(&wrong)),
            Err(Error::JudgmentMismatch)
        ));
        assert_eq!(fresh.replay(&actual.proof).unwrap(), actual);
    }
}

#[test]
fn exports_checked_rewrite_dependencies_and_replays_in_a_fresh_session() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    direct_swap(&mut session);
    let bundle = fixture();
    let identity: serde_json::Value =
        serde_json::from_str(bundle["blocks"][2]["json"].as_str().unwrap()).unwrap();
    let term = &identity["term"];
    let equation = serde_json::json!({
        "$type":"vc.cov.tm#eq", "args":[term["args"][0], term["args"][1]]
    });
    let law = session
        .submit_json(
            &serde_json::json!({
                "$type":"vc.cov.proof#id", "term":equation
            })
            .to_string(),
        )
        .unwrap();
    let unavailable_metadata = component_cid(b"unavailable non-mathematical metadata");
    let rewritten = session
        .submit_json(
            &serde_json::json!({
                "$type":"vc.cov.proof#eqRewrite", "equation":{"$link":law.proof.to_string()},
                "term":term, "path":[0],
                "meta":{"note":{"$link":unavailable_metadata.to_string()}}
            })
            .to_string(),
        )
        .unwrap();
    let output = std::env::temp_dir().join(format!("methane-proof-export-{}", std::process::id()));
    let exported = build_export(&mut session, &rewritten.proof, &output).unwrap();
    assert_eq!(exported.component, component_cid(&exported.bytes));
    assert_eq!(exported.receipt, rewritten);
    assert!(output.join("source/src/lib.rs").is_file());
    assert!(output.join("source/wit/proof.wit").is_file());
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    let receipt =
        run_component(&mut fresh, &exported.bytes, "", Some(&rewritten.judgment)).unwrap();
    assert_eq!(receipt, rewritten);

    // Rebuilding a cached default fixture after another export must not copy
    // the other guest's shared-target artifact.
    let build = Command::new("python3")
        .arg(root().join("scripts/proofs/build.py"))
        .arg("--output")
        .arg(root().join("target/glu/methane/swap.wasm"))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let bytes = fs::read(root().join("target/glu/methane/swap.wasm")).unwrap();
    let swap = run_component(
        &mut KernelSession::new(Arc::new(MemoryCas::default())),
        &bytes,
        "",
        None,
    )
    .unwrap();
    assert_eq!(swap.proof.to_string(), fixture()["root"].as_str().unwrap());
    fs::remove_dir_all(output).unwrap();
}

#[test]
fn concurrent_sibling_exports_preserve_each_requested_proof() {
    let mut native = KernelSession::new(Arc::new(MemoryCas::default()));
    let swap = direct_swap(&mut native);
    let mut projection_bundle = fixture();
    projection_bundle["root"] = projection_bundle["blocks"][3]["cid"].clone();
    let projection = native
        .replay(&projection_bundle["root"].as_str().unwrap().parse().unwrap())
        .unwrap();
    assert_ne!(swap.proof, projection.proof);
    assert_ne!(swap.judgment, projection.judgment);

    let directory = std::env::temp_dir().join(format!(
        "covalence-concurrent-proof-build-{}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).unwrap();
    let mut children = vec![];
    for (name, bundle, expected) in [
        ("swap", fixture(), swap),
        ("projection", projection_bundle, projection),
    ] {
        let bundle_path = directory.join(format!("{name}.json"));
        let component_path = directory.join(format!("{name}.wasm"));
        fs::write(&bundle_path, bundle.to_string()).unwrap();
        let child = Command::new("python3")
            .arg(root().join("scripts/proofs/build.py"))
            .arg("--bundle")
            .arg(bundle_path)
            .arg("--output")
            .arg(&component_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        children.push((component_path, expected, child));
    }
    // Both builds are already running. Drain both pipes while waiting so a
    // child cannot fill stderr while the other child waits for the builder.
    let waiting: Vec<_> = children
        .into_iter()
        .map(|(path, expected, child)| {
            thread::spawn(move || (path, expected, child.wait_with_output().unwrap()))
        })
        .collect();
    let results: Vec<_> = waiting.into_iter().map(|job| job.join().unwrap()).collect();
    for (path, expected, output) in results {
        assert!(
            output.status.success(),
            "{}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = fs::read(path).unwrap();
        let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
        let actual = run_component(&mut fresh, &bytes, "", Some(&expected.judgment)).unwrap();
        assert_eq!(actual, expected);
    }
    fs::remove_dir_all(directory).unwrap();
}
