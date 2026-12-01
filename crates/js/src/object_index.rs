use std::{collections::BTreeMap, num::NonZeroU64, rc::Rc};

use covalence_cas_kv::KvCas;
use covalence_cas_object_index::{DomainId, ObjectId, ObjectIndex as Index};
use covalence_cas_prolly::LexiconTree;
use covalence_cas_trait::Get;
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::Value;
use js_sys::{Array, Object};
use wasm_bindgen::prelude::*;

use crate::{
    Cas,
    bridge::Bridge,
    dasl, errors,
    prolly::{bounds, prefix_end, require_tree_cid, tree_cid},
    records,
};

#[wasm_bindgen(typescript_custom_section)]
const OBJECT_INDEX: &str = r#"
export interface ObjectIndexSummary {
  root: string;
  profile: "vc.cov.object-index.v1" | "vc.cov.object-index.v2";
  objectCount: number;
  arenaCount: number;
  relationCount: number;
  arenas: string[];
  prollyRoots: { objects: string; names: string; relations?: string };
}
export interface IndexedObject { objectId: string; cid: string }
export interface ObjectListOptions { prefixHex?: string; limit?: number }
export interface ArenaListOptions { limit?: number }
export interface LocalObject extends IndexedObject { arenaId: string; localNumber: number | bigint }
export interface IndexedArena {
  arenaId: string; highWaterMark: number | bigint; mappingCount: number; mappings: LocalObject[];
}
export interface RelationListOptions { kind?: string; subjectHex?: string; limit?: number }
export interface IndexedRelation {
  subjectId: string; objectId: string; cid: string; kind: string | null; value: DaslValue;
}
export interface AssemblyInspection {
  cid: string; profile: string; typeTag: string; metadata: Record<string, DaslValue>;
  roles: Record<string, string[]>; links: string[]; claim?: AssemblyClaimDetails;
}
"#;

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to a string succeeds");
    }
    out
}

fn hex_prefix(text: &str) -> Result<(Vec<u8>, Option<Vec<u8>>), JsValue> {
    if text.len() > 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(errors::invalid("expected up to 64 hexadecimal digits"));
    }
    let mut bytes = text
        .as_bytes()
        .chunks(2)
        .map(|digits| {
            let byte = |digit: u8| (digit as char).to_digit(16).expect("hexadecimal digit") as u8;
            byte(digits[0]) * 16 + digits.get(1).copied().map_or(0, byte)
        })
        .collect::<Vec<_>>();
    let end = if text.len().is_multiple_of(2) {
        prefix_end(&bytes)
    } else {
        let mask = bytes.last_mut().expect("odd prefix is nonempty");
        *mask |= 0x0f;
        let end = prefix_end(&bytes);
        *bytes.last_mut().expect("odd prefix is nonempty") &= 0xf0;
        end
    };
    Ok((bytes, end))
}

fn id(bytes: &[u8]) -> Result<O256, JsValue> {
    Ok(O256::from_array(bytes.try_into().map_err(|_| {
        errors::invalid("expected 64 hexadecimal digits or a 32-byte ID")
    })?))
}

fn text_id(text: &str) -> Result<O256, JsValue> {
    if text.len() != 64 {
        return Err(errors::invalid("expected a 64-digit hexadecimal ID"));
    }
    id(&hex_prefix(text)?.0)
}

pub(crate) struct Snapshot {
    profile: &'static str,
    objects: Cid<Bdasl>,
    names: Cid<Bdasl>,
    relations: Option<Cid<Bdasl>>,
}

impl Snapshot {
    pub(crate) fn parse(value: &Value) -> Result<Self, JsValue> {
        let Value::Map(fields) = value else {
            return Err(errors::invalid("expected an object index descriptor"));
        };
        let (profile, relations) = match (records::tag(value), fields.len()) {
            (Some("vc.cov.object-index.v1"), 3) => ("vc.cov.object-index.v1", None),
            (Some("vc.cov.object-index.v2"), 4) => (
                "vc.cov.object-index.v2",
                Some(root_link(value, "relations")?),
            ),
            _ => return Err(errors::invalid("invalid object index descriptor")),
        };
        Ok(Self {
            profile,
            objects: root_link(value, "objects")?,
            names: root_link(value, "names")?,
            relations,
        })
    }
}

