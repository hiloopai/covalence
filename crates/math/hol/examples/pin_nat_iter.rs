//! Explicit offline generation of iterator definition and typed term pins.

use covalence_lib_dasl::Value;
use covalence_math_hol::{canonical_syntax, nat_foundation::iter};

fn pin(name: &str, syntax: &serde_json::Value) -> String {
    let canonical = canonical_syntax(syntax);
    let value = Value::from_json(&canonical.to_string()).unwrap();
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
    let definition = iter::definition_values().remove(0).1;
    let cid = pin("ITER_DEF_CID", &definition);
    for (name, (_, mut syntax)) in ["ITER_TM_CID", "ITER_BOOL_TM_CID", "ITER_NAT_TM_CID"]
        .into_iter()
        .zip(iter::term_values())
    {
        syntax["def"]["$link"] = serde_json::Value::String(cid.clone());
        pin(name, &syntax);
    }
}
