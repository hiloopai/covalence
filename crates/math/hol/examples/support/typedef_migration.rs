//! One explicit checked migration recipe, shared by the example and its test.
use covalence_kernel::{Cid, Error, KernelSession, TmKind, Value};
use covalence_math_hol::typedef::{TypedefProofs, application, lambda};
use covalence_math_hol::{Hol, all, bool_type, function_type, nat_type, type_variable, variable};
use serde_json::json;

pub struct Migration {
    pub legacy: Cid,
    pub scheme: Cid,
    pub descriptor: Cid,
    pub legacy_nonempty: Cid,
    pub laws: TypedefProofs,
    pub nat_laws: TypedefProofs,
}

/// Keep the old definition and establish a new explicitly polymorphic predicate.
/// This recipe uses ordinary certificate equality; it adds no aliasing rule.
pub fn prove(session: &mut KernelSession) -> Result<Migration, Error> {
    let a = type_variable("A");
    let r = variable("r", &a);
    let w = variable("w", &a);
    let body = lambda(&r, &all(&[]));
    let legacy = session.define_json(&body.to_string())?;
    let predicate_type = function_type(&a, &bool_type());
    let old_predicate = json!({"$type":"vc.cov.tm#const",
        "def":{"$link":legacy.to_string()},"tys":[],"ty":predicate_type});
    // Decode the old constant through the authenticated CAS. The NEW scheme
    // spells out that loaded, closed body; wrapping old_predicate would retain
    // the fixed-CID constant and would fail uniform predicate admission.
    let loaded = session.term(&Value::from_json(&old_predicate.to_string())?)?;
    let TmKind::Const {
        body: Some(authenticated_body),
        ..
    } = loaded.kind()
    else {
        unreachable!("the just-defined legacy constant has an authenticated body")
    };
    let scheme = session.define(Value::from_json(&json!({
        "$type":"vc.cov.def#schemeTerm","params":["A"],
        "body":serde_json::from_str::<serde_json::Value>(&authenticated_body.value().to_json()?).unwrap()
    }).to_string())?)?;
    let new_predicate = json!({"$type":"vc.cov.tm#const",
        "def":{"$link":scheme.to_string()},"tys":[a],"ty":predicate_type});
    let mut infer = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    };
    let mut hol = Hol::new(&mut infer);
    let true_body = hol.propositional(&all(&[]), &[])?;
    let body_beta = hol.submit(&json!({"$type":"vc.cov.proof#beta",
        "term":application(&body,&w,&bool_type())}))?;
    let body_reverse =
        hol.submit(&json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":body_beta}}))?;
    let body_nonempty = hol.submit(&json!({"$type":"vc.cov.proof#eqMp",
        "equation":{"$link":body_reverse},"premise":{"$link":true_body}}))?;
    let delta_old = hol.submit(&json!({"$type":"vc.cov.proof#defElim","term":old_predicate}))?;
    let argument_refl = hol.submit(&json!({"$type":"vc.cov.proof#eqRefl","term":w}))?;
    let old_to_body = hol.submit(&json!({"$type":"vc.cov.proof#appCong",
        "function":{"$link":delta_old},"argument":{"$link":argument_refl}}))?;
    let body_to_old =
        hol.submit(&json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":old_to_body}}))?;
    let old_nonempty = hol.submit(&json!({"$type":"vc.cov.proof#eqMp",
        "equation":{"$link":body_to_old},"premise":{"$link":body_nonempty}}))?;

    // deltaOld ; reverse(deltaNew) proves equality of the two predicates.
    // Congruence and eqMp then transport the already checked old witness.
    let delta_new = hol.submit(&json!({"$type":"vc.cov.proof#defElim","term":new_predicate}))?;
    let reverse_new =
        hol.submit(&json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":delta_new}}))?;
    let predicates_equal = hol.submit(&json!({"$type":"vc.cov.proof#eqTrans",
        "left":{"$link":delta_old},"right":{"$link":reverse_new}}))?;
    let instances_equal = hol.submit(&json!({"$type":"vc.cov.proof#appCong",
        "function":{"$link":predicates_equal},"argument":{"$link":argument_refl}}))?;
    let new_nonempty = hol.submit(&json!({"$type":"vc.cov.proof#eqMp",
        "equation":{"$link":instances_equal},"premise":{"$link":old_nonempty}}))?;
    let laws = hol.new_basic_type_definition("MigratedCopy", &new_nonempty)?;
    let instantiate = |hol: &mut Hol<'_, Error>, premise: &str| {
        hol.submit(&json!({"$type":"vc.cov.proof#typeInst",
            "premise":{"$link":premise},"types":{"A":nat_type()}}))
    };
    let nat_laws = TypedefProofs {
        abs_rep: instantiate(&mut hol, &laws.abs_rep)?,
        rep_abs: instantiate(&mut hol, &laws.rep_abs)?,
    };
    let descriptor = session
        .new_basic_type_definition("MigratedCopy", &new_nonempty.parse().unwrap())?
        .cid;
    Ok(Migration {
        legacy,
        scheme,
        descriptor,
        legacy_nonempty: old_nonempty.parse().unwrap(),
        laws,
        nat_laws,
    })
}
