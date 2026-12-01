use covalence_lean_export::{Domain, Event, Export};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value as Block;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

const QUOTIENT: [&str; 5] = ["Quot", "Quot.mk", "Quot.lift", "Quot.ind", "Eq"];
const MAX_VISITS: usize = 20_000_000;

/// An axiom authorized by its name and exact declaration closure.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllowedAxiom {
    /// The dotted Lean name used by the backend.
    pub name: String,
    /// The CID of the versioned DRISL axiom closure.
    pub closure_digest: String,
}

/// An export cannot be used to establish or apply an axiom policy.
#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("{message}"))]
pub struct AxiomError {
    message: String,
}

fn invalid(message: impl Into<String>) -> AxiomError {
    AxiomError {
        message: message.into(),
    }
}

impl AllowedAxiom {
    /// Derive an approval from a caller-trusted export.
    ///
    /// This checks structure and computes an identity. The caller establishes
    /// the authority of the reference export and its statements.
    pub fn from_trusted_export(export: &Export, name: &str) -> Result<Self, AxiomError> {
        let index = Index::new(export)?;
        let axiom = index
            .declarations
            .get(name)
            .copied()
            .filter(|&id| export.events()[id].json().get("axiom").is_some())
            .ok_or_else(|| invalid(format!("missing axiom {name}")))?;
        let mut budget = MAX_VISITS;
        Ok(Self {
            name: name.into(),
            closure_digest: index.digest(axiom, &index.event_cids()?, &mut budget)?,
        })
    }
}

#[cfg(feature = "nanoda")]
pub(crate) fn verify(export: &Export, allowed: &[AllowedAxiom]) -> Result<Vec<String>, AxiomError> {
    let index = Index::new(export)?;
    let mut approvals = BTreeMap::new();
    for entry in allowed {
        if approvals
            .insert(entry.name.as_str(), entry.closure_digest.as_str())
            .is_some()
        {
            return Err(invalid(format!(
                "duplicate axiom approval for {}",
                entry.name
            )));
        }
    }
    if index.axioms.is_empty() {
        return Ok(Vec::new());
    }
    for name in &index.axioms {
        if !approvals.contains_key(name.as_str()) {
            return Err(invalid(format!("axiom {name} is not authorized")));
        }
    }
    let cids = index.event_cids()?;
    let mut verified = Vec::new();
    let mut budget = MAX_VISITS;
    for name in &index.axioms {
        if approvals[name.as_str()] != index.digest(index.declarations[name], &cids, &mut budget)? {
            return Err(invalid(format!(
                "axiom {name} has a different declaration closure"
            )));
        }
        verified.push(name.clone());
    }
    Ok(verified)
}

struct Index<'a> {
    export: &'a Export,
    names: Vec<&'a Value>,
    expressions: Vec<usize>,
    declarations: BTreeMap<String, usize>,
    axioms: Vec<String>,
}

impl<'a> Index<'a> {
    fn new(export: &'a Export) -> Result<Self, AxiomError> {
        let mut index = Self {
            export,
            names: Vec::new(),
            expressions: Vec::new(),
            declarations: BTreeMap::new(),
            axioms: Vec::new(),
        };
        for (id, event) in export.events().iter().enumerate() {
            match event.definition() {
                Some((Domain::Expr, _)) => index.expressions.push(id),
                Some((Domain::Name, _)) => index.names.push(event.json()),
                _ => {}
            }
        }
        for (id, event) in export.events().iter().enumerate() {
            let json = event.json();
            if event.definition().is_some() || json.get("meta").is_some() {
                continue;
            }
            if let Some(group) = json.get("inductive") {
                for key in ["types", "ctors", "recs"] {
                    for member in group[key]
                        .as_array()
                        .ok_or_else(|| invalid("invalid inductive bundle"))?
                    {
                        index.declare(&member["name"], id)?;
                    }
                }
            } else {
                let (_, decl) = json
                    .as_object()
                    .and_then(|m| m.iter().next())
                    .ok_or_else(|| invalid("invalid declaration event"))?;
                let name = index.declare(&decl["name"], id)?;
                if json.get("axiom").is_some() {
                    if decl["isUnsafe"].as_bool() != Some(false) {
                        return Err(invalid(format!("axiom {name} requires isUnsafe: false")));
                    }
                    index.axioms.push(name);
                }
            }
        }
        Ok(index)
    }

