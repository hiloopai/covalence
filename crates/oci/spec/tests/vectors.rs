//! Replay the Lean models' OCI vectors: platform selection (`OciPlatform`)
//! and ChainIDs (`OciLayers`).

use covalence_oci_spec::{Digest, Error, Index, PlatformSelector};
use serde_json::{Value, json};

fn vectors(name: &str) -> Value {
    let path = format!(
        "{}/../../../prototypes/cas-provider-laws/vectors/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn selector(platform: &Value) -> PlatformSelector {
    PlatformSelector {
        os: platform["os"].as_str().unwrap().into(),
        architecture: platform["architecture"].as_str().unwrap().into(),
        variant: platform["variant"].as_str().map(Into::into),
    }
}

/// The model's digest labels become SHA-256 digests of the label, or an
/// unregistered `blake3:` digest.
fn digest(entry: &Value) -> String {
    let label = entry["digest"].as_str().unwrap();
    if entry["registered"].as_bool().unwrap() {
        Digest::sha256(label.as_bytes()).to_string()
    } else {
        format!("blake3:{label}")
    }
}

fn descriptor(entry: &Value) -> Value {
    let mut descriptor = json!({
        "mediaType": entry["mediaType"],
        "digest": digest(entry),
        "size": entry["size"],
    });
    if !entry["platform"].is_null() {
        descriptor["platform"] = entry["platform"].clone();
    }
    if entry["attestation"].as_bool().unwrap() {
        descriptor["annotations"] = json!({
            "vnd.docker.reference.type": "attestation-manifest",
            "vnd.docker.reference.digest": Digest::sha256(b"subject"),
        });
    }
    descriptor
}

#[test]
fn platform_selection_matches_the_model() {
    let document = vectors("oci-platform.json");
    let cases = document["cases"].as_array().unwrap();
    assert!(cases.len() >= 20);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let entries = case["entries"].as_array().unwrap();
        let index = json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": entries.iter().map(descriptor).collect::<Vec<_>>(),
        });
        let index = Index::from_json(index.to_string().as_bytes()).unwrap();
        let target = selector(&case["target"]);
        let result = index.select(&target, case["max"].as_u64().unwrap());
        let expect = &case["expect"];
        if let Some(position) = expect["selected"].as_u64() {
            let (actual, entry) = result.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(actual as u64, position, "{name}");
            assert_eq!(
                entry.digest.as_str(),
                digest(&entries[position as usize]),
                "{name}"
            );
        } else {
            let error = result.expect_err(name);
            let kind = match error {
                Error::PlatformNotFound { .. } => "not-found",
                Error::AmbiguousPlatform { .. } => "ambiguous",
                Error::MediaType { .. } => "unsupported",
                Error::Unsupported { .. } => "digest",
                Error::TooLarge { .. } => "limit",
                other => panic!("{name}: unexpected {other}"),
            };
            assert_eq!(kind, expect["error"].as_str().unwrap(), "{name}");
        }
    }
}

/// A Docker manifest list selects the same way: the media type of the list
/// itself does not matter.
#[test]
fn docker_manifest_lists_select_like_indexes() {
    let list = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.docker.distribution.manifest.list.v2+json",
        "manifests": [
            {"mediaType": "application/vnd.docker.distribution.manifest.v2+json",
             "digest": Digest::sha256(b"windows"), "size": 2000,
             "platform": {"architecture": "amd64", "os": "windows",
                          "os.version": "10.0.20348.2340"}},
            {"mediaType": "application/vnd.docker.distribution.manifest.v2+json",
             "digest": Digest::sha256(b"linux"), "size": 1000,
             "platform": {"architecture": "amd64", "os": "linux"}}
        ]
    });
    let list = Index::from_json(list.to_string().as_bytes()).unwrap();
    let (position, entry) = list.select(&"linux/amd64".parse().unwrap(), 1000).unwrap();
    assert_eq!((position, &entry.digest), (1, &Digest::sha256(b"linux")));
    assert!(matches!(
        list.select(&"windows/amd64".parse().unwrap(), 1999),
        Err(Error::TooLarge { .. })
    ));
}

/// The model writes ChainIDs as `H(a,b)` over DiffID labels; `H` is SHA-256
/// of `a b`.
fn evaluate(expression: &str, labels: &dyn Fn(&str) -> Digest) -> Digest {
    match expression.strip_prefix("H(") {
        None => labels(expression),
        Some(inner) => {
            let inner = inner.strip_suffix(')').unwrap();
            // The second argument is a label; the first is everything before
            // the last comma.
            let (left, right) = inner.rsplit_once(',').unwrap();
            let left = evaluate(left, labels);
            let right = labels(right);
            Digest::sha256(format!("{left} {right}").as_bytes())
        }
    }
}

#[test]
fn chain_ids_match_the_model() {
    let document = vectors("oci-layers.json");
    let cases = document["chain_ids"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    let label = |label: &str| Digest::sha256(label.as_bytes());
    for case in cases {
        let diff_ids: Vec<_> = case["diff_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|label| Digest::sha256(label.as_str().unwrap().as_bytes()))
            .collect();
        let expected = case["chain_id"]
            .as_str()
            .map(|expression| evaluate(expression, &label));
        assert_eq!(Digest::chain_id(&diff_ids), expected, "{case}");
    }
}

#[test]
fn platform_selectors_parse() {
    for (text, variant) in [("linux/amd64", None), ("linux/arm/v7", Some("v7"))] {
        let selector: PlatformSelector = text.parse().unwrap();
        assert_eq!(selector.variant.as_deref(), variant);
        assert_eq!(selector.to_string(), text);
    }
    for invalid in [
        "",
        "linux",
        "linux/",
        "/amd64",
        "linux/arm/v7/x",
        "linux//v7",
    ] {
        assert!(
            matches!(
                invalid.parse::<PlatformSelector>(),
                Err(Error::Platform { .. })
            ),
            "{invalid}"
        );
    }
}
