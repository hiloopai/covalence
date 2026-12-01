//! Explicit offline generator for recursion definitions, type and typed terms.
//! Production constructs fixed constants from checked-in bytes, never this code.

use covalence_math_hol::{canonical_syntax, nat_foundation::recursion};

fn pin(name: &str, syntax: &serde_json::Value) -> String {
    let canonical = canonical_syntax(syntax);
    let value = covalence_lib_dasl::Value::from_json(&canonical.to_string()).unwrap();
    let cid = value.cid().unwrap();
    let digest = cid
        .digest()
        .iter()
        .map(|byte| format!("\\x{byte:02x}"))
        .collect::<String>();
    println!("{name} {cid} b\"{digest}\"");
    cid.to_string()
}
fn main() {
    let mut recursor_cid = String::new();
    for ((name, body), (_, definition)) in [
        ("GRAPH_DEF_CID", recursion::graph_body()),
        ("NATREC_DEF_CID", recursion::recursor_body()),
    ]
    .into_iter()
    .zip(recursion::definition_values())
    {
        assert_eq!(definition["body"], body);
        let cid = pin(name, &definition);
        if name == "NATREC_DEF_CID" {
            recursor_cid = cid;
        }
    }
    pin("NATREC_TYPE_CID", &recursion::recursor_type());
    for (name, (_, mut syntax)) in ["NATREC_TM_CID", "NATREC_BOOL_TM_CID", "NATREC_NAT_TM_CID"]
        .into_iter()
        .zip(recursion::term_values())
    {
        syntax["def"]["$link"] = serde_json::Value::String(recursor_cid.clone());
        pin(name, &syntax);
    }
}
