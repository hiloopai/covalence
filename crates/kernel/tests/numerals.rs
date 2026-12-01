mod support;

use covalence_kernel::{Cid, Error, Nat, Thm, Tm, TmKind, Ty, Value, Var};
use covalence_math_nat::{NatDefinitions, literal};
use std::collections::BTreeMap;

fn value(json: &str) -> Value {
    Value::from_json(json).unwrap()
}
fn object<const N: usize>(tag: &str, fields: [(&str, Value); N]) -> Value {
    let mut fields_map = BTreeMap::from([("$type".into(), Value::String(tag.into()))]);
    fields_map.extend(fields.into_iter().map(|(key, value)| (key.into(), value)));
    Value::Map(fields_map)
}
fn link(cid: Cid) -> Value {
    Value::Link(cid.cast().unwrap())
}
fn library(kernel: &mut support::Session) -> NatDefinitions {
    NatDefinitions::install(|body| kernel.define_json(body).map(|cid| cid.to_string())).unwrap()
}
fn reduce(term: Value, lhs: &Tm) -> Value {
    object(
        "vc.cov.proof#natReduce",
        [("term", term), ("lhs", lhs.value())],
    )
}
fn result(kernel: &support::Session, judgment: &Value) -> Tm {
    let Value::Map(fields) = judgment else {
        panic!()
    };
    let equation = kernel.term(&fields["rhs"]).unwrap();
    let TmKind::Eq(args) = equation.kind() else {
        panic!()
    };
    args[1].clone()
}

#[test]
fn closed_arithmetic_definitions_compute_exactly_and_replay_fresh() {
    let mut kernel = support::session();
    let definitions = library(&mut kernel);
    let lhs = Tm::eq(vec![Tm::nat(1u8), Tm::nat(2u8)]).unwrap();
    for (operator, a, b, expected) in [
        ("add", 3u8, 4u8, 7u8),
        ("mul", 3, 4, 12),
        ("pow", 3, 4, 81),
        ("pow", 0, 0, 1),
    ] {
        let a = literal(&Nat::from(a));
        let b = literal(&Nat::from(b));
        let json = match operator {
            "add" => definitions.add(&a, &b),
            "mul" => definitions.mul(&a, &b),
            _ => definitions.pow(&a, &b),
        };
        let receipt = kernel
            .submit(reduce(value(&json.to_string()), &lhs))
            .unwrap();
        assert_eq!(result(&kernel, &receipt.judgment), Tm::nat(expected));
        let Value::Map(fields) = &receipt.judgment else {
            panic!()
        };
        assert_eq!(&fields["lhs"], &lhs.value());
        let mut fresh = support::session();
        for (cid, bytes) in kernel.blocks() {
            fresh.insert_block(cid, bytes).unwrap();
        }
        assert_eq!(fresh.replay(&receipt.proof).unwrap(), receipt);
    }
}

#[test]
fn arbitrary_precision_literals_and_linear_recursors_have_no_i64_boundary() {
    let mut kernel = support::session();
    let definitions = library(&mut kernel);
    let huge = Nat::from(2u8).pow(256);
    let sum = definitions.add(&literal(&huge), &literal(&huge));
    let receipt = kernel
        .submit(reduce(value(&sum.to_string()), &Tm::truth()))
        .unwrap();
    assert_eq!(result(&kernel, &receipt.judgment), Tm::nat(&huge + &huge));
    let product = definitions.mul(&literal(&huge), &literal(&Nat::from(3u8)));
    let receipt = kernel
        .submit(reduce(value(&product.to_string()), &Tm::truth()))
        .unwrap();
    assert_eq!(
        result(&kernel, &receipt.judgment),
        Tm::nat(&huge * &Nat::from(3u8))
    );
    for malformed in [
        r#"{"$type":"vc.cov.tm#natLit","value":-1}"#,
        r#"{"$type":"vc.cov.tm#natLit","value":3}"#,
        r#"{"$type":"vc.cov.tm#natLit","value":{"$bytes":"AA"}}"#,
    ] {
        assert!(kernel.term(&value(malformed)).is_err());
    }
}

