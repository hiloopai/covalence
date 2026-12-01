use crate::{Domain, Error, Event, Export, bad};
use serde_json::Value;
/// A declaration and the structural Lean names mentioned by its type and value.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Dependencies {
    /// Name segments, preserving string versus numeric components.
    pub name: Vec<Value>,
    /// The Lean-NDJSON declaration tag, including inductive member tags.
    pub kind: String,
    /// Names referenced by the declaration type.
    pub type_refs: Vec<Vec<Value>>,
    /// Names referenced by the value or recursor rule right-hand sides.
    pub value_refs: Vec<Vec<Value>>,
}
impl Export {
    /// Extract declaration dependencies with an explicit expression-visit budget.
    ///
    /// Names retain structural segments. NDJSON does not identify each
    /// declaration's source module, so module ownership needs a separate map.
    pub fn dependencies(&self, max_visits: usize) -> Result<Vec<Dependencies>, Error> {
        let mut names = vec![Vec::new()];
        let mut exprs = Vec::new();
        let mut declarations = Vec::new();
        for event in &self.events {
            match event.defines {
                Some((Domain::Name, _)) => {
                    let tag = if event.value.get("str").is_some() {
                        "str"
                    } else {
                        "num"
                    };
                    let n = &event.value[tag];
                    let mut name = names[n["pre"].as_u64().unwrap() as usize].clone();
                    let part = if tag == "str" {
                        n.get("str").filter(|x| x.is_string())
                    } else {
                        n.get("i").filter(|x| x.as_u64().is_some())
                    }
                    .ok_or_else(|| bad("malformed name segment"))?;
                    name.push(part.clone());
                    names.push(name);
                }
                Some((Domain::Expr, _)) => exprs.push(event),
                Some((Domain::Level, _)) => {}
                None => {
                    if event.value.get("meta").is_some() {
                        continue;
                    }
                    let (tag, node) = event.value.as_object().unwrap().iter().next().unwrap();
                    if tag == "inductive" {
                        for group in ["types", "ctors", "recs"] {
                            for item in node[group].as_array().unwrap() {
                                declarations.push((group, item));
                            }
                        }
                    } else {
                        declarations.push((tag.as_str(), node));
                    }
                }
            }
        }
        let mut budget = max_visits;
        let mut out = Vec::new();
        for (kind, node) in declarations {
            let name = node["name"]
                .as_u64()
                .and_then(|i| names.get(i as usize))
                .ok_or_else(|| bad("missing declaration name"))?
                .clone();
            let mut ty = Vec::new();
            let mut val = Vec::new();
            if let Some(i) = node.get("type").and_then(Value::as_u64) {
                ty.push(i as usize);
            }
            if let Some(i) = node.get("value").and_then(Value::as_u64) {
                val.push(i as usize);
            }
            if let Some(rules) = node.get("rules").and_then(Value::as_array) {
                for r in rules {
                    val.push(
                        r["rhs"]
                            .as_u64()
                            .ok_or_else(|| bad("missing rule expression"))?
                            as usize,
                    );
                }
            }
            let type_refs = expression_refs(&exprs, &names, ty, &mut budget)?;
            let value_refs = expression_refs(&exprs, &names, val, &mut budget)?;
            out.push(Dependencies {
                name,
                kind: kind.into(),
                type_refs,
                value_refs,
            });
        }
        Ok(out)
    }
}
fn expression_refs(
    exprs: &[&Event],
    names: &[Vec<Value>],
    mut stack: Vec<usize>,
    budget: &mut usize,
) -> Result<Vec<Vec<Value>>, Error> {
    let mut seen = std::collections::BTreeSet::new();
    let mut found = std::collections::BTreeSet::new();
    while let Some(i) = stack.pop() {
        if !seen.insert(i) {
            continue;
        }
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| bad("expression visit budget exceeded"))?;
        let e = exprs.get(i).ok_or_else(|| bad("missing expression"))?;
        if let Some(c) = e.value.get("const") {
            found.insert(c["name"].as_u64().unwrap() as usize);
        }
        for (p, d) in &e.refs {
            if *d == Domain::Expr {
                stack.push(e.value.pointer(p).unwrap().as_u64().unwrap() as usize);
            }
        }
    }
    Ok(found.into_iter().map(|i| names[i].clone()).collect())
}
