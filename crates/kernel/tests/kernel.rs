mod support;

use std::collections::BTreeMap;

use covalence_kernel::{Cid, Error, KernelSession, Receipt, Value};

fn object<const N: usize>(tag: &str, fields: [(&str, Value); N]) -> Value {
    let mut map = BTreeMap::from([("$type".into(), Value::String(tag.into()))]);
    map.extend(fields.into_iter().map(|(key, value)| (key.into(), value)));
    Value::Map(map)
}

fn link(cid: Cid) -> Value {
    Value::Link(cid.cast().unwrap())
}

fn bool_type() -> Value {
    object("vc.cov.ty#bool", [])
}

fn nat_type() -> Value {
    object("vc.cov.ty#nat", [])
}

fn fun(dom: Value, cod: Value) -> Value {
    object("vc.cov.ty#fun", [("dom", dom), ("cod", cod)])
}

fn constant(kernel: &mut KernelSession, name: &str, ty: Value) -> Value {
    let declaration = kernel
        .intern(object(
            "vc.cov.def#decl",
            [
                ("name", Value::String(name.into())),
                ("params", Value::Integer(0)),
                ("ty", ty.clone()),
            ],
        ))
        .unwrap();
    object(
        "vc.cov.tm#const",
        [
            ("def", link(declaration)),
            ("tys", Value::List(vec![])),
            ("ty", ty),
        ],
    )
}

fn all(args: Vec<Value>) -> Value {
    object("vc.cov.tm#all", [("args", Value::List(args))])
}

fn eq(lhs: Value, rhs: Value) -> Value {
    object("vc.cov.tm#eq", [("args", Value::List(vec![lhs, rhs]))])
}

fn app(function: Value, argument: Value, ty: Value) -> Value {
    object(
        "vc.cov.tm#app",
        [("fn", function), ("arg", argument), ("ty", ty)],
    )
}

fn id(kernel: &mut KernelSession, term: Value) -> Receipt {
    kernel
        .submit(object("vc.cov.proof#id", [("term", term)]))
        .unwrap()
}

fn project(kernel: &mut KernelSession, premise: Cid, index: i64) -> Receipt {
    kernel
        .submit(object(
            "vc.cov.proof#allElim",
            [("premise", link(premise)), ("index", Value::Integer(index))],
        ))
        .unwrap()
}

fn judgment(lhs: Value, rhs: Value) -> Value {
    object("vc.cov.judgment", [("lhs", lhs), ("rhs", rhs)])
}

#[test]
fn conjunction_component_fixture_replays_in_a_fresh_session() {
    let mut kernel = support::session();
    let p = constant(&mut kernel, "p", bool_type());
    let q = constant(&mut kernel, "q", bool_type());
    let lhs = all(vec![p.clone(), q.clone()]);
    let identity = id(&mut kernel, lhs.clone());
    let q_proof = project(&mut kernel, identity.proof, 1);
    let p_proof = project(&mut kernel, identity.proof, 0);
    let swapped = kernel
        .submit(object(
            "vc.cov.proof#allIntro",
            [(
                "premises",
                Value::List(vec![link(q_proof.proof), link(p_proof.proof)]),
            )],
        ))
        .unwrap();
    assert_eq!(swapped.judgment, judgment(lhs, all(vec![q, p])));
    assert_eq!(
        swapped.proof.to_string(),
        "bafyr4ifcwqcbuzticjeh2ytymsjqqn56qsmqch2pnsfhlpaljslo5m4y2y"
    );
    assert_eq!(
        swapped.judgment.cid().unwrap().to_string(),
        "bafyr4ifro3eeix434erbdvm7qtuynyr2g676xhf4mqgcq7ksnyjus3n6ja"
    );
    let mut fresh = support::session();
    for (cid, bytes) in kernel.blocks() {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert_eq!(fresh.replay(&swapped.proof).unwrap(), swapped);

    let mut missing = support::session();
    for (cid, bytes) in kernel.blocks().filter(|(cid, _)| *cid != identity.proof) {
        missing.insert_block(cid, bytes).unwrap();
    }
    assert!(matches!(
        missing.replay(&swapped.proof),
        Err(Error::Missing { .. })
    ));
}

#[test]
fn stored_claims_and_malformed_proofs_never_issue_receipts() {
    let mut kernel = support::session();
    let p = constant(&mut kernel, "p", bool_type());
    let n = constant(&mut kernel, "n", nat_type());
    let identity = id(&mut kernel, all(vec![p.clone()]));
    let claim = kernel.intern(judgment(all(vec![]), p.clone())).unwrap();
    assert!(kernel.replay(&claim).is_err());
    assert!(
        kernel
            .submit(object("vc.cov.proof#id", [("term", n)]))
            .is_err()
    );
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#allElim",
                [
                    ("premise", link(identity.proof)),
                    ("index", Value::Integer(1))
                ]
            ))
            .is_err()
    );
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#allIntro",
                [("premises", Value::List(vec![]))]
            ))
            .is_err()
    );
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#id",
                [("term", p), ("trusted", Value::Bool(true))]
            ))
            .is_err()
    );

    let other_identity = id(&mut kernel, all(vec![]));
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#allIntro",
                [(
                    "premises",
                    Value::List(vec![link(identity.proof), link(other_identity.proof)])
                )]
            ))
            .is_err()
    );
}