fn root_link(value: &Value, field: &str) -> Result<Cid<Bdasl>, JsValue> {
    require_tree_cid(records::link(value, field)?)
}

fn native(error: impl std::fmt::Display) -> JsValue {
    errors::invalid(&error.to_string())
}

fn indexed(id: ObjectId, cid: Cid<Bdasl>) -> Object {
    dasl::object([
        ("objectId", id.0.to_string().into()),
        ("cid", cid.to_string().into()),
    ])
}

fn local(domain: DomainId, slot: NonZeroU64, object: ObjectId, cid: Cid<Bdasl>) -> JsValue {
    let result = indexed(object, cid);
    dasl::set(&result, "arenaId", &domain.0.to_string().into());
    dasl::set(&result, "localNumber", &local_number(slot.get()));
    result.into()
}

fn local_number(value: u64) -> JsValue {
    if value <= crate::MAX_LEN {
        (value as f64).into()
    } else {
        value.into()
    }
}

fn slot(bytes: &[u8]) -> Result<NonZeroU64, JsValue> {
    bytes
        .try_into()
        .ok()
        .map(u64::from_be_bytes)
        .and_then(NonZeroU64::new)
        .ok_or_else(|| errors::invalid("invalid domain-local number"))
}

/// A checked object index snapshot with global IDs and domain-local numbers.
#[wasm_bindgen]
pub struct ObjectIndex {
    host: Rc<KvCas>,
    root: Cid<Bdasl>,
    snapshot: Snapshot,
}

#[wasm_bindgen]
impl ObjectIndex {
    /// Open a v1 or v2 object index descriptor.
    pub async fn open(cas: &Cas, root_cid: String) -> Result<ObjectIndex, JsValue> {
        let root = tree_cid(&root_cid)?;
        let bridge = Bridge::new(&cas.0);
        let snapshot = bridge
            .drive_js(|| {
                let cache = bridge.cas();
                Index::open(cache.clone(), root).map_err(native)?;
                let bytes = cache
                    .get(&root.into())
                    .map_err(errors::cas)?
                    .ok_or_else(|| errors::invalid("missing object index descriptor"))?;
                Snapshot::parse(&records::decode(&bytes)?)
            })
            .await?;
        Ok(Self {
            host: cas.0.clone(),
            root,
            snapshot,
        })
    }

    /// The CID naming this snapshot.
    #[wasm_bindgen(getter)]
    pub fn root(&self) -> String {
        self.root.to_string()
    }

    /// Read the snapshot's map roots, counts and domain IDs.
    #[wasm_bindgen(unchecked_return_type = "ObjectIndexSummary")]
    pub async fn summary(&self) -> Result<JsValue, JsValue> {
        let bridge = Bridge::new(&self.host);
        let objects = LexiconTree::open(bridge.cas(), self.snapshot.objects);
        let relations = self
            .snapshot
            .relations
            .map(|root| LexiconTree::open(bridge.cas(), root));
        let names = LexiconTree::open(bridge.cas(), self.snapshot.names);
        let (object_count, relation_count, domains) = bridge
            .drive_js(|| {
                let object_count = objects.len().map_err(native)?;
                let relation_count = relations
                    .as_ref()
                    .map_or(Ok(0), LexiconTree::len)
                    .map_err(native)?;
                Ok((
                    object_count,
                    relation_count,
                    domain_ids(&names, usize::MAX)?,
                ))
            })
            .await?;
        let roots = dasl::object([
            ("objects", self.snapshot.objects.to_string().into()),
            ("names", self.snapshot.names.to_string().into()),
        ]);
        if let Some(relations) = self.snapshot.relations {
            dasl::set(&roots, "relations", &relations.to_string().into());
        }
        Ok(dasl::object([
            ("root", self.root().into()),
            ("profile", self.snapshot.profile.into()),
            ("objectCount", dasl::exact_number(object_count)?.into()),
            ("arenaCount", (domains.len() as f64).into()),
            ("relationCount", dasl::exact_number(relation_count)?.into()),
            (
                "arenas",
                domains
                    .into_iter()
                    .map(|domain| JsValue::from(domain.0.to_string()))
                    .collect::<Array>()
                    .into(),
            ),
            ("prollyRoots", roots.into()),
        ])
        .into())
    }

