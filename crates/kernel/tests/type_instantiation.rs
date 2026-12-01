mod support;

use covalence_kernel::{Tm, Ty, Value, Var};

fn instance(premise: covalence_kernel::Cid, ty: &Ty) -> Value {
    Value::from_json(&format!(
        r#"{{"$type":"vc.cov.proof#typeInst","premise":{{"$link":"{premise}"}},"types":{{"A":{}}}}}"#,
        ty.value().to_json().unwrap()
    ))
    .unwrap()
}

#[test]
fn hidden_definition_types_are_rejected_before_theorem_or_instance_replay() {
    let mut source = support::session();
    let body = Tm::forall(
        Var::new("x", Ty::variable("A").unwrap()).unwrap(),
        Tm::bool(true),
    )
    .unwrap();
    assert!(source.define(body.value()).is_err());
    // Storing canonical definition data does not supply the conservative
    // definition side condition, whether loaded directly or through a wrapper.
    let direct = source
        .intern(
            Value::from_json(&format!(
                r#"{{"$type":"vc.cov.def#term","body":{}}}"#,
                body.value().to_json().unwrap()
            ))
            .unwrap(),
        )
        .unwrap();
    let constant = |definition| {
        Value::from_json(&format!(
            r#"{{"$type":"vc.cov.tm#const","def":{{"$link":"{definition}"}},"tys":[],"ty":{{"$type":"vc.cov.ty#bool"}}}}"#
        ))
        .unwrap()
    };
    let indirect = source
        .intern(
            Value::from_json(&format!(
                r#"{{"$type":"vc.cov.def#term","body":{}}}"#,
                constant(direct).to_json().unwrap()
            ))
            .unwrap(),
        )
        .unwrap();
    for definition in [direct, indirect] {
        let syntax = constant(definition);
        assert!(source.term(&syntax).is_err());
        let delta = source
            .intern(
                Value::from_json(&format!(
                    r#"{{"$type":"vc.cov.proof#defElim","term":{}}}"#,
                    syntax.to_json().unwrap()
                ))
                .unwrap(),
            )
            .unwrap();
        let instantiated = source.intern(instance(delta, &Ty::nat())).unwrap();
        let mut fresh = support::session();
        for (cid, bytes) in source.blocks() {
            fresh.insert_block(cid, bytes).unwrap();
        }
        assert!(fresh.replay(&delta).is_err());
        assert!(fresh.replay(&instantiated).is_err());
        assert_eq!(fresh.checked_len(), 0);
    }
}

#[test]
fn schematic_identity_definitions_remain_checked_but_require_schemes_to_change_types() {
    let mut source = support::session();
    let a = Ty::variable("A").unwrap();
    let x = Var::new("x", a.clone()).unwrap();
    let body = Tm::lambda(x.clone(), x.term());
    let definition = source.define(body.value()).unwrap();
    let constant = Tm::constant(source.cas().as_ref(), definition).unwrap();
    let delta = source
        .submit(
            Value::from_json(&format!(
                r#"{{"$type":"vc.cov.proof#defElim","term":{}}}"#,
                constant.value().to_json().unwrap()
            ))
            .unwrap(),
        )
        .unwrap();
    let same = source.submit(instance(delta.proof, &a)).unwrap();
    assert_eq!(same.judgment, delta.judgment);
    assert!(source.submit(instance(delta.proof, &Ty::nat())).is_err());
    let mut fresh = support::session();
    for (cid, bytes) in source.blocks() {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert_eq!(fresh.replay(&same.proof).unwrap(), same);
}
