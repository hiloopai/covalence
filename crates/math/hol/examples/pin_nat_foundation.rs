//! Development-only pin generator; never called by production proof writers.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use covalence_math_hol::nat_foundation::{self as nat, special};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, sync::Arc};

fn replace(value: &Json, replacements: &BTreeMap<String, String>) -> Json {
    match value {
        Json::String(s) => Json::String(
            replacements
                .iter()
                .fold(s.clone(), |s, (a, b)| s.replace(a, b)),
        ),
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
fn canonical_term(session: &KernelSession, value: Json) -> Json {
    serde_json::from_str(
        &session
            .term(&Value::from_json(&value.to_string()).unwrap())
            .unwrap()
            .value()
            .to_json()
            .unwrap(),
    )
    .unwrap()
}
fn intern(session: &mut KernelSession, value: Json) -> String {
    session.intern_json(&value.to_string()).unwrap().to_string()
}
fn main() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut replacements = BTreeMap::new();
    let mut pins = Vec::new();
    let ind = session
        .intern_json(
            &covalence_tcb_kernel::foundation::ind_descriptor()
                .to_json()
                .unwrap(),
        )
        .unwrap()
        .to_string();
    let infinity = session
        .intern_json(
            &covalence_tcb_kernel::foundation::infinity_axiom_value()
                .unwrap()
                .to_json()
                .unwrap(),
        )
        .unwrap()
        .to_string();
    replacements.insert(special::IND_TYPE_CID.to_string(), ind.clone());
    pins.push(("IND_TYPE_CID", ind));
    replacements.insert(special::INFINITY_AXIOM_CID.to_string(), infinity.clone());
    pins.push(("INFINITY_AXIOM_CID", infinity));
    let body = canonical_term(&session, replace(&nat::ind_successor_body(), &replacements));
    let successor = intern(
        &mut session,
        json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body}),
    );
    replacements.insert(special::IND_SUCC_DEF_CID.to_string(), successor.clone());
    pins.push(("IND_SUCC_DEF_CID", successor));
    let body = canonical_term(&session, replace(&nat::ind_zero_body(), &replacements));
    let zero = intern(
        &mut session,
        json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body}),
    );
    replacements.insert(special::IND_ZERO_DEF_CID.to_string(), zero.clone());
    pins.push(("IND_ZERO_DEF_CID", zero));
    let predicate = canonical_term(
        &session,
        replace(&nat::representation_predicate(), &replacements),
    );
    let descriptor = intern(
        &mut session,
        json!({"$type":"vc.cov.def#typedef","name":"Nat","params":[],"predicate":predicate}),
    );
    replacements.insert(special::NAT_TYPE_CID.to_string(), descriptor.clone());
    pins.push(("NAT_TYPE_CID", descriptor));
    let abs = intern(
        &mut session,
        replace(&nat::abs_declaration(), &replacements),
    );
    replacements.insert(special::NAT_ABS_CID.to_string(), abs.clone());
    pins.push(("NAT_ABS_CID", abs));
    let rep = intern(
        &mut session,
        replace(&nat::rep_declaration(), &replacements),
    );
    replacements.insert(special::NAT_REP_CID.to_string(), rep.clone());
    pins.push(("NAT_REP_CID", rep));
    let body = canonical_term(&session, replace(&nat::zero_body(), &replacements));
    let zero = intern(
        &mut session,
        json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body}),
    );
    replacements.insert(special::NAT_ZERO_DEF_CID.to_string(), zero.clone());
    pins.push(("NAT_ZERO_DEF_CID", zero));
    let body = canonical_term(&session, replace(&nat::successor_body(), &replacements));
    let successor = intern(
        &mut session,
        json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body}),
    );
    pins.push(("NAT_SUCC_DEF_CID", successor));
    for (name, cid) in pins {
        let cid: covalence_lib_cid::Cid<covalence_lib_cid::Bdasl> = cid.parse().unwrap();
        let digest = cid
            .digest()
            .iter()
            .map(|b| format!("\\x{b:02x}"))
            .collect::<String>();
        println!(
            "pub const {name}:Cid<Bdasl>=Cid::from_digest(Codec::Drisl,HashFn::Blake3,*b\"{digest}\");"
        );
    }
}
