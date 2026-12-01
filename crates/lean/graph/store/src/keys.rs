//! Content identifiers for the cache, from covalence (`covalence-lib-cid`,
//! `covalence-lib-dasl`).
//!
//! Every key is a BDASL CID (`b…`, base32), so it names exactly what it was
//! computed from, and can be recomputed or checked by any DASL tool:
//!
//! - **part CID**: the raw BLAKE3 CID of one file's bytes (`.olean`,
//!   `.olean.server`, `.olean.private`). The stat cache (`files`) remembers
//!   it by path, size and modification time.
//! - **content CID** of a module: the DRISL CID of
//!   `{"parts": [{"ext", "size", "cid"}…]}` in chain order. The bytes include
//!   the header, so the Lean version and githash are covered.
//! - **facts key**: the DRISL CID of
//!   `{"schema": "lean-graph/facts", "reader": READER_VERSION, "source": KIND, "content": CID}`.
//!   Extraction reads one module's files and nothing else (an `.olean`
//!   never points into another file), so this is its complete input.
//! - **closure key**: the DRISL CID of `{"facts": KEY, "imports": [[name, KEY or null]…]}`
//!   (imports sorted by name), a Merkle hash over the import DAG for results
//!   that depend on a module's whole dependency cone.

use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use std::collections::BTreeMap;

/// A key: a BDASL CID.
pub type Key = Cid<Bdasl>;

/// The raw BLAKE3 CID of some bytes.
pub fn raw(bytes: &[u8]) -> Key {
    let digest = blake3::hash(bytes);
    Key::new(Format::BLAKE3, digest.as_bytes()).expect("BDASL holds raw BLAKE3")
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn cid(v: &Value) -> Key {
    v.cid().expect("keys are valid DASL values")
}

/// One file of a module: its extension (`""`, `"server"`, `"private"`),
/// size and part CID.
pub struct Part<'a> {
    #[doc = "The ext recorded for this value."]
    pub ext: &'a str,
    #[doc = "The size recorded for this value."]
    pub size: u64,
    #[doc = "The cid recorded for this value."]
    pub cid: Key,
}

/// The content CID of a module's parts, in chain order.
pub fn content(parts: &[Part]) -> Key {
    let parts = parts
        .iter()
        .map(|p| {
            map([
                ("ext", Value::String(p.ext.to_owned())),
                ("size", Value::Integer(p.size as i64)),
                ("cid", Value::Link(p.cid)),
            ])
        })
        .collect();
    cid(&map([("parts", Value::List(parts))]))
}

/// The facts key of a module read by the source `kind` from `content`.
pub fn facts(kind: &str, content: &Key) -> Key {
    cid(&map([
        ("schema", Value::String("lean-graph/facts".into())),
        ("reader", Value::Integer(olean::READER_VERSION as i64)),
        ("source", Value::String(kind.to_owned())),
        ("content", Value::Link(*content)),
    ]))
}

/// The closure key: a module's facts key and its imports' closure keys
/// (`None` for imports that were not scanned).
pub fn closure(facts: &Key, imports: &[(String, Option<Key>)]) -> Key {
    let mut imports = imports.to_vec();
    imports.sort_by(|a, b| a.0.cmp(&b.0));
    let imports = imports
        .into_iter()
        .map(|(n, k)| Value::List(vec![Value::String(n), k.map_or(Value::Null, Value::Link)]))
        .collect();
    cid(&map([
        ("facts", Value::Link(*facts)),
        ("imports", Value::List(imports)),
    ]))
}

/// Parses a key written by [`Key`]'s `Display`.
pub fn parse(s: &str) -> Option<Key> {
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_stable_cids() {
        let p = raw(b"hello");
        assert!(p.to_string().starts_with("bafkr4i"), "{p}");
        let c = content(&[Part {
            ext: "",
            size: 5,
            cid: p,
        }]);
        let f = facts("olean", &c);
        assert_ne!(f, facts("json", &c));
        assert_eq!(parse(&f.to_string()), Some(f));
        let a = closure(&f, &[("B".into(), Some(f)), ("A".into(), None)]);
        let b = closure(&f, &[("A".into(), None), ("B".into(), Some(f))]);
        assert_eq!(a, b);
    }
}
