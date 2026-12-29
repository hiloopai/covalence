//! Node layouts and the fixed Lexicon record encoding.

use std::collections::BTreeMap;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::{DecodeProfile, Event, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::OptionExt;

use crate::{Child, Error, Node, TooLargeSnafu};

/// Converts typed tree nodes to and from DASL records.
///
/// A layout is fixed by its type. It must encode equal nodes identically and
/// decode its records back to the same keys and values. It must encode an
/// empty leaf and reject records outside its format.
///
/// The tree handles DRISL bytes, CIDs, bytewise order, chunking and structural
/// checks. A layout with `Value = ()` represents a set of its keys.
pub trait Layout {
    /// The key type, whose bytes determine its identity, order and hash.
    type Key: AsRef<[u8]> + Clone + Send + Sync;

    /// The value kept alongside each key.
    type Value: Clone + PartialEq + Send + Sync;

    /// Recover a typed branch key from the bytes that determine its identity.
    ///
    /// Return None for layouts that need to retain their decoded key objects.
    /// A layout opting in must recover every valid branch key from its bytes.
    fn decode_key(_bytes: &[u8]) -> Option<Self::Key> {
        None
    }

    /// Convert a logical leaf or branch into its DASL record.
    fn encode(node: &Node<Self::Key, Self::Value>) -> Result<Value, Error>;

    /// Recover a logical node, or return `None` for an unrecognized record.
    fn decode(record: Value) -> Option<Node<Self::Key, Self::Value>>;
}

/// The original Lexicon records with byte keys and DASL values.
pub struct LexiconLayout;

const LEAF: &str = "vc.cov.prolly.leaf";
const BRANCH: &str = "vc.cov.prolly.branch";

impl LexiconLayout {
    /// Read the ordered child links of a DRISL node without owning its entries.
    ///
    /// Checks the full BDASL encoding and the record shape accepted by
    /// [`Layout::decode`]. A leaf has no children, even when its values contain
    /// links. Returns `None` for other records and an error for invalid wire
    /// data. This does not check the node's CID or its place in a tree.
    pub fn child_links(bytes: &[u8]) -> Result<Option<Vec<Cid<Bdasl>>>, covalence_lib_dasl::Error> {
        let mut links = Vec::new();
        let mut kind = "";
        let mut field = 0;
        let mut valid = true;
        Value::visit_with_profile(bytes, DecodeProfile::Bdasl, |depth, key, event| {
            if !valid {
                return;
            }
            // The reader enforces lengths and unique, canonical keys, so
            // $type must precede the only other field (entries or children).
            match (depth, key, event) {
                (0, _, Event::Map(2)) => {}
                (1, Some("$type"), Event::String(name)) => kind = name,
                (1, Some("entries"), Event::List(_)) if kind == LEAF => {}
                (1, Some("children"), Event::List(_)) if kind == BRANCH => {}
                (2, _, Event::List(2)) if kind == LEAF => field = 0,
                (2, _, Event::List(3)) if kind == BRANCH => field = 0,
                (3, _, value) => {
                    match (kind, field, value) {
                        (_, 0, Event::Bytes(_)) | (LEAF, 1, _) => {}
                        (BRANCH, 1, Event::Integer(0..)) => {}
                        (BRANCH, 2, Event::Link(cid)) => links.push(cid),
                        _ => valid = false,
                    }
                    field += 1;
                }
                // A leaf value may have any shape. Its contents are still
                // checked by the reader, but are never edges of this tree.
                (4.., _, _) if kind == LEAF => {}
                _ => valid = false,
            }
        })?;
        Ok(valid.then_some(links))
    }
}

impl Layout for LexiconLayout {
    type Key = Bytes;
    type Value = Value;

    fn decode_key(bytes: &[u8]) -> Option<Self::Key> {
        Some(Bytes::copy_from_slice(bytes))
    }

    fn encode(node: &Node) -> Result<Value, Error> {
        let (kind, field, items) = match node {
            Node::Leaf(entries) => (
                LEAF,
                "entries",
                entries
                    .iter()
                    .map(|(key, value)| Value::List(vec![Value::Bytes(key.clone()), value.clone()]))
                    .collect(),
            ),
            Node::Branch(children) => (
                BRANCH,
                "children",
                children
                    .iter()
                    .map(|child| {
                        let count = i64::try_from(child.count).ok().context(TooLargeSnafu)?;
                        Ok(Value::List(vec![
                            Value::Bytes(child.key.clone()),
                            Value::Integer(count),
                            Value::Link(child.cid),
                        ]))
                    })
                    .collect::<Result<_, Error>>()?,
            ),
        };
        Ok(Value::Map(BTreeMap::from([
            ("$type".to_owned(), Value::String(kind.to_owned())),
            (field.to_owned(), Value::List(items)),
        ])))
    }

    fn decode(value: Value) -> Option<Node> {
        let Value::Map(mut record) = value else {
            return None;
        };
        let Some(Value::String(kind)) = record.remove("$type") else {
            return None;
        };
        let field = match kind.as_str() {
            LEAF => "entries",
            BRANCH => "children",
            _ => return None,
        };
        let Some(Value::List(items)) = record.remove(field) else {
            return None;
        };
        if !record.is_empty() {
            return None;
        }
        let items = items.into_iter().map(|item| match item {
            Value::List(fields) => Some(fields),
            _ => None,
        });
        if field == "entries" {
            let entries = items.map(|fields| match <[Value; 2]>::try_from(fields?) {
                Ok([Value::Bytes(key), value]) => Some((key, value)),
                _ => None,
            });
            Some(Node::Leaf(entries.collect::<Option<_>>()?))
        } else {
            let children = items.map(|fields| match <[Value; 3]>::try_from(fields?) {
                Ok([Value::Bytes(key), Value::Integer(count), Value::Link(cid)]) => Some(Child {
                    key,
                    count: u64::try_from(count).ok()?,
                    cid,
                }),
                _ => None,
            });
            Some(Node::Branch(children.collect::<Option<_>>()?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare(bytes: &[u8]) {
        let expected = Value::decode_with_profile(bytes, DecodeProfile::Bdasl).map(|value| {
            LexiconLayout::decode(value).map(|node| match node {
                Node::Leaf(_) => Vec::new(),
                Node::Branch(children) => children.into_iter().map(|child| child.cid).collect(),
            })
        });
        let actual = LexiconLayout::child_links(bytes);
        match (expected, actual) {
            (Ok(want), Ok(got)) => assert_eq!(got, want),
            (Err(_), Err(_)) => {}
            _ => panic!("different admission for {bytes:?}"),
        }
    }

    #[test]
    fn child_links_match_owned_layout_even_for_damaged_records() {
        let a = Value::Null.cid().unwrap();
        let b = Value::Bool(true).cid().unwrap();
        let nested = Value::Map(BTreeMap::from([(
            "children".into(),
            Value::List(vec![Value::Link(a)]),
        )]));
        let child = |key: &'static str, count, cid| Child {
            key: key.into(),
            count,
            cid,
        };
        for node in [
            Node::Leaf(vec![]),
            Node::Leaf(vec![("a".into(), Value::Link(b)), ("b".into(), nested)]),
            Node::Branch(vec![]),
            Node::Branch(vec![child("a", 1, b), child("b", 0, a)]),
        ] {
            let mut bytes = LexiconLayout::encode(&node).unwrap().encode().unwrap();
            compare(&bytes);
            for i in 0..bytes.len() {
                compare(&bytes[..i]);
                for bit in 0..8 {
                    bytes[i] ^= 1 << bit;
                    compare(&bytes);
                    bytes[i] ^= 1 << bit;
                }
            }
            bytes.push(0);
            compare(&bytes);
        }
    }
}