    /// Resolve a 64-digit canonical object ID to its content CID.
    #[wasm_bindgen(js_name = resolveObject, unchecked_return_type = "IndexedObject | null")]
    pub async fn resolve_object(&self, object_id_hex: String) -> Result<JsValue, JsValue> {
        let id = ObjectId(text_id(&object_id_hex)?);
        let bridge = Bridge::new(&self.host);
        let cid = bridge
            .drive(|| Index::open(bridge.cas(), self.root)?.content_cid(id))
            .await?;
        Ok(cid.map_or(JsValue::NULL, |cid| indexed(id, cid).into()))
    }

    /// List object bindings in ID order, optionally restricted to a hexadecimal prefix.
    #[wasm_bindgen(js_name = listObjects, unchecked_return_type = "IndexedObject[]")]
    pub async fn list_objects(
        &self,
        #[wasm_bindgen(unchecked_optional_param_type = "ObjectListOptions")] options: Option<
            JsValue,
        >,
    ) -> Result<JsValue, JsValue> {
        let options = options.unwrap_or(JsValue::UNDEFINED);
        let limit = dasl::limit(&options, "limit", usize::MAX)?;
        let (start, end) =
            hex_prefix(&dasl::text_option(&options, "prefixHex")?.unwrap_or_default())?;
        if limit == 0 {
            return Ok(Array::new().into());
        }
        let bridge = Bridge::new(&self.host);
        let tree = LexiconTree::open(bridge.cas(), self.snapshot.objects);
        let rows = bridge
            .drive_js(|| {
                let index = Index::open(bridge.cas(), self.root).map_err(native)?;
                tree.range(bounds(Some(&start), end.as_deref()))
                    .map_err(native)?
                    .take(limit)
                    .map(|row| {
                        let (key, _) = row.map_err(native)?;
                        let id = ObjectId(id(&key)?);
                        let cid = index
                            .content_cid(id)
                            .map_err(native)?
                            .ok_or_else(|| errors::invalid("missing object binding"))?;
                        Ok((id, cid))
                    })
                    .collect::<Result<Vec<_>, JsValue>>()
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, cid)| JsValue::from(indexed(id, cid)))
            .collect::<Array>()
            .into())
    }

    /// List domains in ID order with their live mappings and highest allocated numbers.
    #[wasm_bindgen(js_name = listArenas, unchecked_return_type = "IndexedArena[]")]
    pub async fn list_domains(
        &self,
        #[wasm_bindgen(unchecked_optional_param_type = "ArenaListOptions")] options: Option<
            JsValue,
        >,
    ) -> Result<JsValue, JsValue> {
        let limit = dasl::limit(&options.unwrap_or(JsValue::UNDEFINED), "limit", usize::MAX)?;
        let bridge = Bridge::new(&self.host);
        let names = LexiconTree::open(bridge.cas(), self.snapshot.names);
        let result = bridge
            .drive_js(|| {
                let index = Index::open(bridge.cas(), self.root).map_err(native)?;
                domain_ids(&names, limit)?
                    .into_iter()
                    .map(|domain| {
                        let mut key = domain.0.as_bytes().to_vec();
                        key.push(0);
                        let Some(Value::Bytes(counter)) = names.get(&key).map_err(native)? else {
                            return Err(errors::invalid("missing domain counter"));
                        };
                        let counter = slot(&counter)?;
                        key[32] = 1;
                        let end = prefix_end(&key);
                        let mappings = names
                            .range(bounds(Some(&key), end.as_deref()))
                            .map_err(native)?
                            .map(|row| {
                                let (key, _) = row.map_err(native)?;
                                let number = slot(&key[33..])?;
                                if number > counter {
                                    return Err(errors::invalid(
                                        "domain number exceeds its counter",
                                    ));
                                }
                                let (object, cid) =
                                    resolve(&index, domain, number)?.ok_or_else(|| {
                                        errors::invalid("missing local object binding")
                                    })?;
                                Ok((number, object, cid))
                            })
                            .collect::<Result<Vec<_>, JsValue>>()?;
                        Ok((domain, counter, mappings))
                    })
                    .collect::<Result<Vec<_>, JsValue>>()
            })
            .await?;
        Ok(result
            .into_iter()
            .map(|(domain, counter, mappings)| {
                let mappings = mappings
                    .into_iter()
                    .map(|(number, object, cid)| local(domain, number, object, cid))
                    .collect::<Array>();
                JsValue::from(dasl::object([
                    ("arenaId", domain.0.to_string().into()),
                    ("highWaterMark", local_number(counter.get())),
                    ("mappingCount", mappings.length().into()),
                    ("mappings", mappings.into()),
                ]))
            })
            .collect::<Array>()
            .into())
    }

    /// Resolve a positive, safe local number and check its reciprocal binding.
    #[wasm_bindgen(js_name = resolveLocal, unchecked_return_type = "LocalObject | null")]
    pub async fn resolve_local(
        &self,
        domain_id_hex: String,
        local_number: f64,
    ) -> Result<JsValue, JsValue> {
        let domain = DomainId(text_id(&domain_id_hex)?);
        let slot = crate::whole(local_number)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| errors::invalid("expected a positive safe integer local number"))?;
        let bridge = Bridge::new(&self.host);
        let found = bridge
            .drive_js(|| {
                let index = Index::open(bridge.cas(), self.root).map_err(native)?;
                resolve(&index, domain, slot)
            })
            .await?;
        Ok(found.map_or(JsValue::NULL, |(id, cid)| local(domain, slot, id, cid)))
    }

    /// List directed relations, optionally filtered by subject ID and value's type tag.
    #[wasm_bindgen(js_name = listRelations, unchecked_return_type = "IndexedRelation[]")]
    pub async fn list_relations(
        &self,
        #[wasm_bindgen(unchecked_optional_param_type = "RelationListOptions")] options: Option<
            JsValue,
        >,
    ) -> Result<JsValue, JsValue> {
        let options = options.unwrap_or(JsValue::UNDEFINED);
        let limit = dasl::limit(&options, "limit", usize::MAX)?;
        let subject = dasl::text_option(&options, "subjectHex")?
            .as_deref()
            .map(text_id)
            .transpose()?;
        let kind = dasl::text_option(&options, "kind")?;
        let Some(root) = self.snapshot.relations.filter(|_| limit != 0) else {
            return Ok(Array::new().into());
        };
        let start = subject.as_ref().map(|id| id.as_bytes().as_slice());
        let end = start.and_then(prefix_end);
        let bridge = Bridge::new(&self.host);
        let tree = LexiconTree::open(bridge.cas(), root);
        let rows = bridge
            .drive_js(|| {
                let index = Index::open(bridge.cas(), self.root).map_err(native)?;
                let mut rows = Vec::new();
                for row in tree.range(bounds(start, end.as_deref())).map_err(native)? {
                    let (key, link) = row.map_err(native)?;
                    let (subject, object) = key
                        .split_at_checked(32)
                        .ok_or_else(|| errors::invalid("invalid relation key"))?;
                    let (subject, object) = (ObjectId(id(subject)?), ObjectId(id(object)?));
                    let Value::Link(cid) = link else {
                        return Err(errors::invalid("invalid relation value link"));
                    };
                    let value = index
                        .relation(subject, object)
                        .map_err(native)?
                        .ok_or_else(|| errors::invalid("missing relation"))?;
                    if kind
                        .as_deref()
                        .is_none_or(|kind| relation_kind(&value) == Some(kind))
                    {
                        rows.push((subject, object, cid, value));
                        if rows.len() == limit {
                            break;
                        }
                    }
                }
                Ok(rows)
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|(subject, object, cid, value)| {
                JsValue::from(dasl::object([
                    ("subjectId", subject.0.to_string().into()),
                    ("objectId", object.0.to_string().into()),
                    ("cid", cid.to_string().into()),
                    (
                        "kind",
                        relation_kind(&value).map_or(JsValue::NULL, JsValue::from),
                    ),
                    ("value", dasl::to_js(&value)),
                ]))
            })
            .collect::<Array>()
            .into())
    }

    /// Summarize a typed assembly or assembly claim from verified bytes.
    #[wasm_bindgen(js_name = inspectAssembly, unchecked_return_type = "AssemblyInspection")]
    pub async fn inspect_assembly(&self, cid: String) -> Result<JsValue, JsValue> {
        let cas = Cas(self.host.clone());
        let cid = crate::key(&cid)?;
        let value = records::decode(&records::block(&cas, &cid).await?)?;
        let tag = records::tag(&value)
            .filter(|tag| !tag.is_empty())
            .ok_or_else(|| errors::invalid("expected a typed assembly record"))?;
        let Value::Map(fields) = &value else {
            unreachable!()
        };
        let roles = Object::new();
        let mut metadata = BTreeMap::new();
        let is_claim = tag == "vc.cov.assembly.claim.v1";
        for (key, item) in fields {
            if key == "$type" {
                continue;
            }
            let links = dasl::links(item);
            if !is_claim && links.length() > 0 {
                dasl::set(&roles, key, &links.into());
            } else {
                metadata.insert(key.clone(), item.clone());
            }
        }
        let profile = if is_claim {
            records::field(&value, "profile_version").map_or(JsValue::NULL, dasl::to_js)
        } else {
            tag.into()
        };
        let result = dasl::object([
            ("cid", cid.to_string().into()),
            ("profile", profile),
            ("typeTag", tag.into()),
            ("links", dasl::links(&value).into()),
            ("metadata", dasl::to_js(&Value::Map(metadata))),
            ("roles", roles.into()),
        ]);
        if is_claim {
            dasl::set(&result, "claim", &records::claim(&value)?);
        }
        Ok(result.into())
    }
}

