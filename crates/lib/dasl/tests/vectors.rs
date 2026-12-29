//! Replays the vectors in `tests/vectors`: Rust must accept the same inputs,
//! with the same outputs, and reject the rest with the same error class.

use std::collections::BTreeSet;

use covalence_lib_cid::{Bdasl, Cid, CidFormat, Multicodec, Packed32, Packed64, storage};
use covalence_lib_dasl::{DecodeProfile, Error, Event, Value};
use data_encoding::HEXLOWER;
use serde_json::{Value as Json, json};

#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct StorageCid {
    name: String,
    payload_hex: String,
    cid: String,
    wire_hex: String,
}

/// The same small identity fixtures are checked by the installed Python binding.
#[test]
fn storage_cids() {
    let vectors: Vec<StorageCid> =
        serde_json::from_str(include_str!("vectors/storage-cids.json")).unwrap();
    for vector in vectors {
        let expected: Cid = vector.cid.parse().unwrap();
        assert_eq!(
            Cid::from_bytes(&hex(&vector.wire_hex)).unwrap(),
            expected,
            "{}",
            vector.name
        );
        assert_eq!(
            Cid::from(covalence_lib_cid::Blake3::of(&hex(&vector.payload_hex))),
            expected,
            "{}",
            vector.name
        );
        assert_eq!(
            &expected.to_bytes()[..],
            hex(&vector.wire_hex),
            "{}",
            vector.name
        );
    }
}

fn vectors(text: &str) -> Vec<Json> {
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn field<'a>(vector: &'a Json, key: &str) -> Option<&'a str> {
    vector.get(key).map(|value| value.as_str().unwrap())
}

fn hex(text: &str) -> Vec<u8> {
    HEXLOWER.decode(text.as_bytes()).unwrap()
}

/// The vector's input, as in the vector.
fn input(vector: &Json) -> (&str, &str) {
    match (field(vector, "input"), field(vector, "input_text")) {
        (Some(input), None) => ("input", input),
        (None, Some(text)) => ("input_text", text),
        _ => panic!("no input: {vector}"),
    }
}

/// The fields the model writes for parsing the input as `S`.
fn parse_cid<S: CidFormat>(vector: &Json) -> Json {
    let parsed = match input(vector) {
        ("input", input) => Cid::<S>::from_bytes(&hex(input)),
        (_, text) => text.parse(),
    };
    match parsed {
        Ok(cid) => json!({
            "text": cid.to_string(),
            "bytes": HEXLOWER.encode(&cid.to_bytes()),
            "codec": cid.codec().0,
            "hash": cid.hash().0,
        }),
        Err(covalence_lib_cid::Error::Text) => json!({"error": "Text"}),
        Err(covalence_lib_cid::Error::Malformed) => json!({"error": "Malformed"}),
        Err(covalence_lib_cid::Error::Unsupported { format, len }) => json!({
            "error": "Unsupported",
            "codec": format.codec.0,
            "hash": format.hash.0,
            "len": len,
        }),
        Err(error) => panic!("unexpected parse error {error:?}"),
    }
}

/// The model's fields, where Rust has no `Length` or `Header` error: those are
/// `Malformed` for bytes that are not one CIDv1 (as `cid64` says), else
/// `Unsupported`, whose codec, hash and length Rust also reports.
fn expected_cid(vector: &Json, cids: &BTreeSet<(&str, &str)>) -> Json {
    let mut expected = vector.as_object().unwrap().clone();
    for key in ["name", "format", "input", "input_text", "header"] {
        expected.remove(key);
    }
    if matches!(field(vector, "error"), Some("Length" | "Header")) {
        if cids.contains(&input(vector)) {
            return Json::Null;
        }
        expected = json!({"error": "Malformed"}).as_object().unwrap().clone();
    }
    Json::Object(expected)
}

#[test]
fn cid_vectors() {
    let vectors = vectors(include_str!("vectors/cid-vectors.jsonl"));
    // Inputs that are one CIDv1, whatever its digest length.
    let cids: BTreeSet<_> = vectors
        .iter()
        .filter(|vector| {
            field(vector, "format") == Some("cid64")
                && !matches!(
                    field(vector, "error"),
                    Some("Text" | "Length" | "Malformed")
                )
        })
        .map(input)
        .collect();
    let mut checked = 0;
    let mut failures = Vec::new();
    for vector in &vectors {
        let actual = match field(vector, "format").unwrap() {
            "dasl" => parse_cid::<Bdasl>(vector),
            "blake3_raw" => parse_cid::<storage::Blake3>(vector),
            "sha256_raw" => parse_cid::<storage::Sha256>(vector),
            "cid32" => parse_cid::<Packed32>(vector),
            "cid64" => parse_cid::<Packed64>(vector),
            // Git object IDs are not CID storages here.
            "git" => continue,
            other => panic!("unknown format {other}"),
        };
        let expected = expected_cid(vector, &cids);
        let agrees = match expected {
            Json::Null => actual["error"] == "Unsupported",
            expected => actual == expected,
        };
        if !agrees {
            failures.push(format!("{vector}\n  rust: {actual}"));
        }
        checked += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(checked, 215);
}

fn error_class(error: &Error) -> &'static str {
    match error {
        Error::Malformed { .. } => "Malformed",
        Error::Cid { .. } => "Cid",
        Error::Float => "Float",
        Error::TooDeep => "TooDeep",
        Error::Json { .. } => "Json",
        _ => panic!("unexpected error {error:?}"),
    }
}

/// The fields the model writes for a decoded value.
fn value_fields(value: &Value) -> Json {
    let mut fields = json!({
        "encoded": HEXLOWER.encode(&value.encode().unwrap()),
        "links": value.links().map(|cid| cid.to_string()).collect::<Vec<_>>(),
    });
    match value.to_json() {
        Ok(text) => fields["canonical"] = text.into(),
        Err(error) => fields["json_error"] = error_class(&error).into(),
    }
    fields
}

