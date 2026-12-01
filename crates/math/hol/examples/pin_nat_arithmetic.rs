//! Offline development pin generator for the Ind-derived arithmetic chain.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use covalence_math_hol::nat_foundation::{self, arithmetic, iter, recursion};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, sync::Arc};
fn replace(value: &Json, replacements: &BTreeMap<String, String>) -> Json {
    match value {
        Json::String(s) => Json::String(replacements.get(s).cloned().unwrap_or_else(|| s.clone())),
        Json::Array(xs) => Json::Array(xs.iter().map(|x| replace(x, replacements)).collect()),
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), replace(v, replacements)))
                .collect(),
        ),
        _ => value.clone(),
    }
}
fn main() {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    session.install_foundation().unwrap();
    for (_, value) in nat_foundation::syntax_values()
        .into_iter()
        .chain(recursion::definition_values())
        .chain(iter::definition_values())
    {
        session
            .intern_json(&covalence_math_hol::canonical_syntax(&value).to_string())
            .unwrap();
    }
    let operators = [
        (
            "ADD_DEF_CID",
            arithmetic::special::ADD_DEF_CID,
            arithmetic::add_body(),
        ),
        (
            "MUL_DEF_CID",
            arithmetic::special::MUL_DEF_CID,
            arithmetic::mul_body(),
        ),
        (
            "EXP_DEF_CID",
            arithmetic::special::EXP_DEF_CID,
            arithmetic::exp_body(),
        ),
        (
            "PRED_DEF_CID",
            arithmetic::special::PRED_DEF_CID,
            arithmetic::pred_body(),
        ),
        (
            "SUB_DEF_CID",
            arithmetic::special::SUB_DEF_CID,
            arithmetic::sub_body(),
        ),
    ];
    let mut replacements = BTreeMap::new();
    for (name, old, body) in operators {
        let body = replace(&body, &replacements);
        let body = session
            .term(&Value::from_json(&body.to_string()).unwrap())
            .unwrap()
            .value();
        let value=Value::from_json(&json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":serde_json::from_str::<Json>(&body.to_json().unwrap()).unwrap()}).to_string()).unwrap();
        let cid = value.cid().unwrap();
        session.intern(value).unwrap();
        replacements.insert(old.to_string(), cid.to_string());
        let digest = cid
            .digest()
            .iter()
            .map(|b| format!("\\x{b:02x}"))
            .collect::<String>();
        println!(
            "special_cid!({name}, {}_canonical_rhs, b\"{digest}\", value = definition(super::{}_body()));",
            name.to_lowercase(),
            name.split('_').next().unwrap().to_lowercase()
        );
    }
    for (name, function_name, term) in [
        ("ADD_TM_CID", "addition", arithmetic::addition()),
        ("MUL_TM_CID", "multiplication", arithmetic::multiplication()),
        ("EXP_TM_CID", "exponentiation", arithmetic::exponentiation()),
        ("PRED_TM_CID", "predecessor", arithmetic::predecessor()),
        ("SUB_TM_CID", "subtraction", arithmetic::subtraction()),
    ] {
        let term = replace(&term, &replacements);
        let value = session
            .term(&Value::from_json(&term.to_string()).unwrap())
            .unwrap()
            .value();
        let cid = value.cid().unwrap();
        let digest = cid
            .digest()
            .iter()
            .map(|b| format!("\\x{b:02x}"))
            .collect::<String>();
        println!(
            "special_cid!({name}, {}_canonical_rhs, b\"{digest}\", value = super::{function_name}());",
            name.to_lowercase()
        );
    }
}
