use covalence_lean_emit::{Error, Lean, Limits, string_literal};
use covalence_proof_ir::{Backend, Declaration, DeclarationKind, Module, Name, Parameter, Term};
fn name(parts: &[&str]) -> Name {
    Name::new(parts.iter().copied()).unwrap()
}
fn example() -> Module {
    let mut m = Module::new(name(&["Example"]));
    m.declarations.push(Declaration {
        kind: DeclarationKind::Definition,
        name: name(&["end"]),
        parameters: vec![Parameter {
            name: "x.y".into(),
            ty: Term::Global(name(&["String"])),
        }],
        ty: Term::Global(name(&["String"])),
        value: Term::Local("x.y".into()),
    });
    m.declarations.push(Declaration {
        kind: DeclarationKind::Definition,
        name: name(&["text"]),
        parameters: vec![],
        ty: Term::Global(name(&["String"])),
        value: Term::String("\0\u{85}\"\\\nρ".into()),
    });
    m
}
#[test]
fn escaping_keeps_values_separate_from_syntax() {
    let output = Lean::default().emit(&example()).unwrap();
    assert!(output.contains("def «end» («x.y» : String)"));
    assert!(output.contains("\\u0000\\u0085\\\"\\\\\\nρ"));
    assert!(!output.contains("\\u{"));
    let mut m = example();
    m.declarations[0].name = name(&["injected\nend"]);
    assert!(matches!(
        Lean::default().emit(&m),
        Err(Error::Identifier { .. })
    ));
    assert_eq!(
        Lean::default()
            .term(&Term::Global(name(&["sorry"])))
            .unwrap(),
        "«sorry»"
    );
    assert_eq!(string_literal("a\t\rb"), "\"a\\t\\rb\"");
}
#[test]
fn output_and_traversal_limits_fail_without_returning_partial_source() {
    for limits in [
        Limits {
            bytes: 1,
            ..Default::default()
        },
        Limits {
            nodes: 0,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            Lean {
                limits,
                ..Default::default()
            }
            .emit(&example()),
            Err(Error::Limit { .. })
        ));
    }
    let term = Term::apply(Term::Global(name(&["f"])), [Term::String("data".into())]);
    assert!(matches!(
        Lean {
            limits: Limits {
                depth: 0,
                ..Default::default()
            },
            ..Default::default()
        }
        .term(&term),
        Err(Error::Limit { budget: "depth" })
    ));
}
#[test]
#[ignore = "requires LEAN_BIN pointing to a Lean 4 executable"]
fn emitted_source_elaborates_and_strings_retain_their_values() {
    let lean = std::env::var_os("LEAN_BIN").expect("set LEAN_BIN");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Generated.lean");
    let mut source = Lean::default().emit(&example()).unwrap()
        + "example : text = \"\\x00\\x85\\\"\\\\\\nρ\" := rfl\nexample : «end» \"test\" = \"test\" := rfl\n";
    let reference = Lean::default()
        .term(&Term::Global(name(&["sorry"])))
        .unwrap();
    source.push_str(&format!(
        "set_option warningAsError true\ndef «sorry» : Nat := 3\nexample : {reference} = 3 := rfl\n"
    ));
    std::fs::write(&path, source).unwrap();
    let output = std::process::Command::new(lean).arg(path).output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_same_module_can_be_consumed_without_lean_source_generation() {
    struct Inventory;
    impl Backend for Inventory {
        type Output = Vec<(Name, DeclarationKind)>;
        type Error = std::convert::Infallible;
        fn emit(&self, module: &Module) -> Result<Self::Output, Self::Error> {
            Ok(module
                .declarations
                .iter()
                .map(|d| (d.name.clone(), d.kind))
                .collect())
        }
    }
    let module = example();
    let inventory = Inventory.emit(&module).unwrap();
    assert_eq!(inventory.len(), 2);
    assert_eq!(inventory[0].0.parts(), &["end"]);
    assert!(Lean::default().emit(&module).unwrap().contains("def «end»"));
}