    fn declare(&mut self, id: &Value, event: usize) -> Result<String, AxiomError> {
        let name = self.name(id)?;
        if self.declarations.insert(name.clone(), event).is_some() {
            return Err(invalid(format!("duplicate declaration {name}")));
        }
        Ok(name)
    }

    fn name(&self, value: &Value) -> Result<String, AxiomError> {
        let mut id = table_index(value)?;
        let mut segments = Vec::new();
        let mut bytes = 0usize;
        while id != 0 {
            let event = self
                .names
                .get(id - 1)
                .ok_or_else(|| invalid("missing name table entry"))?;
            let (node, segment) = if let Some(node) = event.get("str") {
                let s = node["str"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty() && !s.contains('.') && !s.bytes().all(|b| b.is_ascii_digit())
                    })
                    .ok_or_else(|| invalid("ambiguous rendered declaration name"))?;
                (node, s.to_owned())
            } else {
                let node = &event["num"];
                let n = node["i"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| invalid("invalid numeric declaration name component"))?;
                (node, n.to_string())
            };
            bytes = bytes.saturating_add(segment.len()).saturating_add(1);
            if bytes > 16 * 1024 || segments.len() >= 256 {
                return Err(invalid("declaration name exceeds the preflight budget"));
            }
            segments.push(segment);
            id = table_index(&node["pre"])?;
        }
        if segments.is_empty() {
            return Err(invalid("anonymous declaration name"));
        }
        segments.reverse();
        Ok(segments.join("."))
    }

    fn event_cids(&self) -> Result<Vec<Cid<Bdasl>>, AxiomError> {
        let dag = self.export.to_dag().map_err(|e| invalid(e.to_string()))?;
        Ok(dag.event_cids().copied().collect())
    }

    fn digest(
        &self,
        root: usize,
        cids: &[Cid<Bdasl>],
        budget: &mut usize,
    ) -> Result<String, AxiomError> {
        let events = self.export.events();
        let mut stack = vec![root];
        let mut visited = HashSet::new();
        let mut declarations = BTreeSet::new();
        while let Some(id) = stack.pop() {
            *budget = budget
                .checked_sub(1)
                .ok_or_else(|| invalid("axiom closure exceeds the visit budget"))?;
            if !visited.insert(id) {
                continue;
            }
            let event = &events[id];
            let json = event.json();
            if event.definition().is_none() {
                declarations.insert(cids[id]);
                if json.get("quot").is_some() {
                    for name in QUOTIENT {
                        self.push_declaration(name, &mut stack)?;
                    }
                }
            }
            for (pointer, domain) in event.references() {
                let value = json
                    .pointer(pointer)
                    .ok_or_else(|| invalid("missing event reference"))?;
                if *domain == Domain::Expr {
                    let expression = self
                        .expressions
                        .get(table_index(value)?)
                        .ok_or_else(|| invalid("missing closure expression"))?;
                    stack.push(*expression);
                } else if *domain == Domain::Name && is_declaration_reference(event, pointer) {
                    self.push_declaration(&self.name(value)?, &mut stack)?;
                }
            }
        }

        Block::Map(BTreeMap::from([
            (
                "schema".into(),
                Block::String("covalence.lean.axiom-closure.v1".into()),
            ),
            ("axiom".into(), Block::Link(cids[root])),
            (
                "declarations".into(),
                Block::List(declarations.into_iter().map(Block::Link).collect()),
            ),
        ]))
        .cid()
        .map(|cid| cid.to_string())
        .map_err(|e| invalid(e.to_string()))
    }

    fn push_declaration(&self, name: &str, stack: &mut Vec<usize>) -> Result<(), AxiomError> {
        stack.push(
            *self.declarations.get(name).ok_or_else(|| {
                invalid(format!("unresolved declaration {name} in axiom closure"))
            })?,
        );
        Ok(())
    }
}

fn table_index(value: &Value) -> Result<usize, AxiomError> {
    value
        .as_u64()
        .and_then(|id| usize::try_from(id).ok())
        .ok_or_else(|| invalid("invalid table reference"))
}

fn is_declaration_reference(event: &Event, pointer: &str) -> bool {
    matches!(pointer, "/const/name" | "/proj/typeName")
        || (event.definition().is_none()
            && pointer
                .split('/')
                .any(|field| matches!(field, "all" | "ctors" | "induct" | "ctor"))
            && !pointer.ends_with("/name")
            && !pointer.contains("/levelParams/"))
}