#[test]
fn dasl_vectors() {
    let mut checked = 0;
    let mut failures = Vec::new();
    for vector in vectors(include_str!("vectors/dasl-vectors.jsonl")) {
        let decoded = match (field(&vector, "drisl"), field(&vector, "json")) {
            (Some(drisl), None) => Value::decode(&hex(drisl)),
            (None, Some(text)) => Value::from_json(text),
            _ => panic!("no input: {vector}"),
        };
        let actual = match decoded {
            Ok(value) => value_fields(&value),
            Err(error) => json!({"error": error_class(&error)}),
        };
        let mut expected = vector.as_object().unwrap().clone();
        for key in ["name", "drisl", "json"] {
            expected.remove(key);
        }
        if actual != Json::Object(expected) {
            failures.push(format!("{vector}\n  rust: {actual}"));
        }
        checked += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(checked, 440);
}

#[test]
fn visiting_wire_vectors_matches_owned_decoding() {
    for vector in vectors(include_str!("vectors/dasl-vectors.jsonl")) {
        let Some(wire) = field(&vector, "drisl") else {
            continue;
        };
        let bytes = hex(wire);
        for profile in [
            DecodeProfile::Lenient,
            DecodeProfile::Bdasl,
            DecodeProfile::Strict,
        ] {
            let mut events = Vec::new();
            let visited = Value::visit_with_profile(&bytes, profile, |_, key, event| {
                if let Some(key) = key {
                    events.push(Event::String(key));
                }
                events.push(event);
            });
            match Value::decode_with_profile(&bytes, profile) {
                Ok(value) => {
                    visited.unwrap();
                    assert!(value.events().eq(events), "{profile:?}: {vector}");
                }
                Err(error) => assert_eq!(
                    visited.unwrap_err().to_string(),
                    error.to_string(),
                    "{profile:?}: {vector}"
                ),
            }
        }
    }
}

#[test]
fn signed_i64_wire_profiles_match_model_vectors() {
    let mut counts = [0; 4];
    for vector in vectors(include_str!("vectors/dasl-vectors.jsonl")) {
        let Some(wire) = field(&vector, "drisl") else {
            continue;
        };
        let bytes = hex(wire);
        let lenient = Value::decode_with_profile(&bytes, DecodeProfile::Lenient);
        let bdasl = Value::decode_with_profile(&bytes, DecodeProfile::Bdasl);
        let strict = Value::decode_with_profile(&bytes, DecodeProfile::Strict);

        if let Some(expected) = field(&vector, "error") {
            for result in [lenient, bdasl, strict] {
                assert_eq!(error_class(&result.unwrap_err()), expected, "{vector}");
            }
            counts[0] += 1;
            continue;
        }

        let expected = lenient.unwrap();
        assert_eq!(bdasl.unwrap(), expected, "{vector}");
        let model_has_blake3_link = vector["links"].as_array().unwrap().iter().any(|link| {
            link.as_str().unwrap().parse::<Cid<Bdasl>>().unwrap().hash() == Multicodec::BLAKE3
        });
        if model_has_blake3_link {
            assert!(matches!(strict, Err(Error::LinkProfile { .. })), "{vector}");
            counts[1] += 1;
        } else {
            assert_eq!(strict.unwrap(), expected, "{vector}");
            counts[2] += 1;
        }
        assert_eq!(
            expected.encode_with_profile(DecodeProfile::Bdasl).unwrap(),
            bytes
        );
        counts[3] += 1;
    }
    assert_eq!(counts, [310, 4, 63, 67]);
}

#[test]
fn wire_profiles_match_lean_admission_inventory() {
    let examples = vectors(include_str!("vectors/lean-profile-examples.jsonl"));
    let mut inputs = BTreeSet::new();
    let mut counts = std::collections::BTreeMap::new();
    for example in &examples {
        let input = field(example, "drisl").unwrap();
        assert!(inputs.insert(input), "duplicate wire input: {example}");
        let wire = hex(input);
        let category = field(example, "category").unwrap();
        let count = counts.entry(category).or_insert([0; 4]);
        count[0] += 1;
        for (index, (profile, field)) in [
            (DecodeProfile::Strict, "strict"),
            (DecodeProfile::Bdasl, "bdasl"),
            (DecodeProfile::Lenient, "lenient"),
        ]
        .into_iter()
        .enumerate()
        {
            let decoded = Value::decode_with_profile(&wire, profile);
            let expected = example[field].as_bool().unwrap();
            assert_eq!(decoded.is_ok(), expected, "{profile:?}: {example}");
            match decoded {
                Ok(value) => {
                    assert_eq!(
                        value.encode_with_profile(profile).unwrap(),
                        wire,
                        "{example}"
                    );
                    count[index + 1] += 1;
                }
                Err(Error::LinkProfile { .. })
                    if profile == DecodeProfile::Strict && example["bdasl"] == true => {}
                Err(Error::Cid { .. }) if example["bdasl"] == false => {}
                Err(error) => panic!("{profile:?}: unexpected {error:?} for {example}"),
            }
        }
    }
    assert_eq!(examples.len(), 39);
    assert_eq!(
        counts,
        [
            ("sparse bitmap", [10, 10, 10, 10]),
            ("sparse integer set", [7, 7, 7, 7]),
            ("sparse range set", [9, 9, 9, 9]),
            ("Prolly node", [1, 1, 1, 1]),
            ("JSON object envelope", [3, 3, 3, 3]),
            ("projection", [2, 2, 2, 2]),
            ("link restrictions", [7, 0, 3, 3]),
        ]
        .into(),
    );
}
