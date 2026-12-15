use covalence_cas_object_index::assembly::AssemblyClaim;
use covalence_cas_prolly::LexiconTree;
use covalence_cas_trait::AsyncGet;
use covalence_lib_cid::{Bdasl, Cid, Format, Git};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use js_sys::{Array, Object};
use wasm_bindgen::prelude::*;

use crate::{Cas, bridge::Bridge, dasl, errors, object_index::hex, prolly};

const GIT: &str = "vc.cov.git.repo.v1";
const CALLGRAPH: &str = "vc.cov.sqlite.callgraph.v1";
const TASKGRAPH: &str = "vc.cov.sqlite.taskgraph.v1";
const CLAIM: &str = "vc.cov.assembly.claim.v1";

#[wasm_bindgen(typescript_custom_section)]
const RECORDS: &str = r#"
export interface CasRecordBase { cid: string; byteLength: number; links: string[] }
export interface DrislRecord extends CasRecordBase {
  typeTag: string | null;
  value: DaslValue;
  decodeProfile: "bdasl" | "lenient";
}
export interface GitRepoFields {
  format: "sha1" | "sha256"; head: string; refsCid: string; objectsCid: string;
}
export interface SqliteCallgraphFields {
  treeCid: string; assemblyCid: string; sqliteCid: string; functionsCid: string;
}
export interface SqliteTaskgraphFields {
  treeCid: string; assemblyCid: string; callgraphCid: string; tasksCid: string;
}
export interface AssemblyClaimDetails {
  assemblyRoot: string; profileVersion: string; ruleId: string; ruleVersion: string;
  contextCut: string; conclusion: DaslValue; evidence: string[]; childClaims: string[];
}
export type CasRecord =
  | (CasRecordBase & { kind: "raw"; typeTag: null; value?: never })
  | (DrislRecord & { kind: "object-index" | "prolly-leaf" | "prolly-branch" | "drisl" })
  | (DrislRecord & { kind: "assembly-claim"; claim: AssemblyClaimDetails })
  | (DrislRecord & { kind: "git-repo" } & GitRepoFields)
  | (DrislRecord & { kind: "sqlite-callgraph" } & SqliteCallgraphFields)
  | (DrislRecord & { kind: "sqlite-taskgraph" } & SqliteTaskgraphFields);
export interface GitRepoOptions { maxRefs?: number; maxObjects?: number }
export interface GitRef { name: string; oid: string; gitCid: string }
export interface GitObject { oid: string; gitCid: string; kind: "commit" | "tree" | "blob" | "tag"; size: number; rawCid: string }
export interface GitRepoProjection extends GitRepoFields {
  root: string; refs: GitRef[]; objects: GitObject[]; truncatedRefs: boolean; truncatedObjects: boolean;
}
export interface SqliteGraphOptions { limit?: number }
export type SqliteGraph = (
  | ({ kind: "sqlite-callgraph" } & SqliteCallgraphFields)
  | ({ kind: "sqlite-taskgraph" } & SqliteTaskgraphFields)
) & { root: string; entryCount: number; entries: ProllyEntry[]; truncated: boolean; links: string[] };
"#;

pub(crate) fn tag(value: &Value) -> Option<&str> {
    match field(value, "$type") {
        Some(Value::String(tag)) => Some(tag),
        _ => None,
    }
}

pub(crate) fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    match value {
        Value::Map(fields) => fields.get(name),
        _ => None,
    }
}

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str, JsValue> {
    match field(value, name) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(errors::invalid(&format!("expected string field {name}"))),
    }
}

pub(crate) fn link(value: &Value, name: &str) -> Result<Cid<Bdasl>, JsValue> {
    match field(value, name) {
        Some(Value::Link(cid)) => Ok(*cid),
        _ => Err(errors::invalid(&format!("expected link field {name}"))),
    }
}

