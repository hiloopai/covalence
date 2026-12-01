//! Explicit offline pin regeneration; production never discovers identities.
use covalence_tcb_kernel::foundation::{ind_descriptor, infinity_axiom_value};

fn main() {
    for (name, value) in [
        ("IND_TYPE_CID", ind_descriptor()),
        ("INFINITY_AXIOM_CID", infinity_axiom_value().unwrap()),
    ] {
        let cid = value.cid().unwrap();
        let digest = cid
            .digest()
            .iter()
            .map(|byte| format!("\\x{byte:02x}"))
            .collect::<String>();
        println!("{name} {cid} b\"{digest}\"");
    }
}
