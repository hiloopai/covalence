//! Small proof sheet shell over the same checked certificate authority.
use crate::{Json, Result, invalid, receipt};
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Receipt};
use covalence_math_bytes as bytes;
use covalence_math_hol as hol;
use covalence_math_list as lists;
use covalence_wasm_runtime::{self as host, NamedProof};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

pub struct LogicShell {
    session: KernelSession,
    mode: String,
    steps: Vec<Json>,
    named: BTreeMap<String, Receipt>,
    index: Option<String>,
}
impl Default for LogicShell {
    fn default() -> Self {
        Self {
            session: KernelSession::new(Arc::new(MemoryCas::default())),
            mode: "hol".into(),
            steps: vec![],
            named: BTreeMap::new(),
            index: None,
        }
    }
}
impl LogicShell {
    fn infer(&mut self, step: &Json) -> Result<String> {
        let checked = self.session.submit_json(&step.to_string())?;
        let label = step["$type"]
            .as_str()
            .unwrap_or("checked inference")
            .trim_start_matches("vc.cov.proof#");
        self.steps
            .push(json!({"label":label,"receipt":receipt(&checked)?}));
        Ok(checked.proof.to_string())
    }
    pub fn start(&mut self, mode: &str) -> Result<Json> {
        if !matches!(mode, "hol" | "propositional" | "lists") {
            return Err(invalid("unknown logic mode"));
        }
        let mut next = Self {
            mode: mode.into(),
            ..Self::default()
        };
        if mode == "lists" {
            covalence_math_nat::StandardDefinitions::install(|text| {
                next.session.define_json(text).map(|cid| cid.to_string())
            })
            .map_err(|error| invalid(error.to_string()))?;
            bytes::prove_subtype(|text| next.infer(&serde_json::from_str(text)?))?;
        }
        let mut infer = |text: &str| next.infer(&serde_json::from_str(text)?);
        let proofs = if mode == "propositional" {
            hol::prove_propositional(&mut infer)?
        } else if mode == "lists" {
            lists::run_library(&mut infer)?
        } else {
            hol::run_library(&mut infer)?
        };
        let checked = host::check_named_proofs(
            &mut next.session,
            proofs
                .into_iter()
                .map(|p| NamedProof {
                    name: p.name,
                    proof: p.proof,
                })
                .collect(),
            256,
        )?;
        next.named = checked.entries;
        next.index = Some(checked.index.to_string());
        let snapshot = next.snapshot()?;
        *self = next;
        Ok(snapshot)
    }
    pub fn snapshot(&self) -> Result<Json> {
        let named = self
            .named
            .iter()
            .map(|(name, r)| Ok(json!({"name":name,"receipt":receipt(r)?})))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"mode":self.mode,"steps":self.steps,"theorems":named,"index":self.index}))
    }
    /// Commands are certificate-writing conveniences. Step numbers refer only
    /// to already checked results; the host replays their CIDs again as premises.
    pub fn command(&mut self, command: &str) -> Result<Json> {
        if self.mode == "lists" {
            let step = list_command(command)?;
            self.infer(&step)?;
            return self.snapshot();
        }
        let words = command.split_whitespace().collect::<Vec<_>>();
        let premise = |number: &str| -> Result<Json> {
            let index = number
                .parse::<usize>()
                .map_err(|_| invalid("step must be a number"))?;
            let proof = self
                .steps
                .get(index)
                .and_then(|s| s["receipt"]["proof"].as_str())
                .ok_or_else(|| invalid("unknown checked step"))?;
            Ok(json!({"$link":proof}))
        };
        let step = match words.as_slice() {
            ["assume", name] => {
                json!({"$type":"vc.cov.proof#id","term":hol::variable(name,&hol::bool_type())})
            }
            ["truth"] => json!({"$type":"vc.cov.proof#truth"}),
            ["refl", name] => {
                json!({"$type":"vc.cov.proof#eqRefl","term":hol::variable(name,&hol::nat_type())})
            }
            ["symm", n] => json!({"$type":"vc.cov.proof#eqSymm","premise":premise(n)?}),
            ["trans", a, b] => {
                json!({"$type":"vc.cov.proof#eqTrans","left":premise(a)?,"right":premise(b)?})
            }
            ["project", n, i] => {
                json!({"$type":"vc.cov.proof#allElim","premise":premise(n)?,"index":i.parse::<usize>().map_err(|_| invalid("projection must be a number"))?})
            }
            ["forall", n, name] => {
                json!({"$type":"vc.cov.proof#forallIntro","premise":premise(n)?,"var":hol::variable(name,&hol::nat_type())})
            }
            ["specialize", n, value] => {
                let nat = value
                    .parse::<u64>()
                    .map_err(|_| invalid("specialization expects a natural literal"))?;
                json!({"$type":"vc.cov.proof#forallElim","premise":premise(n)?,"arg":crate::numeral(nat)})
            }
            _ => {
                return Err(invalid(
                    "commands: assume p; truth; refl x; symm STEP; trans STEP STEP; project STEP INDEX; forall STEP x; specialize STEP NUMBER",
                ));
            }
        };
        self.infer(&step)?;
        self.snapshot()
    }
    pub fn replay(&mut self, proof: &str) -> Result<Json> {
        let proof = proof.parse()?;
        let bundle = host::certificate_bundle(&mut self.session, &proof)?;
        let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
        for block in bundle["blocks"]
            .as_array()
            .ok_or_else(|| invalid("invalid certificate bundle"))?
        {
            let value = covalence_kernel::Value::from_json(
                block["json"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid block"))?,
            )?;
            fresh.insert_block(
                block["cid"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid block CID"))?
                    .parse()?,
                value.encode()?,
            )?;
        }
        Ok(json!({"receipt":receipt(&fresh.replay(&proof)?)?}))
    }
    pub fn run_wasm(&mut self) -> Result<Json> {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../target/glu/hol/hol.wasm"),
        )?;
        let checked = host::run_component_many(
            &mut self.session,
            &bytes,
            if self.mode == "propositional" {
                "propositional"
            } else if self.mode == "lists" {
                "lists"
            } else {
                ""
            },
        )?;
        self.named = checked.entries;
        self.index = Some(checked.index.to_string());
        self.snapshot()
    }
}

