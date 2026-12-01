use std::collections::BTreeMap;

use covalence_lib_dasl::Value;
use covalence_lib_term::canonicalize;

fn object(tag: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let mut result = BTreeMap::from([("$type".into(), Value::String(tag.into()))]);
    result.extend(fields.into_iter().map(|(key, value)| (key.into(), value)));
    Value::Map(result)
}

fn var(name: &str, ty: &str) -> Value {
    object(
        "vc.cov.tm#var",
        [("name", Value::String(name.into())), ("ty", object(ty, []))],
    )
}

fn bind(tag: &str, var: Value, body: Value) -> Value {
    object(tag, [("var", var), ("body", body)])
}

#[test]
fn free_names_are_reserved_and_shadowing_uses_nearest_typed_binder() {
    let x = var("x", "vc.cov.ty#bool");
    let y = var("y", "vc.cov.ty#bool");
    let free = var("_b0", "vc.cov.ty#bool");
    let term = bind(
        "vc.cov.tm#lambda",
        x.clone(),
        object(
            "vc.cov.tm#all",
            [("args", Value::List(vec![x, free.clone()]))],
        ),
    );
    let renamed = bind(
        "vc.cov.tm#lambda",
        y.clone(),
        object("vc.cov.tm#all", [("args", Value::List(vec![y, free]))]),
    );
    let canonical = canonicalize(&term);
    assert_eq!(canonical, canonicalize(&renamed));
    let Value::Map(fields) = &canonical else {
        panic!()
    };
    assert_eq!(fields["var"], var("_b0'", "vc.cov.ty#bool"));
    assert_eq!(canonicalize(&canonical), canonical);

    let outer = var("same", "vc.cov.ty#bool");
    let inner = var("same", "vc.cov.ty#nat");
    let nested = bind(
        "vc.cov.tm#lambda",
        outer.clone(),
        bind("vc.cov.tm#lambda", inner, outer),
    );
    let expected = bind(
        "vc.cov.tm#lambda",
        var("_b0", "vc.cov.ty#bool"),
        bind(
            "vc.cov.tm#lambda",
            var("_b1", "vc.cov.ty#nat"),
            var("_b0", "vc.cov.ty#bool"),
        ),
    );
    assert_eq!(canonicalize(&nested), expected);
}

#[test]
fn malformed_records_remain_rejectable() {
    let mut malformed = var("x", "vc.cov.ty#bool");
    let Value::Map(fields) = &mut malformed else {
        panic!()
    };
    fields.insert("unexpected".into(), Value::Bool(true));
    let term = bind("vc.cov.tm#lambda", malformed, Value::Bool(true));
    assert_eq!(canonicalize(&term), term);
}

#[test]
fn display_metadata_does_not_change_binding_or_canonical_identity() {
    let x = var("x", "vc.cov.ty#bool");
    let term = bind("vc.cov.tm#lambda", x.clone(), x.clone());
    let mut labelled_binder = x.clone();
    let Value::Map(fields) = &mut labelled_binder else {
        panic!()
    };
    fields.insert("meta".into(), Value::String("preferred display x".into()));
    let Value::Map(ty) = fields.get_mut("ty").unwrap() else {
        panic!()
    };
    ty.insert("meta".into(), Value::String("type tooltip".into()));
    let mut labelled = bind("vc.cov.tm#lambda", labelled_binder, x);
    let Value::Map(fields) = &mut labelled else {
        panic!()
    };
    fields.insert("meta".into(), Value::String("lambda tooltip".into()));
    assert_eq!(canonicalize(&labelled), canonicalize(&term));
}