pub(crate) async fn block(cas: &Cas, cid: &Cid) -> Result<Bytes, JsValue> {
    cas.blocks
        .aget(cid)
        .await
        .map_err(errors::cas)?
        .ok_or_else(|| {
            errors::error(
                errors::Code::Store,
                &format!("missing CAS block {cid}"),
                None,
            )
        })
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Value, JsValue> {
    Value::decode_with_profile(bytes, DecodeProfile::Bdasl)
        .map_err(|error| errors::invalid(&error.to_string()))
}

pub(crate) fn claim(value: &Value) -> Result<JsValue, JsValue> {
    let claim = AssemblyClaim::from_value(value.clone())
        .map_err(|error| errors::invalid(&error.to_string()))?;
    let links = |cids: Vec<Cid<Bdasl>>| {
        cids.into_iter()
            .map(|cid| JsValue::from(cid.to_string()))
            .collect::<Array>()
    };
    Ok(dasl::object([
        ("assemblyRoot", claim.assembly_root.to_string().into()),
        ("profileVersion", claim.profile_version.into()),
        ("ruleId", claim.rule_id.into()),
        ("ruleVersion", claim.rule_version.into()),
        ("contextCut", claim.context_cut.to_string().into()),
        ("conclusion", dasl::to_js(&claim.conclusion)),
        ("evidence", links(claim.evidence).into()),
        ("childClaims", links(claim.child_claims).into()),
    ])
    .into())
}

struct GitRepo<'a> {
    format: &'a str,
    head: &'a str,
    refs: Cid<Bdasl>,
    objects: Cid<Bdasl>,
}

impl<'a> GitRepo<'a> {
    fn parse(value: &'a Value) -> Result<Self, JsValue> {
        if tag(value) != Some(GIT) {
            return Err(errors::invalid("expected a Git repository record"));
        }
        let format = text(value, "format")?;
        if !matches!(format, "sha1" | "sha256") {
            return Err(errors::invalid("invalid Git object format"));
        }
        Ok(Self {
            format,
            head: text(value, "head")?,
            refs: link(value, "refs")?,
            objects: link(value, "objects")?,
        })
    }

    fn fields(&self, result: &Object) {
        for (field, value) in [
            ("format", self.format.into()),
            ("head", self.head.into()),
            ("refsCid", self.refs.to_string().into()),
            ("objectsCid", self.objects.to_string().into()),
        ] {
            dasl::set(result, field, &value);
        }
    }

    fn id(&self, value: &Value) -> Result<Cid<Git>, JsValue> {
        let Value::Bytes(bytes) = value else {
            return Err(errors::invalid("expected binary Git CID"));
        };
        let cid = Cid::<Git>::from_bytes(bytes).map_err(errors::cid)?;
        let expected = if self.format == "sha1" {
            Format::GIT_SHA1
        } else {
            Format::GIT_SHA256
        };
        if cid.format() != expected {
            return Err(errors::invalid("Git CID uses a different object format"));
        }
        Ok(cid)
    }

    fn reference(&self, row: &[Value]) -> Result<JsValue, JsValue> {
        let [Value::String(name), id] = row else {
            return Err(errors::invalid("invalid Git ref row"));
        };
        let id = self.id(id)?;
        Ok(dasl::object([
            ("name", name.as_str().into()),
            ("oid", hex(id.digest()).into()),
            ("gitCid", id.to_string().into()),
        ])
        .into())
    }

    fn object(&self, row: &[Value]) -> Result<JsValue, JsValue> {
        let [id, Value::List(fields)] = row else {
            return Err(errors::invalid("invalid Git object row"));
        };
        let [Value::String(kind), Value::Integer(size), Value::Link(raw)] = fields.as_slice()
        else {
            return Err(errors::invalid("invalid Git object fields"));
        };
        if !matches!(kind.as_str(), "commit" | "tree" | "blob" | "tag") || *size < 0 {
            return Err(errors::invalid("invalid Git object kind or size"));
        }
        let id = self.id(id)?;
        Ok(dasl::object([
            ("oid", hex(id.digest()).into()),
            ("gitCid", id.to_string().into()),
            ("kind", kind.as_str().into()),
            ("size", dasl::exact_number(*size as u64)?.into()),
            ("rawCid", raw.to_string().into()),
        ])
        .into())
    }
}

