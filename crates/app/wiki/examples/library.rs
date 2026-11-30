//! Publish two local fixture commits and their catalogue blocks to SQLite.
use std::{env, fs};

use covalence_app_wiki::{Catalogue, Kind};
use covalence_cas_object_index::{Commit, Limits, ObjectId, ObjectIndex};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;
use covalence_lib_error::BoxError;
use serde_json::{Value as Json, json};

fn id(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}
fn target(n: u8) -> Value {
    Value::Bytes(vec![n; 32].into())
}
fn text(s: &str) -> Value {
    Value::String(s.into())
}

fn main() -> Result<(), BoxError> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [db, pdf, manifest, query, oracle] = args.as_slice() else {
        return Err("usage: library DATABASE PDF SOURCE-MANIFEST COLD-QUERY XML-ORACLE".into());
    };
    let cas = SqliteCas::open(db)?.into_dyn();
    let raw = |bytes: Vec<u8>| -> Result<Value, BoxError> {
        Ok(Value::Link(cas.put(bytes.into())?.try_into()?))
    };
    let pdf = raw(fs::read(pdf)?)?;
    let paper = |title| {
        map([
            ("kind", text("paper")),
            ("title", text(title)),
            ("authors", Value::List(vec![text("J. Example")])),
            ("doi", text("10.5555/covalence.arena-g3")),
            ("pdf", pdf.clone()),
            ("note", target(4)),
        ])
    };
    let note = |body| {
        map([
            ("kind", text("note")),
            ("text", text(body)),
            ("target", target(2)),
            ("revision", Value::Integer(2)),
        ])
    };
    let query_bytes = fs::read(query)?;
    let result: Json = serde_json::from_slice(&query_bytes)?;
    let revision = &result["rows"]["2"];
    let article = |row| {
        map([
            ("kind", text("article")),
            ("title", text("Abkhaz revision history")),
            ("result", row),
        ])
    };
    // The query and its independent XML-reader output stay reachable as exact raw blocks.
    let row = map([
        (
            "page",
            Value::Integer(revision["page"].as_i64().ok_or("page")?),
        ),
        (
            "revision",
            Value::Integer(revision["revision"].as_i64().ok_or("revision")?),
        ),
        (
            "parent",
            Value::Integer(revision["parent"].as_i64().ok_or("parent")?),
        ),
        (
            "bytes",
            Value::Integer(revision["bytes"].as_i64().ok_or("bytes")?),
        ),
        ("sha256", text(revision["sha256"].as_str().ok_or("sha256")?)),
    ]);
    let export = map([
        ("translator", text("abwiki.query-row/v1")),
        ("row", row),
        ("query", raw(query_bytes)?),
        ("oracle", raw(fs::read(oracle)?)?),
        ("manifest", raw(fs::read(manifest)?)?),
    ]);
    let a = ObjectIndex::empty(cas.clone())?
        .put(id(1), &paper("Scoped numbers"))?
        .put(id(2), &article(export))?
        .put(id(3), &article(Value::Null))?
        .put(id(4), &note("Draft: check revision 2."))?;
    let b = a
        .put(id(1), &paper("Stable identities"))?
        .put(id(4), &note("Checked revision 2 against the XML reader."))?;
    let mut parent = None;
    let mut output = Vec::new();
    for state in [a, b] {
        let pin = Commit {
            state: state.root(),
            parents: parent.into_iter().collect(),
            metadata: text("vc.cov.wiki.library-fixture.v1"),
        }
        .store(&*cas)?;
        let catalogue = Catalogue::scan(
            cas.clone(),
            pin,
            Limits {
                blocks: 128,
                rows: 64,
                bytes: 1 << 20,
            },
        )?;
        let mut indexes = serde_json::Map::new();
        for kind in [Kind::Doi, Kind::Name, Kind::Relation] {
            let cid = catalogue.store(&*cas, kind)?;
            catalogue.verify(&*cas, kind, cid)?;
            indexes.insert(kind.label().into(), json!(cid.to_string()));
        }
        output.push(json!({"commit":pin.to_string(),"state":state.root().to_string(),"source":state.objects_root().to_string(),"indexes":indexes}));
        parent = Some(pin);
    }
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