fn relation_kind(value: &Value) -> Option<&str> {
    records::tag(value).or_else(|| match records::field(value, "kind") {
        Some(Value::String(kind)) => Some(kind),
        _ => None,
    })
}

fn resolve(
    index: &Index,
    domain: DomainId,
    number: NonZeroU64,
) -> Result<Option<(ObjectId, Cid<Bdasl>)>, JsValue> {
    let Some(id) = index.identify(domain, number).map_err(native)? else {
        return Ok(None);
    };
    let cid = index
        .content_cid(id)
        .map_err(native)?
        .ok_or_else(|| errors::invalid("missing object binding"))?;
    Ok(Some((id, cid)))
}

fn domain_ids(tree: &LexiconTree, limit: usize) -> Result<Vec<DomainId>, JsValue> {
    let mut domains = Vec::new();
    let mut start = None;
    while domains.len() < limit {
        let Some(row) = tree
            .range(bounds(start.as_deref(), None))
            .map_err(native)?
            .next()
        else {
            break;
        };
        let (key, counter) = row.map_err(native)?;
        let Some((0, raw)) = key.split_last() else {
            return Err(errors::invalid("missing domain counter"));
        };
        let domain = id(raw)?;
        let Value::Bytes(counter) = counter else {
            return Err(errors::invalid("invalid domain counter"));
        };
        slot(&counter)?;
        domains.push(DomainId(domain));
        start = prefix_end(raw);
        if start.is_none() {
            break;
        }
    }
    Ok(domains)
}