fn natural_items(value: &Json) -> Result<Vec<Json>> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid("expected a list of natural numbers"))?;
    items
        .iter()
        .map(|item| {
            item.as_u64()
                .map(crate::numeral)
                .ok_or_else(|| invalid("list elements must be nonnegative whole numbers"))
        })
        .collect()
}
fn natural_list(value: &Json) -> Result<Json> {
    Ok(lists::list(&hol::nat_type(), &natural_items(value)?))
}
fn packed(value: &Json) -> Result<Json> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid("expected a list of bytes"))?;
    let octets = items
        .iter()
        .map(|item| {
            item.as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| invalid("bytes must be whole numbers from 0 to 255"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(bytes::bytes_literal(&octets))
}
fn list_command(command: &str) -> Result<Json> {
    let command = command.trim();
    let (name, mut input) = command
        .split_once(char::is_whitespace)
        .ok_or_else(|| invalid("expected an operation and JSON list"))?;
    let index = if matches!(name, "at" | "bytes-at") {
        let (index, rest) = input
            .trim()
            .split_once(char::is_whitespace)
            .ok_or_else(|| invalid("expected an index followed by a JSON list"))?;
        input = rest;
        Some(
            index
                .parse::<u64>()
                .map_err(|_| invalid("index must be a natural number"))?,
        )
    } else {
        None
    };
    let arguments = serde_json::Deserializer::from_str(input)
        .into_iter::<Json>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let ty = hol::nat_type();
    let term = match (name, arguments.as_slice()) {
        ("len", [xs]) => lists::len(&ty, &natural_list(xs)?),
        ("at", [xs]) => lists::at(
            &ty,
            &natural_list(xs)?,
            &crate::numeral(index.expect("checked at index")),
        ),
        ("cat", [xs, ys]) => lists::cat(&ty, &natural_list(xs)?, &natural_list(ys)?),
        ("flatten", [xss]) => {
            let items = xss
                .as_array()
                .ok_or_else(|| invalid("flatten expects a list of lists"))?
                .iter()
                .map(natural_list)
                .collect::<Result<Vec<_>>>()?;
            lists::flatten(&ty, &lists::list(&lists::list_type(&ty), &items))
        }
        ("bytes", [xs]) => {
            return Ok(json!({"$type":"vc.cov.proof#packedExpand","term":packed(xs)?}));
        }
        ("bytes-len", [xs]) => bytes::len(&packed(xs)?),
        ("bytes-at", [xs]) => bytes::at(
            &packed(xs)?,
            &crate::numeral(index.expect("checked byte index")),
        ),
        ("bytes-cat", [xs, ys]) => bytes::cat(&packed(xs)?, &packed(ys)?),
        _ => {
            return Err(invalid(
                "commands: len LIST; at INDEX LIST; cat LIST LIST; flatten NESTED_LIST; bytes LIST; bytes-len LIST; bytes-at INDEX LIST; bytes-cat LIST LIST",
            ));
        }
    };
    Ok(json!({"$type":"vc.cov.proof#termReduce","term":term}))
}