struct Graph {
    kind: &'static str,
    index: Cid<Bdasl>,
    fields: [(&'static str, Cid<Bdasl>); 4],
}

impl Graph {
    fn parse(value: &Value) -> Result<Self, JsValue> {
        let (kind, source, index, source_cid, index_cid) = match tag(value) {
            Some(CALLGRAPH) => (
                "sqlite-callgraph",
                "sqlite",
                "functions",
                "sqliteCid",
                "functionsCid",
            ),
            Some(TASKGRAPH) => (
                "sqlite-taskgraph",
                "callgraph",
                "tasks",
                "callgraphCid",
                "tasksCid",
            ),
            _ => return Err(errors::invalid("expected a SQLite graph record")),
        };
        let index = prolly::require_tree_cid(link(value, index)?)?;
        Ok(Self {
            kind,
            index,
            fields: [
                ("treeCid", link(value, "tree")?),
                ("assemblyCid", link(value, "assembly")?),
                (source_cid, link(value, source)?),
                (index_cid, index),
            ],
        })
    }

    fn fields(&self, result: &Object) {
        for (field, cid) in self.fields {
            dasl::set(result, field, &cid.to_string().into());
        }
    }
}

/// Inspect a verified CAS block and identify recognized DRISL record types.
#[wasm_bindgen(js_name = inspectCasRecord, unchecked_return_type = "CasRecord")]
pub async fn inspect_cas_record(cas: &Cas, cid: String) -> Result<JsValue, JsValue> {
    let cid = crate::key(&cid)?;
    let bytes = block(cas, &cid).await?;
    let result = dasl::object([
        ("cid", cid.to_string().into()),
        ("byteLength", (bytes.len() as f64).into()),
    ]);
    let decoded = Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)
        .map(|value| (value, "bdasl"))
        .or_else(|_| {
            Value::decode_with_profile(&bytes, DecodeProfile::Lenient)
                .map(|value| (value, "lenient"))
        });
    let Ok((value, profile)) = decoded else {
        dasl::set(&result, "kind", &"raw".into());
        dasl::set(&result, "typeTag", &JsValue::NULL);
        dasl::set(&result, "links", &Array::new().into());
        return Ok(result.into());
    };
    let tag = tag(&value);
    let kind = match tag {
        Some("vc.cov.object-index.v1" | "vc.cov.object-index.v2") => {
            crate::object_index::Snapshot::parse(&value)?;
            "object-index"
        }
        Some("vc.cov.prolly.leaf" | "vc.cov.prolly.branch") => {
            match prolly::decode_node(value.clone())? {
                covalence_cas_prolly::Node::Leaf(_) => "prolly-leaf",
                covalence_cas_prolly::Node::Branch(_) => "prolly-branch",
            }
        }
        Some(CLAIM) => {
            dasl::set(&result, "claim", &claim(&value)?);
            "assembly-claim"
        }
        Some(GIT) => {
            GitRepo::parse(&value)?.fields(&result);
            "git-repo"
        }
        Some(CALLGRAPH | TASKGRAPH) => {
            let graph = Graph::parse(&value)?;
            graph.fields(&result);
            graph.kind
        }
        _ => "drisl",
    };
    dasl::set(&result, "kind", &kind.into());
    dasl::set(
        &result,
        "typeTag",
        &tag.map_or(JsValue::NULL, JsValue::from),
    );
    dasl::set(&result, "decodeProfile", &profile.into());
    dasl::set(&result, "links", &dasl::links(&value).into());
    dasl::set(&result, "value", &dasl::to_js(&value));
    Ok(result.into())
}

async fn pages(
    cas: &Cas,
    root: Cid<Bdasl>,
    limit: usize,
    row: impl Fn(&[Value]) -> Result<JsValue, JsValue>,
) -> Result<(Array, bool), JsValue> {
    let result = Array::new();
    let mut pending = vec![(root, 0usize)];
    let mut fetched = 0;
    while let Some((cid, depth)) = pending.pop() {
        if fetched == 4096 || depth > 32 {
            return Err(errors::invalid("Git page traversal limit exceeded"));
        }
        fetched += 1;
        let Value::List(items) = decode(&block(cas, &cid.into()).await?)? else {
            return Err(errors::invalid("expected a Git index page"));
        };
        if items.len() > 256 || (depth != 0 && items.is_empty()) {
            return Err(errors::invalid("invalid Git index page size"));
        }
        if matches!(items.first(), Some(Value::Link(_))) {
            for item in items.into_iter().rev() {
                let Value::Link(cid) = item else {
                    return Err(errors::invalid("Git branch page must contain only links"));
                };
                pending.push((cid, depth + 1));
            }
        } else {
            for item in items {
                let Value::List(fields) = item else {
                    return Err(errors::invalid("Git leaf page must contain only rows"));
                };
                let item = row(&fields)?;
                if result.length() as usize == limit {
                    return Ok((result, true));
                }
                result.push(&item);
            }
        }
    }
    Ok((result, false))
}

/// Read ordered Git refs and object locations from a repository projection.
#[wasm_bindgen(js_name = readGitRepoProjection, unchecked_return_type = "GitRepoProjection")]
pub async fn read_git_repo_projection(
    cas: &Cas,
    root_cid: String,
    #[wasm_bindgen(unchecked_optional_param_type = "GitRepoOptions")] options: Option<JsValue>,
) -> Result<JsValue, JsValue> {
    let options = options.unwrap_or(JsValue::UNDEFINED);
    let max_refs = dasl::limit(&options, "maxRefs", usize::MAX)?;
    let max_objects = dasl::limit(&options, "maxObjects", usize::MAX)?;
    let root = crate::key(&root_cid)?;
    let value = decode(&block(cas, &root).await?)?;
    let repo = GitRepo::parse(&value)?;
    let (refs, truncated_refs) = pages(cas, repo.refs, max_refs, |row| repo.reference(row)).await?;
    let (objects, truncated_objects) =
        pages(cas, repo.objects, max_objects, |row| repo.object(row)).await?;
    let result = dasl::object([
        ("root", root.to_string().into()),
        ("refs", refs.into()),
        ("objects", objects.into()),
        ("truncatedRefs", truncated_refs.into()),
        ("truncatedObjects", truncated_objects.into()),
    ]);
    repo.fields(&result);
    Ok(result.into())
}

/// Read a SQLite graph descriptor and up to 256 entries by default.
#[wasm_bindgen(js_name = readSqliteGraph, unchecked_return_type = "SqliteGraph")]
pub async fn read_sqlite_graph(
    cas: &Cas,
    root_cid: String,
    #[wasm_bindgen(unchecked_optional_param_type = "SqliteGraphOptions")] options: Option<JsValue>,
) -> Result<JsValue, JsValue> {
    let limit = dasl::limit(&options.unwrap_or(JsValue::UNDEFINED), "limit", 256)?;
    let root = crate::key(&root_cid)?;
    let value = decode(&block(cas, &root).await?)?;
    let graph = Graph::parse(&value)?;
    let bridge = Bridge::new(cas);
    let map = LexiconTree::open(bridge.cas(), graph.index);
    let (count, entries) = bridge
        .drive(|| {
            let count = map.len()?;
            let entries = if limit == 0 {
                Vec::new()
            } else {
                map.range(..)?.take(limit).collect::<Result<Vec<_>, _>>()?
            };
            Ok::<_, covalence_cas_prolly::Error>((count, entries))
        })
        .await?;
    let count = dasl::exact_number(count)?;
    let entries = entries
        .iter()
        .map(|(key, value)| prolly::entry(key, value))
        .collect::<Array>();
    let result = dasl::object([
        ("root", root.to_string().into()),
        ("kind", graph.kind.into()),
        ("entryCount", count.into()),
        ("truncated", (f64::from(entries.length()) < count).into()),
        ("entries", entries.into()),
        ("links", dasl::links(&value).into()),
    ]);
    graph.fields(&result);
    Ok(result.into())
}
