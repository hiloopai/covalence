use std::{ops::Bound, rc::Rc};

use covalence_cas_kv::KvCas;
use covalence_cas_prolly::{Layout, LexiconLayout, LexiconTree, Node};
use covalence_cas_trait::Get;
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::{
    Cas,
    bridge::{self, Bridge},
    dasl, errors,
};

#[wasm_bindgen(typescript_custom_section)]
const PROLLY: &str = r#"
export interface ProllyEntry { key: Uint8Array; value: DaslValue }
export interface ProllyRangeOptions {
  start?: Uint8Array;
  end?: Uint8Array;
  prefix?: Uint8Array;
  limit?: number;
}
export interface ProllyDiffOptions { limit?: number }
export type ProllyChange =
  | { kind: "added"; key: Uint8Array; after: DaslValue }
  | { kind: "removed"; key: Uint8Array; before: DaslValue }
  | { kind: "changed"; key: Uint8Array; before: DaslValue; after: DaslValue };
export interface ProllyVerification {
  root: string;
  height: number;
  entryCount: number;
  nodeCount: number;
  leafCount: number;
  branchCount: number;
}
export interface ProllyChild { firstKey: Uint8Array; count: number; cid: string }
export type ProllyNode =
  | { cid: string; kind: "leaf"; entries: ProllyEntry[] }
  | { cid: string; kind: "branch"; children: ProllyChild[] };
"#;

pub(crate) fn tree_cid(text: &str) -> Result<Cid<Bdasl>, JsValue> {
    let cid = text.parse().map_err(errors::cid)?;
    require_tree_cid(cid)
}

pub(crate) fn require_tree_cid(cid: Cid<Bdasl>) -> Result<Cid<Bdasl>, JsValue> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(errors::invalid("expected a DRISL BLAKE3 CID"));
    }
    Ok(cid)
}

pub(crate) fn entry(key: &[u8], value: &Value) -> JsValue {
    dasl::object([
        ("key", Uint8Array::from(key).into()),
        ("value", dasl::to_js(value)),
    ])
    .into()
}

pub(crate) fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&byte| byte != u8::MAX)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

pub(crate) fn bounds<'a>(
    start: Option<&'a [u8]>,
    end: Option<&'a [u8]>,
) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
    (
        start.map_or(Bound::Unbounded, Bound::Included),
        end.map_or(Bound::Unbounded, Bound::Excluded),
    )
}

fn tree(bridge: &Bridge, root: Cid<Bdasl>) -> LexiconTree {
    LexiconTree::open(bridge.cas(), root)
}

pub(crate) fn decode_node(value: Value) -> Result<Node, JsValue> {
    let node =
        LexiconLayout::decode(value).ok_or_else(|| errors::invalid("invalid Prolly node"))?;
    let valid = match &node {
        Node::Leaf(entries) => entries.is_sorted_by(|a, b| a.0 < b.0),
        Node::Branch(children) => {
            !children.is_empty()
                && children.is_sorted_by(|a, b| a.key < b.key)
                && children
                    .iter()
                    .all(|child| child.count > 0 && child.cid.format() == Format::DRISL_BLAKE3)
                && children
                    .iter()
                    .try_fold(0u64, |sum, child| sum.checked_add(child.count))
                    .is_some()
        }
    };
    valid
        .then_some(node)
        .ok_or_else(|| errors::invalid("invalid Prolly node structure"))
}

fn load_node(cas: &dyn Get, cid: Cid<Bdasl>) -> Result<Node, JsValue> {
    let bytes = cas
        .get(&cid.into())
        .map_err(errors::cas)?
        .ok_or_else(|| errors::invalid("missing Prolly node"))?;
    decode_node(
        Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)
            .map_err(|error| errors::invalid(&error.to_string()))?,
    )
}

/// An immutable, ordered map of byte keys to DASL values.
#[wasm_bindgen]
pub struct ProllyMap {
    host: Rc<KvCas>,
    root: Cid<Bdasl>,
}

#[wasm_bindgen]
impl ProllyMap {
    /// Open a map and check its root node.
    #[wasm_bindgen]
    pub async fn open(cas: &Cas, root_cid: String) -> Result<ProllyMap, JsValue> {
        let root = tree_cid(&root_cid)?;
        let bridge = Bridge::new(&cas.0);
        let tree = tree(&bridge, root);
        bridge
            .drive(|| tree.visit_root::<covalence_cas_prolly::Error>(|_, _| Ok(())))
            .await?;
        Ok(Self {
            host: cas.0.clone(),
            root,
        })
    }

