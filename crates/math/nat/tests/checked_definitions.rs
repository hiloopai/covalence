use covalence_cas_memory::MemoryCas;
use covalence_math_nat::{Nat, NatDefinitions, literal, variable};
use covalence_tcb_kernel::{Definition, Tm, TmKind, Ty, Value, define};

fn install(cas: &MemoryCas) -> (NatDefinitions, Vec<Definition>) {
    let mut checked = Vec::new();
    let standard = NatDefinitions::install(|body| {
        let value = Value::from_json(body)?;
        let term = Tm::decode(cas, &value)?;
        let definition = define(cas, &term)?;
        let cid = definition.cid.to_string();
        checked.push(definition);
        Ok::<_, covalence_tcb_kernel::Error>(cid)
    })
    .unwrap();
    (standard, checked)
}

fn decode(cas: &MemoryCas, value: &serde_json::Value) -> Tm {
    Tm::decode(cas, &Value::from_json(&value.to_string()).unwrap()).unwrap()
}

fn assert_reduces(cas: &MemoryCas, expression: &serde_json::Value, expected: Nat) {
    let term = decode(cas, expression);
    let theorem = covalence_tcb_kernel::Thm::nat_reduce(&term, None).unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    let TmKind::Eq(args) = theorem.seq().rhs.kind() else {
        panic!("reduction did not prove an equality");
    };
    assert_eq!(args.first(), Some(&term));
    assert_eq!(args.last(), Some(&Tm::nat(expected)));
}

#[test]
fn all_standard_bodies_are_closed_checked_definitions() {
    let cas = MemoryCas::default();
    let (standard, checked) = install(&cas);
    assert_eq!(checked.len(), 3);
    let expected_type = Ty::function(Ty::nat(), Ty::function(Ty::nat(), Ty::nat()));
    for (definition, symbol) in checked.iter().zip([
        &standard.add_symbol,
        &standard.mul_symbol,
        &standard.pow_symbol,
    ]) {
        assert!(definition.constant.free_vars().is_empty());
        assert_eq!(definition.constant.ty(), &expected_type);
        assert_eq!(decode(&cas, symbol), definition.constant);
        assert_eq!(definition.equation.seq().lhs, Tm::truth());
    }
}

#[test]
fn generic_reduction_checks_small_and_arbitrary_precision_arithmetic() {
    let cas = MemoryCas::default();
    let (standard, _) = install(&cas);
    let two = Nat::from(2_u8);
    let three = Nat::from(3_u8);
    assert_reduces(
        &cas,
        &standard.add(&literal(&two), &literal(&three)),
        Nat::from(5_u8),
    );
    assert_reduces(
        &cas,
        &standard.mul(&literal(&two), &literal(&three)),
        Nat::from(6_u8),
    );
    assert_reduces(
        &cas,
        &standard.pow(&literal(&two), &literal(&three)),
        Nat::from(8_u8),
    );
    assert_reduces(
        &cas,
        &standard.pow(&literal(&Nat::ZERO), &literal(&Nat::ZERO)),
        Nat::from(1_u8),
    );

    let large = two.pow(256);
    assert_reduces(
        &cas,
        &standard.add(&literal(&large), &literal(&large)),
        &large + &large,
    );
    assert_reduces(
        &cas,
        &standard.mul(&literal(&large), &literal(&three)),
        &large * &three,
    );
    assert_reduces(
        &cas,
        &standard.pow(&literal(&two), &literal(&Nat::from(256_u16))),
        large,
    );
}

#[test]
fn public_json_and_operator_names_do_not_bypass_kernel_checks() {
    let cas = MemoryCas::default();
    let (mut standard, _) = install(&cas);
    let two = literal(&Nat::from(2_u8));
    let three = literal(&Nat::from(3_u8));

    // Relabeling the caller's "add" field with the multiplication definition
    // computes multiplication: the name supplies no arithmetic authority.
    standard.add_symbol = standard.mul_symbol.clone();
    assert_reduces(&cas, &standard.add(&two, &three), Nat::from(6_u8));

    let mut bad = standard.mul(&two, &three);
    bad["ty"] = serde_json::json!({"$type": "vc.cov.ty#bool"});
    assert!(Tm::decode(&cas, &Value::from_json(&bad.to_string()).unwrap()).is_err());

    let open_body = decode(&cas, &variable("free"));
    assert!(define(&cas, &open_body).is_err());
}

#[test]
fn callback_failure_stops_before_later_definitions() {
    let mut calls = 0;
    let result = NatDefinitions::install(|_| {
        calls += 1;
        Err::<String, _>("storage unavailable")
    });
    assert_eq!(calls, 1);
    assert!(matches!(
        result,
        Err(covalence_math_nat::InstallError::Source(
            "storage unavailable"
        ))
    ));
}
