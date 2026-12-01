use super::*;
fn parse(s: &str, cn: bool, contract: bool) -> std::result::Result<Contract, String> {
    crate::parse::parse_impl(s, cn, contract)
}
fn term(e: &Expr) -> String {
    covalence_lean_emit::Lean {
        inferred_constructors: true,
        ..Default::default()
    }
    .term(&lower_expr(e))
    .unwrap()
}
fn formula(f: &Formula) -> String {
    covalence_lean_emit::Lean {
        inferred_constructors: true,
        ..Default::default()
    }
    .term(&lower_formula(f))
    .unwrap()
}

#[test]
fn precedence() {
    let c = parse("x + 2 * y <= 10 && !(z == 3)", true, false).unwrap();
    assert_eq!(
        formula(&c.post[0]),
        "(.and (.le (.add (.var \"x\") (.mul (.literal 2) (.var \"y\"))) (.literal 10)) (.not (.eq (.var \"z\") (.literal 3))))"
    );
}
#[test]
fn grouped_arithmetic_and_logic() {
    assert!(parse("((x + 1) < y || x == 0) && y >= -5", true, false).is_ok());
}
#[test]
fn acsl_contract() {
    let c = parse(
        r"/*@ requires x >= 0; requires y > 0; ensures x + y > x; */",
        false,
        true,
    )
    .unwrap();
    assert_eq!(c.pre.len(), 2);
    assert_eq!(c.post.len(), 1);
}
#[test]
fn cn_contract() {
    assert!(parse("/*@ requires x >= 0; ensures x == x; @*/", true, true).is_ok());
}
#[test]
fn cn_return_is_an_explicit_environment_key() {
    let c = parse("ensures return == x + 1;", true, true).unwrap();
    assert_eq!(
        formula(&c.post[0]),
        "(.eq (.var \"return\") (.add (.var \"x\") (.literal 1)))"
    );
    // Elaboration gives this spelling no special machine typing or state
    // access: a client must map the key to an observed return value.
    assert_ne!(
        parse("return == x", true, false).unwrap(),
        parse("result == x", true, false).unwrap()
    );
}
#[test]
fn acsl_result_is_reserved_post_state_key() {
    let c = parse(r"ensures \result == x + 1;", false, true).unwrap();
    assert_eq!(
        formula(&c.post[0]),
        "(.eq (.var \"$result\") (.add (.var \"x\") (.literal 1)))"
    );
    assert!(parse(r"\result > 0", false, false).is_ok());
    assert_ne!(
        parse(r"\result == x", false, false).unwrap(),
        parse("result == x", false, false).unwrap()
    );
    for source in [
        r"requires \result == 0;",
        r"requires !(\result == 0); ensures x == 1;",
        r"ensures x == 1; requires \result == 0;",
    ] {
        assert!(parse(source, false, true).is_err(), "accepted {source}");
    }
    for contract in [false, true] {
        let source = if contract {
            r"ensures \result == x;"
        } else {
            r"\result == x"
        };
        assert!(parse(source, true, contract).is_err());
    }
    for source in [r"\result() == 0", r"\result_extra == 0", "$result == 0"] {
        assert!(parse(source, false, false).is_err(), "accepted {source}");
    }
}
#[test]
fn rejects_ambiguous_leading_zero_literals() {
    for source in ["x == 00042", "x == 000", "x == 010"] {
        assert!(parse(source, false, false).is_err());
        assert!(parse(source, true, false).is_err());
    }
    assert!(parse("x == 0", true, false).is_ok());
}
#[test]
fn booleans_and_implication() {
    assert!(parse(r"\true ==> (x == 1 ==> \false)", false, false).is_ok());
    assert!(parse("true || false", true, false).is_ok());
    assert!(parse("true ==> false", true, false).is_err());
}
#[test]
fn negation_requires_unambiguous_boolean_operand() {
    for source in ["!x == 0", "!x < y", "!(x) == 0", "!true == false"] {
        assert!(parse(source, true, false).is_err(), "accepted {source}");
    }
    for source in ["!(x == 0)", "!true", "!!false", "!(x == 0 || y == 1)"] {
        assert!(parse(source, true, false).is_ok(), "rejected {source}");
    }
}
#[test]
fn rejects_every_unsupported_obligation() {
    for s in [
        "requires x == 1; assigns x;",
        "requires x == 1; ensures take v = Owned<int>(p);",
        r"ensures \old(x) == x;",
        "ensures *p == 1;",
        "behavior foo: ensures x == 1;",
        "requires x == 1; garbage",
    ] {
        assert!(parse(s, false, true).is_err(), "accepted {s}");
    }
}
#[test]
fn rejects_lossy_terms_and_injection() {
    for s in [
        "x / 2 == 1",
        "x % 2 == 1",
        "x == 0; x == 1",
        "x == 1 trailing",
        "x == 1 /* ignored */",
        "f(x) == 1",
        "x == 0x10",
        "x == 1u",
        "x == 1.0",
        "x == 1\nend Injected",
        "\"x\" == 1",
        "x == 1 ∧ x == 2",
        "",
        "x",
        "x < y < z",
    ] {
        assert!(parse(s, true, false).is_err(), "accepted {s}");
    }
}
#[test]
fn integer_literals_have_no_machine_bound() {
    assert!(parse("x == 9999999999999999999999999999999999999999", true, false).is_ok());
}
#[test]
fn annotation_must_consume_everything() {
    assert!(parse("/*@ x == 1 */ int x;", false, false).is_err());
    assert!(parse("/*@ x == 1", false, false).is_err());
    assert!(parse("", false, true).is_err());
}
#[test]
fn identifier_strings_are_safe() {
    assert_eq!(
        term(&Expr::Var("end_namespace_123".into())),
        "(.var \"end_namespace_123\")"
    );
    assert!(parse("x\\\" == 1", true, false).is_err());
}