#[test]
fn constants_and_applications_are_checked_against_authenticated_declarations() {
    let mut kernel = support::session();
    let p = constant(&mut kernel, "p", bool_type());
    let mut forged_annotation = p.clone();
    let Value::Map(fields) = &mut forged_annotation else {
        unreachable!()
    };
    fields.insert("ty".into(), nat_type());
    assert!(
        kernel
            .submit(object("vc.cov.proof#eqRefl", [("term", forged_annotation)]))
            .is_err()
    );

    let function = constant(&mut kernel, "f", fun(nat_type(), nat_type()));
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#eqRefl",
                [("term", app(function, p, nat_type()))]
            ))
            .is_err()
    );
    let declaration = kernel
        .intern(object(
            "vc.cov.def#decl",
            [
                ("name", Value::String("z".into())),
                ("params", Value::Integer(0)),
                ("ty", nat_type()),
            ],
        ))
        .unwrap();
    assert!(kernel.insert_block(declaration, vec![0]).is_err());
}

#[test]
fn equality_replacement_and_transitivity_preserve_the_explicit_laws() {
    let mut kernel = support::session();
    let a = constant(&mut kernel, "a", nat_type());
    let b = constant(&mut kernel, "b", nat_type());
    let zero = constant(&mut kernel, "zero", nat_type());
    let add = constant(
        &mut kernel,
        "add",
        fun(nat_type(), fun(nat_type(), nat_type())),
    );
    let plus = |left: Value, right: Value| {
        app(
            app(add.clone(), left, fun(nat_type(), nat_type())),
            right,
            nat_type(),
        )
    };
    let az = plus(a.clone(), zero);
    let ab = plus(a.clone(), b.clone());
    let ba = plus(b.clone(), a.clone());
    let start = plus(az.clone(), b);
    let zero_law = eq(az, a);
    let commute_law = eq(ab.clone(), ba.clone());
    let laws = all(vec![zero_law, commute_law]);
    let assumed = id(&mut kernel, laws.clone());
    let zero_proof = project(&mut kernel, assumed.proof, 0);
    let commute_proof = project(&mut kernel, assumed.proof, 1);
    let rewrite = kernel
        .submit(object(
            "vc.cov.proof#eqRewrite",
            [
                ("equation", link(zero_proof.proof)),
                ("term", start.clone()),
                (
                    "path",
                    Value::List(vec![
                        Value::String("fn".into()),
                        Value::String("arg".into()),
                    ]),
                ),
            ],
        ))
        .unwrap();
    assert_eq!(
        rewrite.judgment,
        judgment(laws.clone(), eq(start.clone(), ab))
    );
    let chained = kernel
        .submit(object(
            "vc.cov.proof#eqTrans",
            [
                ("left", link(rewrite.proof)),
                ("right", link(commute_proof.proof)),
            ],
        ))
        .unwrap();
    assert_eq!(
        chained.judgment,
        judgment(laws.clone(), eq(start.clone(), ba.clone()))
    );
    let symmetric = kernel
        .submit(object(
            "vc.cov.proof#eqSymm",
            [("premise", link(chained.proof))],
        ))
        .unwrap();
    assert_eq!(symmetric.judgment, judgment(laws, eq(ba, start.clone())));

    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#eqRewrite",
                [
                    ("equation", link(zero_proof.proof)),
                    ("term", start),
                    ("path", Value::List(vec![Value::String("arg".into())]))
                ]
            ))
            .is_err()
    );
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#eqTrans",
                [
                    ("left", link(commute_proof.proof)),
                    ("right", link(rewrite.proof))
                ]
            ))
            .is_err()
    );
    let mut fresh = support::session();
    for (cid, bytes) in kernel.blocks() {
        fresh.insert_block(cid, bytes).unwrap();
    }
    assert_eq!(fresh.replay(&chained.proof).unwrap(), chained);
}

#[test]
fn metadata_is_erased_from_decoded_terms_without_becoming_a_premise() {
    let mut kernel = support::session();
    let p = constant(&mut kernel, "p", bool_type());
    let ordinary = id(&mut kernel, p.clone());
    let mut annotated = p;
    let Value::Map(fields) = &mut annotated else {
        unreachable!()
    };
    fields.insert("meta".into(), Value::String("untrusted note".into()));
    let annotated_proof = id(&mut kernel, annotated);
    assert_ne!(ordinary.proof, annotated_proof.proof);
    assert_eq!(ordinary.judgment, annotated_proof.judgment);
}

#[test]
fn reflexivity_can_retain_checked_boolean_assumptions() {
    let mut kernel = support::session();
    let p = constant(&mut kernel, "p", bool_type());
    let n = constant(&mut kernel, "n", nat_type());
    let receipt = kernel
        .submit(object(
            "vc.cov.proof#eqRefl",
            [("term", n.clone()), ("lhs", p.clone())],
        ))
        .unwrap();
    assert_eq!(receipt.judgment, judgment(p, eq(n.clone(), n.clone())));
    assert!(
        kernel
            .submit(object(
                "vc.cov.proof#eqRefl",
                [("term", n.clone()), ("lhs", n)]
            ))
            .is_err()
    );
}