#[test]
fn definitions_are_closed_typed_and_not_arithmetic_names_or_caller_answers() {
    let mut kernel = support::session();
    assert!(
        kernel
            .define(Tm::variable("x", Ty::nat()).unwrap().value())
            .is_err()
    );
    let declaration = kernel
        .intern(object(
            "vc.cov.def#decl",
            [
                ("name", Value::String("add".into())),
                ("params", Value::Integer(0)),
                (
                    "ty",
                    Ty::function(Ty::nat(), Ty::function(Ty::nat(), Ty::nat())).value(),
                ),
            ],
        ))
        .unwrap();
    let opaque = Tm::constant(kernel.cas().as_ref(), declaration).unwrap();
    let application = Tm::app(Tm::app(opaque, Tm::nat(2u8)).unwrap(), Tm::nat(3u8)).unwrap();
    assert!(
        kernel
            .submit(reduce(application.value(), &Tm::truth()))
            .is_err()
    );
    let definitions = library(&mut kernel);
    let term = value(
        &definitions
            .add(&literal(&Nat::from(2u8)), &literal(&Nat::from(3u8)))
            .to_string(),
    );
    let Value::Map(mut forged) = reduce(term, &Tm::truth()) else {
        panic!()
    };
    forged.insert("result".into(), Tm::nat(99u8).value());
    assert!(kernel.submit(Value::Map(forged)).is_err());
    assert!(
        kernel
            .term(&value(r#"{"$type":"vc.cov.tm#natOp","op":"add"}"#))
            .is_err()
    );
}

#[test]
fn definition_and_beta_certificates_keep_context_and_unfold_only_checked_bodies() {
    let mut kernel = support::session();
    let x = Var::new("x", Ty::nat()).unwrap();
    let body = Tm::lambda(x.clone(), x.term());
    let cid = kernel.define(body.value()).unwrap();
    let constant = Tm::constant(kernel.cas().as_ref(), cid).unwrap();
    let context = Tm::bool(false);
    let delta = kernel
        .submit(object(
            "vc.cov.proof#defElim",
            [("term", constant.value()), ("lhs", context.value())],
        ))
        .unwrap();
    assert_eq!(result(&kernel, &delta.judgment), body.clone());
    let application = Tm::app(body.clone(), Tm::nat(4u8)).unwrap();
    let beta = kernel
        .submit(object(
            "vc.cov.proof#betaReduce",
            [("term", application.value()), ("lhs", context.value())],
        ))
        .unwrap();
    assert_eq!(result(&kernel, &beta.judgment), Tm::nat(4u8));
    let rec_index = Var::new("i", Ty::nat()).unwrap();
    let rec_acc = Var::new("r", Ty::nat()).unwrap();
    let step = Tm::lambda(
        rec_index,
        Tm::lambda(rec_acc.clone(), Tm::succ(rec_acc.term()).unwrap()),
    );
    let rec = Tm::natrec(Tm::nat(4u8), step, Tm::nat(2u8)).unwrap();
    let rec_step = kernel
        .submit(object(
            "vc.cov.proof#natrecReduce",
            [("term", rec.value()), ("lhs", context.value())],
        ))
        .unwrap();
    assert!(matches!(
        result(&kernel, &rec_step.judgment).kind(),
        TmKind::App(_, _)
    ));
    let validated = kernel.term(&constant.value()).unwrap();
    drop(kernel);
    assert_eq!(
        Thm::delta(&validated, None).unwrap().seq().rhs,
        Tm::eq(vec![validated, body]).unwrap()
    );
}

#[test]
fn missing_definitions_and_execution_limits_fail_while_type_names_remain_opaque() {
    let mut kernel = support::session();
    let definitions = library(&mut kernel);
    let power = definitions.pow(
        &literal(&Nat::from(2u8)),
        &literal(&Nat::from(1_048_576u32)),
    );
    assert!(matches!(
        kernel.submit(reduce(value(&power.to_string()), &Tm::truth())),
        Err(Error::Limit)
    ));
    let type_id = kernel
        .intern(object(
            "vc.cov.def#type",
            [("name", Value::String("Opaque".into()))],
        ))
        .unwrap();
    let nominal = Ty::nominal(kernel.cas().as_ref(), type_id).unwrap();
    assert_ne!(nominal, Ty::nat());
    let not_type = kernel.intern(Tm::nat(3u8).value()).unwrap();
    assert_eq!(
        Ty::nominal(kernel.cas().as_ref(), not_type).unwrap(),
        Ty::constant(not_type).unwrap()
    );
    let sum = definitions.add(&literal(&Nat::from(2u8)), &literal(&Nat::from(3u8)));
    let receipt = kernel
        .submit(reduce(value(&sum.to_string()), &Tm::truth()))
        .unwrap();
    let Value::Map(add) = value(&definitions.add_symbol.to_string()) else {
        panic!()
    };
    let Value::Link(definition) = add["def"].clone() else {
        panic!()
    };
    let definition: Cid = definition.into();
    let mut fresh = support::session();
    for (cid, bytes) in kernel.blocks().filter(|(cid, _)| *cid != definition) {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert!(matches!(
        fresh.replay(&receipt.proof),
        Err(Error::Missing { .. })
    ));
    // Receipts are reporting data and cannot be submitted as certificates.
    let claim = kernel.intern(receipt.judgment).unwrap();
    assert!(kernel.theorem(&claim).is_err());
    let _ = link(type_id);
}
