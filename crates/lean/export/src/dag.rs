use crate::{Domain, Error, Export, Limits, bad};
use covalence_lib_dasl::Value as DagValue;
use serde_json::Value;
use std::collections::BTreeMap;

impl Export {
    /// Build a DRISL DAG whose links replace table references.
    pub fn to_dag(&self) -> Result<Dag, Error> {
        let mut blocks = BTreeMap::new();
        let mut tables: [Vec<DagValue>; 3] = Default::default();
        for (i, tag) in ["anonymous-name", "zero-level"].into_iter().enumerate() {
            let node = DagValue::Map(BTreeMap::from([(
                "schema".into(),
                DagValue::String(format!("covalence.lean.{tag}.v1")),
            )]));
            let cid = node.cid().map_err(|e| bad(e.to_string()))?;
            blocks.insert(cid.to_string(), node);
            tables[i].push(DagValue::Link(cid));
        }
        let mut order = Vec::new();
        for event in &self.events {
            let mut payload = event.value.clone();
            if let Some((d, _)) = event.defines {
                payload.as_object_mut().unwrap().remove(match d {
                    Domain::Name => "in",
                    Domain::Level => "il",
                    Domain::Expr => "ie",
                });
            }
            // JSON pointers remain stable after removing only the top-level ID.
            let mut dag = json_to_dag(&payload)?;
            for (pointer, domain) in &event.refs {
                let id = event.value.pointer(pointer).unwrap().as_u64().unwrap() as usize;
                replace(&mut dag, pointer, &tables[domain.index()][id])?;
            }
            let node = DagValue::Map(BTreeMap::from([
                (
                    "schema".into(),
                    DagValue::String("covalence.lean.event.v1".into()),
                ),
                ("payload".into(), dag),
            ]));
            let cid = node.cid().map_err(|e| bad(e.to_string()))?;
            blocks.insert(cid.to_string(), node);
            let link = DagValue::Link(cid);
            if let Some((domain, _)) = event.defines {
                tables[domain.index()].push(link.clone());
            }
            // Domain tags make reconstruction independent of event-shape guessing.
            order.push(DagValue::Map(BTreeMap::from([
                ("event".into(), link),
                (
                    "domain".into(),
                    DagValue::String(
                        match event.defines {
                            Some((Domain::Name, _)) => "name",
                            Some((Domain::Level, _)) => "level",
                            Some((Domain::Expr, _)) => "expr",
                            None => "none",
                        }
                        .into(),
                    ),
                ),
            ])));
        }
        let root = DagValue::Map(BTreeMap::from([
            (
                "schema".into(),
                DagValue::String("covalence.lean.export.v1".into()),
            ),
            ("events".into(), DagValue::List(order)),
        ]));
        let cid = root.cid().map_err(|e| bad(e.to_string()))?;
        blocks.insert(cid.to_string(), root);
        Ok(Dag {
            root: cid.to_string(),
            blocks,
            ndjson: self.to_ndjson(),
        })
    }
}
/// A canonical linked export and its DRISL blocks.
///
/// The builder and portable decoder both retain a validated NDJSON stream for
/// re-emission. All supplied block CIDs are verified during portable decoding.
pub struct Dag {
    /// CID of the ordered export manifest.
    root: String,
    /// DRISL values indexed by their CID strings.
    blocks: BTreeMap<String, DagValue>,
    ndjson: Vec<u8>,
}
impl Dag {
    /// Return the CID of the export manifest.
    pub fn root(&self) -> &str {
        &self.root
    }
    /// Return canonical event CIDs in source event order.
    pub fn event_cids(
        &self,
    ) -> impl Iterator<Item = &covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>> {
        let DagValue::Map(manifest) = &self.blocks[&self.root] else {
            unreachable!("validated manifest map")
        };
        let DagValue::List(events) = &manifest["events"] else {
            unreachable!("validated event list")
        };
        events.iter().map(|entry| {
            let DagValue::Map(entry) = entry else {
                unreachable!("validated event entry")
            };
            let DagValue::Link(cid) = &entry["event"] else {
                unreachable!("validated event link")
            };
            cid
        })
    }
    /// Return the verified content-addressed DRISL values.
    pub fn blocks(&self) -> &BTreeMap<String, DagValue> {
        &self.blocks
    }
    /// Resolve a portable manifest, verifying block CIDs and input budgets.
    pub fn from_blocks(
        root: String,
        blocks: BTreeMap<String, DagValue>,
        limits: Limits,
    ) -> Result<Self, Error> {
        let mut total = 0usize;
        for (key, value) in &blocks {
            let bytes = value.encode().map_err(|e| bad(e.to_string()))?;
            total = total
                .checked_add(bytes.len())
                .ok_or_else(|| bad("block byte overflow"))?;
            if total > limits.bytes {
                return Err(bad("DAG exceeds byte budget"));
            }
            if value.cid().map_err(|e| bad(e.to_string()))?.to_string() != *key {
                return Err(bad("block CID mismatch"));
            }
        }
        let ndjson = Self::resolve(&root, &blocks, limits)?.to_ndjson();
        Ok(Self {
            root,
            blocks,
            ndjson,
        })
    }

