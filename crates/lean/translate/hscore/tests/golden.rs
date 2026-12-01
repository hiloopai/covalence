//! Golden tests: `--deep` output equals the checked-in Lean examples, which the prodigy
//! build compiles (their realization theorems are the per-program correctness proofs).
//! Ignored until the emitters are implemented (skeleton, #2451).

use covalence_lean_translate_hscore::ast::Module;
use covalence_lean_translate_hscore::emit::{self, EmitOptions};
use covalence_lean_translate_hscore::profile::{self, CheckOptions};

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn golden(input: &str, lean: &str) {
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/inputs")
            .join(input),
    )
    .unwrap();
    let m = Module::from_json(&text).unwrap();
    assert!(profile::check(&m, CheckOptions::default()).is_empty());
    let out = emit::module(&m, EmitOptions { deep: true });
    let expected = std::fs::read_to_string(
        repo_root()
            .join("Silmaril/Haskell/Core/ToLean/Examples")
            .join(lean),
    )
    .unwrap();
    assert_eq!(out, expected);
}

#[test]
#[ignore = "skeleton: emitter not implemented (#2451)"]
fn prelude_golden() {
    golden("prelude.json", "Prelude.lean");
}

#[test]
#[ignore = "skeleton: emitter not implemented (#2451)"]
fn tree_golden() {
    golden("tree.json", "Tree.lean");
}

#[test]
#[ignore = "skeleton: profile checker not implemented (#2451)"]
fn black_hole_rejected() {
    // `letrec x = x in x` as a top-level `Int#` binding: unguarded recursion.
    let text = r#"{"format":"silmaril-hscore/0","module":"M","namespace":"N",
      "binds":[{"name":"loop","id":60,"type":"int#","recursion":"none",
        "expr":{"letrec":{"binds":[{"x":61,"rhs":{"var":61}}],"body":{"var":61}}}}]}"#;
    let m = Module::from_json(text).unwrap();
    assert!(!profile::check(&m, CheckOptions::default()).is_empty());
}