    /// Build and store an empty map.
    #[wasm_bindgen]
    pub async fn empty(cas: &Cas) -> Result<ProllyMap, JsValue> {
        Self::build_entries(cas, Vec::new()).await
    }

    /// Build and store a canonical map from unique keys.
    #[wasm_bindgen]
    pub async fn build(
        cas: &Cas,
        #[wasm_bindgen(unchecked_param_type = "[Uint8Array, DaslValue][]")] entries: JsValue,
    ) -> Result<ProllyMap, JsValue> {
        let mut entries = dasl::array(&entries)?
            .iter()
            .map(|pair| {
                let pair = dasl::array(&pair)?;
                if pair.length() != 2 {
                    return Err(errors::invalid("expected a key-value pair"));
                }
                Ok((
                    Bytes::from(dasl::bytes(&pair.get(0))?),
                    dasl::from_js(&pair.get(1))?,
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Self::build_entries(cas, entries).await
    }

    /// The CID naming this map.
    #[wasm_bindgen(getter)]
    pub fn root(&self) -> String {
        self.root.to_string()
    }

    /// Read the total entry count from the root.
    pub async fn len(&self) -> Result<f64, JsValue> {
        dasl::exact_number(self.entry_count().await?)
    }

    /// Verify all reachable nodes and count them, subject to the node budget.
    #[wasm_bindgen(unchecked_return_type = "ProllyVerification")]
    pub async fn verify(&self, max_nodes: Option<u32>) -> Result<JsValue, JsValue> {
        let bridge = Bridge::new(&self.host);
        let tree = tree(&bridge, self.root);
        let budget = max_nodes.unwrap_or(4096).min(4096) as usize;
        bridge::drive(&[&bridge], budget, || tree.verify()).await?;
        let cas = bridge.cas();
        let mut stack = vec![(self.root, 0u32)];
        let (mut leaves, mut branches, mut height) = (0u32, 0u32, 0u32);
        while let Some((cid, depth)) = stack.pop() {
            if (leaves + branches) as usize == budget {
                return Err(errors::invalid("verification node limit exceeded"));
            }
            match load_node(cas.as_ref(), cid)? {
                Node::Leaf(_) => {
                    height = depth;
                    leaves += 1;
                }
                Node::Branch(children) => {
                    branches += 1;
                    stack.extend(children.into_iter().map(|child| (child.cid, depth + 1)));
                }
            }
        }
        let count = tree
            .len()
            .map_err(|error| errors::invalid(&error.to_string()))?;
        Ok(dasl::object([
            ("root", self.root().into()),
            ("height", height.into()),
            ("entryCount", dasl::exact_number(count)?.into()),
            ("nodeCount", (leaves + branches).into()),
            ("leafCount", leaves.into()),
            ("branchCount", branches.into()),
        ])
        .into())
    }

    /// Read a value, returning null for an absent key or a stored null.
    #[wasm_bindgen(unchecked_return_type = "DaslValue | null")]
    pub async fn get(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] key: &[u8],
    ) -> Result<JsValue, JsValue> {
        Ok(self
            .find(key)
            .await?
            .as_ref()
            .map_or(JsValue::NULL, dasl::to_js))
    }

    /// Check whether the map binds a key, including keys with null values.
    pub async fn has(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] key: &[u8],
    ) -> Result<bool, JsValue> {
        Ok(self.find(key).await?.is_some())
    }

    /// Count keys that sort before the given key.
    pub async fn rank(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] key: &[u8],
    ) -> Result<f64, JsValue> {
        let bridge = Bridge::new(&self.host);
        let tree = tree(&bridge, self.root);
        dasl::exact_number(bridge.drive(|| tree.rank(key)).await?)
    }

    /// Read an ordered range with an inclusive start and exclusive end.
    #[wasm_bindgen(unchecked_return_type = "ProllyEntry[]")]
    pub async fn range(
        &self,
        #[wasm_bindgen(unchecked_optional_param_type = "ProllyRangeOptions")] options: Option<
            JsValue,
        >,
    ) -> Result<JsValue, JsValue> {
        let options = options.unwrap_or(JsValue::UNDEFINED);
        let get_bytes = |key| {
            dasl::option(&options, key)?
                .as_ref()
                .map(dasl::bytes)
                .transpose()
        };
        let start = get_bytes("start")?;
        let end = get_bytes("end")?;
        let prefix = get_bytes("prefix")?;
        let prefix_end = prefix.as_deref().and_then(prefix_end);
        let start = start.as_deref().max(prefix.as_deref());
        let end = match (end.as_deref(), prefix_end.as_deref()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let limit = dasl::limit(&options, "limit", usize::MAX)?;
        if start.zip(end).is_some_and(|(a, b)| a >= b) {
            return Ok(Array::new().into());
        }
        Ok(self
            .entries(start, end, limit)
            .await?
            .iter()
            .map(|(key, value)| entry(key, value))
            .collect::<Array>()
            .into())
    }

    /// Read changes from this map to another, skipping identical subtrees.
    #[wasm_bindgen(unchecked_return_type = "ProllyChange[]")]
    pub async fn diff(
        &self,
        other: &ProllyMap,
        #[wasm_bindgen(unchecked_optional_param_type = "ProllyDiffOptions")] options: Option<
            JsValue,
        >,
    ) -> Result<JsValue, JsValue> {
        let limit = dasl::limit(&options.unwrap_or(JsValue::UNDEFINED), "limit", usize::MAX)?;
        if limit == 0 {
            return Ok(Array::new().into());
        }
        let left = Bridge::new(&self.host);
        let right = Bridge::new(&other.host);
        let left_tree = tree(&left, self.root);
        let right_tree = tree(
            if Rc::ptr_eq(&self.host, &other.host) {
                &left
            } else {
                &right
            },
            other.root,
        );
        let changes = bridge::drive(&[&left, &right], 4096, || {
            left_tree
                .diff_iter(&right_tree)?
                .take(limit)
                .collect::<Result<Vec<_>, _>>()
        })
        .await?;
        Ok(changes
            .into_iter()
            .map(|change| {
                let kind = match (&change.old, &change.new) {
                    (None, _) => "added",
                    (_, None) => "removed",
                    _ => "changed",
                };
                let result = dasl::object([
                    ("kind", kind.into()),
                    ("key", Uint8Array::from(change.key.as_ref()).into()),
                ]);
                if let Some(value) = change.old {
                    dasl::set(&result, "before", &dasl::to_js(&value));
                }
                if let Some(value) = change.new {
                    dasl::set(&result, "after", &dasl::to_js(&value));
                }
                JsValue::from(result)
            })
            .collect::<Array>()
            .into())
    }

    /// Inspect a verified node block, defaulting to the map's root.
    #[wasm_bindgen(js_name = inspectNode, unchecked_return_type = "ProllyNode")]
    pub async fn inspect_node(&self, cid: Option<String>) -> Result<JsValue, JsValue> {
        let cid = cid
            .as_deref()
            .map(tree_cid)
            .transpose()?
            .unwrap_or(self.root);
        let bridge = Bridge::new(&self.host);
        let cas = bridge.cas();
        let node = bridge.drive_js(|| load_node(cas.as_ref(), cid)).await?;
        let (kind, field, items) = match node {
            Node::Leaf(entries) => (
                "leaf",
                "entries",
                entries
                    .iter()
                    .map(|(key, value)| entry(key, value))
                    .collect::<Array>(),
            ),
            Node::Branch(children) => (
                "branch",
                "children",
                children
                    .iter()
                    .map(|child| {
                        Ok(JsValue::from(dasl::object([
                            ("firstKey", Uint8Array::from(child.key.as_ref()).into()),
                            ("count", dasl::exact_number(child.count)?.into()),
                            ("cid", child.cid.to_string().into()),
                        ])))
                    })
                    .collect::<Result<Array, JsValue>>()?,
            ),
        };
        Ok(dasl::object([
            ("cid", cid.to_string().into()),
            ("kind", kind.into()),
            (field, items.into()),
        ])
        .into())
    }
}

impl ProllyMap {
    async fn build_entries(cas: &Cas, entries: Vec<(Bytes, Value)>) -> Result<Self, JsValue> {
        let bridge = Bridge::new(&cas.0);
        let root = LexiconTree::build(bridge.cas(), entries)
            .map_err(|error| errors::invalid(&error.to_string()))?
            .root();
        bridge.flush().await?;
        Ok(Self {
            host: cas.0.clone(),
            root,
        })
    }

    async fn find(&self, key: &[u8]) -> Result<Option<Value>, JsValue> {
        let bridge = Bridge::new(&self.host);
        let tree = tree(&bridge, self.root);
        bridge.drive(|| tree.get(key)).await
    }

    async fn entry_count(&self) -> Result<u64, JsValue> {
        let bridge = Bridge::new(&self.host);
        let tree = tree(&bridge, self.root);
        bridge.drive(|| tree.len()).await
    }

    pub(crate) async fn entries(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Value)>, JsValue> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let bridge = Bridge::new(&self.host);
        let tree = tree(&bridge, self.root);
        bridge
            .drive(|| {
                tree.range(bounds(start, end))?
                    .take(limit)
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
    }
}