    /// Resolve blocks after their names and encoded byte budget have been checked.
    pub(crate) fn resolve(
        root: &str,
        blocks: &BTreeMap<String, DagValue>,
        limits: Limits,
    ) -> Result<Export, Error> {
        let manifest = blocks.get(root).ok_or_else(|| bad("missing manifest"))?;
        let DagValue::Map(m) = manifest else {
            return Err(bad("manifest must be a map"));
        };
        if m.get("schema") != Some(&DagValue::String("covalence.lean.export.v1".into())) {
            return Err(bad("unsupported DAG schema"));
        }
        let Some(DagValue::List(order)) = m.get("events") else {
            return Err(bad("missing event order"));
        };
        if order.len() > limits.events {
            return Err(bad("DAG exceeds event budget"));
        }
        let mut ids = BTreeMap::new();
        for (tag, domain) in [
            ("anonymous-name", Domain::Name),
            ("zero-level", Domain::Level),
        ] {
            let node = DagValue::Map(BTreeMap::from([(
                "schema".into(),
                DagValue::String(format!("covalence.lean.{tag}.v1")),
            )]));
            ids.insert(
                node.cid().map_err(|e| bad(e.to_string()))?.to_string(),
                (domain, 0u64),
            );
        }
        let mut counts = [1u64, 1, 0];
        let mut values = Vec::new();
        let mut decoded_bytes = 0usize;
        for entry in order {
            let DagValue::Map(e) = entry else {
                return Err(bad("invalid manifest event"));
            };
            let Some(DagValue::Link(cid)) = e.get("event") else {
                return Err(bad("missing event link"));
            };
            let DagValue::Map(node) = blocks
                .get(&cid.to_string())
                .ok_or_else(|| bad("missing event block"))?
            else {
                return Err(bad("invalid event block"));
            };
            if node.get("schema") != Some(&DagValue::String("covalence.lean.event.v1".into())) {
                return Err(bad("unsupported event schema"));
            }
            let mut value = dag_to_json(
                node.get("payload").ok_or_else(|| bad("missing payload"))?,
                &ids,
                0,
            )?;
            let domain = match e.get("domain") {
                Some(DagValue::String(s)) => match s.as_str() {
                    "name" => Some(Domain::Name),
                    "level" => Some(Domain::Level),
                    "expr" => Some(Domain::Expr),
                    "none" => None,
                    _ => return Err(bad("unknown event domain")),
                },
                _ => return Err(bad("missing domain")),
            };
            if let Some(d) = domain {
                let id = counts[d.index()];
                counts[d.index()] += 1;
                value
                    .as_object_mut()
                    .ok_or_else(|| bad("invalid event payload"))?
                    .insert(
                        match d {
                            Domain::Name => "in",
                            Domain::Level => "il",
                            Domain::Expr => "ie",
                        }
                        .into(),
                        Value::from(id),
                    );
                ids.entry(cid.to_string()).or_insert((d, id));
            }
            let line_len = serde_json::to_vec(&value)
                .map_err(|error| bad(error.to_string()))?
                .len();
            decoded_bytes = decoded_bytes
                .checked_add(line_len)
                .and_then(|size| size.checked_add(1))
                .ok_or_else(|| bad("decoded stream byte overflow"))?;
            if line_len > limits.line_bytes || decoded_bytes > limits.bytes {
                return Err(bad("decoded stream exceeds budget"));
            }
            values.push(value);
        }
        let export = Export::from_events(values)?;
        if export.to_dag()?.root() != root {
            return Err(bad("noncanonical or domain-inconsistent export DAG"));
        }
        Ok(export)
    }

    /// Serialize the validated stream from which this DAG was built.
    pub fn to_ndjson(&self) -> &[u8] {
        &self.ndjson
    }
}
fn json_to_dag(v: &Value) -> Result<DagValue, Error> {
    Ok(match v {
        Value::Null => DagValue::Null,
        Value::Bool(b) => DagValue::Bool(*b),
        Value::String(s) => DagValue::String(s.clone()),
        Value::Number(n) => DagValue::Integer(
            n.as_i64()
                .ok_or_else(|| bad("DAG integers must fit signed 64 bits"))?,
        ),
        Value::Array(a) => DagValue::List(a.iter().map(json_to_dag).collect::<Result<_, _>>()?),
        Value::Object(m) => DagValue::Map(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), json_to_dag(v)?)))
                .collect::<Result<_, Error>>()?,
        ),
    })
}
fn replace(v: &mut DagValue, path: &str, link: &DagValue) -> Result<(), Error> {
    let mut parts = path
        .strip_prefix('/')
        .ok_or_else(|| bad("bad reference pointer"))?
        .split('/')
        .peekable();
    let mut current = v;
    while let Some(p) = parts.next() {
        current = match current {
            DagValue::Map(m) => m.get_mut(p),
            DagValue::List(a) => p.parse::<usize>().ok().and_then(|i| a.get_mut(i)),
            _ => None,
        }
        .ok_or_else(|| bad("missing reference slot"))?;
        if parts.peek().is_none() {
            *current = link.clone();
            return Ok(());
        }
    }
    Err(bad("empty reference pointer"))
}
fn dag_to_json(
    value: &DagValue,
    ids: &BTreeMap<String, (Domain, u64)>,
    depth: usize,
) -> Result<Value, Error> {
    if depth > 128 {
        return Err(bad("DAG payload nesting exceeds budget"));
    }
    Ok(match value {
        DagValue::Null => Value::Null,
        DagValue::Bool(b) => Value::Bool(*b),
        DagValue::Integer(i) => Value::from(*i),
        DagValue::String(s) => Value::String(s.clone()),
        DagValue::Link(cid) => Value::from(
            ids.get(&cid.to_string())
                .ok_or_else(|| bad("forward or unresolved DAG link"))?
                .1,
        ),
        DagValue::List(a) => Value::Array(
            a.iter()
                .map(|v| dag_to_json(v, ids, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        DagValue::Map(m) => Value::Object(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), dag_to_json(v, ids, depth + 1)?)))
                .collect::<Result<_, Error>>()?,
        ),
        _ => return Err(bad("unexpected bytes in export DAG")),
    })
}
