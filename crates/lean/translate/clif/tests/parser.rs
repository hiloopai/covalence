//! Parser tests on the handwritten fixtures (lane b), through the `clif-lean` binary:
//! `parse` prints the AST as JSON, `roundtrip` parses, prints and re-parses a directory.

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn parse(name: &str) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_clif-lean"))
        .arg("parse")
        .arg(fixture(name))
        .output()
        .expect("run clif-lean parse");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON AST")
}

fn diagnostic_kinds(doc: &Value) -> Vec<String> {
    doc["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| match &d["kind"] {
            Value::String(s) => s.clone(),
            Value::Object(o) => o.keys().next().unwrap().clone(),
            other => panic!("unexpected kind {other}"),
        })
        .collect()
}

#[test]
fn poset_parses_cleanly() {
    let doc = parse("poset.clif");
    assert_eq!(doc["diagnostics"], Value::Array(vec![]));
    let text = &doc["texts"][0];
    assert_eq!(text["name"], "http://example.org/fixtures/poset.clif");
    let items = text["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(
        items[0]["Imports"]["iri"],
        "http://example.org/fixtures/preorder.clif"
    );
    assert_eq!(items[1]["Comment"]["text"], "antisymmetry");
    assert!(items[2]["Sentence"]["Forall"].is_object());
    assert!(items[4]["Sentence"]["Exists"].is_object());
    assert!(
        doc["header"]
            .as_str()
            .unwrap()
            .starts_with("/* Test fixture")
    );
    assert_eq!(doc["sha256"].as_str().unwrap().len(), 64);
}

#[test]
fn sequence_markers_are_bound() {
    let doc = parse("seq.clif");
    assert_eq!(doc["diagnostics"], Value::Array(vec![]));
    let forall = &doc["texts"][0]["items"][0]["Sentence"]["Forall"];
    assert_eq!(forall["bindings"][2]["SeqMarker"], "...s");
}

#[test]
fn modules_and_restricted_quantifiers() {
    let doc = parse("module.clif");
    assert_eq!(doc["diagnostics"], Value::Array(vec![]));
    let items = doc["texts"][0]["items"].as_array().unwrap();
    assert_eq!(items[0]["Module"]["name"], "point");
    assert_eq!(items[0]["Module"]["keyword"], "ClModule");
    assert_eq!(items[1]["OutDiscourse"]["names"][0], "point");
    let b = &items[2]["Sentence"]["Forall"]["bindings"][0]["Restricted"];
    assert_eq!(b["name"], "x");
    assert_eq!(b["sort"]["Name"], "point");
}

#[test]
fn recoveries_are_diagnosed() {
    let doc = parse("recover.clif");
    let kinds = diagnostic_kinds(&doc);
    for k in [
        "MisspeltKeyword",
        "TypographicQuotes",
        "FreeSeqMarker",
        "ItemsAfterText",
        "UnbalancedParens",
        "Other",
    ] {
        assert!(kinds.iter().any(|x| x == k), "missing {k} in {kinds:?}");
    }
    // One text: the items after it (the module, the last sentence) are attached to it.
    let texts = doc["texts"].as_array().unwrap();
    assert_eq!(texts.len(), 1);
    let items = texts[0]["items"].as_array().unwrap();
    assert_eq!(items[0]["Comment"]["text"], "misspelt keyword");
    assert_eq!(items[1]["Comment"]["text"], "typographic quotes");
    assert_eq!(items[2]["Comment"]["text"], "an apostrophe: it's recovered");
    assert_eq!(items[4]["Sentence"]["Exists"]["bindings"][0]["Name"], "x");
    assert_eq!(
        items[5]["Text"]["name"],
        "http://example.org/fixtures/nested.clif"
    );
    let nested = &items[5]["Text"]["items"][0]["Sentence"]["Atom"]["args"];
    assert_eq!(nested[0]["Term"]["Quoted"], "enclosed name");
    assert_eq!(nested[1]["Term"]["Numeral"], "42");
    assert_eq!(items[6]["Module"]["keyword"], "ClDomain");
    assert_eq!(items[6]["Module"]["excludes"][0], "point");
    assert!(items[7]["Sentence"]["Forall"].is_object());
}

#[test]
fn fixtures_roundtrip() {
    let out = Command::new(env!("CARGO_BIN_EXE_clif-lean"))
        .arg("roundtrip")
        .arg(fixture(""))
        .output()
        .expect("run clif-lean roundtrip");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("0 failed; 0 round-trip mismatches"),
        "{stdout}"
    );
}
