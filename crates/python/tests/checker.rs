//! Round-trip the shared v1 wire vectors through the Rust checker records.

use covalence_cas_checker::{CheckRequest, CheckResult, CheckRun, OciChecker};
use covalence_lib_dasl::{DecodeProfile, Value};

#[test]
fn checker_v1_identities_and_links() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!("checker-v1.json")).unwrap();
    let mut previous = None;
    for (name, links) in [("oci", 0), ("request", 4), ("result", 2), ("run", 4)] {
        let vector = &vectors[name];
        let value = Value::from_json(&vector["value"].to_string()).unwrap();
        let bytes = value.encode().unwrap();
        let wire = Value::decode_with_profile(&bytes, DecodeProfile::Bdasl).unwrap();
        let encoded = match name {
            "oci" => OciChecker::from_value(wire).unwrap().to_value(),
            "request" => CheckRequest::from_value(wire).unwrap().to_value(),
            "result" => CheckResult::from_value(wire).unwrap().to_value(),
            "run" => CheckRun::from_value(wire).unwrap().to_value(),
            _ => unreachable!(),
        }
        .unwrap();
        assert_eq!(encoded.encode().unwrap(), bytes);
        let cid = encoded.cid().unwrap();
        assert_eq!(cid.to_string(), vector["cid"].as_str().unwrap());
        assert_eq!(encoded.links().count(), links);
        if let Some(parent) = previous {
            assert!(encoded.links().any(|link| link == parent));
        }
        previous = Some(cid);
    }
}
