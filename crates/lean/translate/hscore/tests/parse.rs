//! The input format: the test corpus parses and has the shape the Lean examples assume.

use covalence_lean_translate_hscore::ast::{AltCon, Expr, Module, Recursion};

fn load(name: &str) -> Module {
    let path = format!("{}/tests/inputs/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).expect("read input");
    Module::from_json(&text).expect("parse input")
}

#[test]
fn prelude_parses() {
    let m = load("prelude.json");
    let names: Vec<&str> = m.binds.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["map", "foldr", "length", "append"]);
    // Heap addresses as in `Examples/Prelude.lean`: map 0, foldr 1, length 2, append 3.
    assert_eq!(m.address_of(10), Some(0));
    assert_eq!(m.address_of(16), Some(3));
    let arities: Vec<usize> = m.binds.iter().map(|b| b.expr.params().0.len()).collect();
    assert_eq!(arities, [2, 3, 1, 2]);
    assert_eq!(m.binds[0].recursion, Recursion::Structural { arg: 1 });
}

#[test]
fn tree_parses() {
    let m = load("tree.json");
    assert_eq!(m.data.len(), 1);
    assert_eq!(
        m.data[0].cons.iter().map(|c| c.con).collect::<Vec<_>>(),
        [2, 3]
    );
    let (params, body) = m.binds[0].expr.params();
    assert_eq!(params, [90]);
    let Expr::Case { alts, .. } = body else {
        panic!("expected case")
    };
    assert_eq!(alts[1].con, AltCon::Data(3));
    assert_eq!(alts[1].vars, [92, 93, 94]);
}

#[test]
fn wrong_format_is_rejected() {
    let text = r#"{"format":"other","module":"M","namespace":"N","binds":[]}"#;
    assert!(Module::from_json(text).is_err());
}

#[test]
fn roundtrip() {
    let m = load("prelude.json");
    let again = Module::from_json(&serde_json::to_string(&m).unwrap()).unwrap();
    assert_eq!(m, again);
}
