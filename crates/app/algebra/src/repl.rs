//! Persistent Rhai userspace over an authenticated, checked kernel session.
//!
//! Script values and JSON reports confer no theorem authority. The only native
//! theorem constructor submits or replays a certificate and retains the opaque
//! kernel theorem. Failed programs discard their candidate scope and functions.
use crate::{Json, Result, invalid, receipt};
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelLimits, KernelSession, Receipt, Thm, Tm, Ty, Value};
use covalence_math_hol as hol;
use covalence_math_nat::{Nat, literal};
use covalence_wasm_runtime as host;
use rhai::{AST, Dynamic, Engine, EvalAltResult, INT, OptimizationLevel, Position, Scope};
use serde_json::json;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc, sync::Arc};

const MAX_SOURCE_BYTES: usize = 16 * 1024;
const MAX_TERM_BYTES: usize = 96 * 1024;
const MAX_OPERATIONS: u64 = 20_000;
const MAX_INFERENCES: usize = 256;
const MAX_FUNCTIONS: usize = 64;
const MAX_BINDINGS: usize = 128;
const MAX_HISTORY: usize = 200;
const MAX_ATOMS: usize = 3;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_OUTPUT_LINES: usize = 128;

type EvalResult<T> = std::result::Result<T, Box<EvalAltResult>>;

#[derive(Clone, Debug)]
struct ScriptTy {
    syntax: Json,
    checked: Ty,
}

#[derive(Clone, Debug)]
struct ScriptTerm {
    syntax: Json,
    checked: Tm,
}

/// Private fields and typed native arguments prevent theorem-shaped maps from
/// passing as theorem values. The opaque `Thm` is acquired only by checked replay.
#[derive(Clone, Debug)]
struct TheoremHandle {
    receipt: Receipt,
    checked: Thm,
}

struct KernelState {
    session: KernelSession,
    remaining: usize,
}

impl KernelState {
    fn charge(&mut self) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("kernel work budget exhausted"))?;
        Ok(())
    }

    fn ty(&self, syntax: Json) -> Result<ScriptTy> {
        let term = self.term(hol::variable("_type_probe", &syntax))?;
        Ok(ScriptTy {
            syntax,
            checked: term.checked.ty().clone(),
        })
    }

    fn term(&self, syntax: Json) -> Result<ScriptTerm> {
        let text = syntax.to_string();
        if text.len() > MAX_TERM_BYTES {
            return Err(invalid("term is too large for this shell"));
        }
        let checked = self.session.term(&Value::from_json(&text)?)?;
        Ok(ScriptTerm { syntax, checked })
    }

    fn handle(&mut self, checked: Receipt) -> Result<TheoremHandle> {
        let theorem = self.session.theorem(&checked.proof)?;
        Ok(TheoremHandle {
            receipt: checked,
            checked: theorem,
        })
    }

    fn infer(&mut self, certificate: &Json) -> Result<TheoremHandle> {
        self.charge()?;
        let checked = self.session.submit_json(&certificate.to_string())?;
        self.handle(checked)
    }

    fn replay(&mut self, proof: &str) -> Result<TheoremHandle> {
        self.charge()?;
        let checked = self.session.replay(&proof.parse()?)?;
        self.handle(checked)
    }

    fn prove(&mut self, term: ScriptTerm) -> Result<TheoremHandle> {
        if term.checked.ty() != &self.ty(hol::bool_type())?.checked {
            return Err(invalid("prove expects a Boolean Term"));
        }
        let mut atoms = BTreeMap::new();
        collect_atoms(&term.syntax, &mut atoms);
        if atoms.len() > MAX_ATOMS {
            return Err(invalid("prove supports at most three Boolean atoms"));
        }
        let mut infer = |text: &str| {
            self.infer(&serde_json::from_str(text)?)
                .map(|th| th.receipt.proof.to_string())
        };
        let proof = hol::Hol::new(&mut infer)
            .propositional(&term.syntax, &atoms.into_values().collect::<Vec<_>>())?;
        self.replay(&proof)
    }
}

fn collect_atoms(term: &Json, atoms: &mut BTreeMap<String, Json>) {
    match term {
        Json::Object(fields) => {
            if fields
                .get("$type")
                .is_some_and(|tag| tag == "vc.cov.tm#var")
                && fields.get("ty").is_some_and(|ty| ty == &hol::bool_type())
            {
                atoms.insert(crate::key(term), term.clone());
            }
            for value in fields.values() {
                collect_atoms(value, atoms);
            }
        }
        Json::Array(items) => {
            for item in items {
                collect_atoms(item, atoms);
            }
        }
        _ => {}
    }
}

fn script_error(error: impl ToString) -> Box<EvalAltResult> {
    EvalAltResult::ErrorRuntime(error.to_string().into(), Position::NONE).into()
}

fn proof_link(th: &TheoremHandle) -> Json {
    crate::link(&th.receipt.proof.to_string())
}

fn describe(value: &Dynamic) -> Result<Json> {
    if let Some(th) = value.clone().try_cast::<TheoremHandle>() {
        // Read the opaque theorem as well as its reporting receipt. This field
        // cannot be recreated by constructing a script map or copying JSON.
        let _ = th.checked.seq();
        return Ok(
            json!({"kind":"theorem", "type":"TheoremHandle", "receipt":receipt(&th.receipt)?}),
        );
    }
    if let Some(term) = value.clone().try_cast::<ScriptTerm>() {
        return Ok(json!({"kind":"term", "type":"Term", "value":term.syntax}));
    }
    if let Some(ty) = value.clone().try_cast::<ScriptTy>() {
        return Ok(json!({"kind":"type", "type":"Ty", "value":ty.syntax}));
    }
    let text = if value.is_unit() {
        "()".into()
    } else {
        format!("{value:?}")
    };
    Ok(json!({"kind":"runtime", "type":value.type_name(), "value":text}))
}

fn engine(kernel: Rc<RefCell<KernelState>>, output: Rc<RefCell<Vec<String>>>) -> Engine {
    let mut engine = Engine::new();
    // Optimizing native calls could execute kernel work during compilation.
    engine.set_optimization_level(OptimizationLevel::None);
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(32);
    engine.set_max_expr_depths(48, 48);
    engine.set_max_string_size(MAX_SOURCE_BYTES);
    engine.set_max_array_size(128);
    engine.set_max_map_size(64);
    engine.set_max_variables(MAX_BINDINGS);
    engine.set_max_functions(MAX_FUNCTIONS);
    // Closures/modules are disabled at compilation. Dynamic eval would bypass
    // the persistent function AST and complicate environment transactions.
    engine.disable_symbol("eval");
    engine.on_print(move |text| {
        let mut output = output.borrow_mut();
        let bytes: usize = output.iter().map(String::len).sum();
        if output.len() < MAX_OUTPUT_LINES && bytes + text.len() <= MAX_OUTPUT_BYTES {
            output.push(text.to_owned());
        }
    });
    engine.on_debug(|_, _, _| {});
    engine.register_type_with_name::<ScriptTy>("Ty");
    engine.register_type_with_name::<ScriptTerm>("Term");
    engine.register_type_with_name::<TheoremHandle>("TheoremHandle");

    let state = kernel.clone();
    engine.register_fn(
        "variable",
        move |name: &str, ty: ScriptTy| -> EvalResult<ScriptTerm> {
            if name.is_empty()
                || name.len() > 64
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(script_error(
                    "variable name must contain 1–64 letters, digits or underscores",
                ));
            }
            state
                .borrow()
                .term(hol::variable(name, &ty.syntax))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn(
        "fun_ty",
        move |dom: ScriptTy, cod: ScriptTy| -> EvalResult<ScriptTy> {
            state
                .borrow()
                .ty(hol::function_type(&dom.syntax, &cod.syntax))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn("nat_lit", move |n: INT| -> EvalResult<ScriptTerm> {
        let n = u64::try_from(n)
            .map_err(|_| script_error("Nat literals must be nonnegative whole numbers"))?;
        state.borrow().term(crate::numeral(n)).map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn("nat_lit", move |n: &str| -> EvalResult<ScriptTerm> {
        if n.is_empty() || n.len() > 512 || !n.bytes().all(|b| b.is_ascii_digit()) {
            return Err(script_error(
                "Nat literal expects at most 512 decimal digits",
            ));
        }
        let n = n.parse::<Nat>().map_err(script_error)?;
        state.borrow().term(literal(&n)).map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn("bool_lit", move |value: bool| -> EvalResult<ScriptTerm> {
        state
            .borrow()
            .term(hol::boolean(value))
            .map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn("parse", move |text: &str| -> EvalResult<ScriptTerm> {
        let formula = crate::propositional::parse_formula(text).map_err(script_error)?;
        state.borrow().term(formula.term()).map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn("parse", move |text: &str, ty: ScriptTy| -> EvalResult<ScriptTerm> {
        let text = text.trim();
        let syntax = if text.bytes().all(|b| b.is_ascii_digit()) && !text.is_empty() {
            if text.len() > 512 { return Err(script_error("Nat literal is too long")); }
            literal(&text.parse::<Nat>().map_err(script_error)?)
        } else {
            if text.is_empty() || text.len() > 64 || !text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(script_error("typed parse accepts a variable or natural numeral; use parse(text) for Boolean formulas"));
            }
            hol::variable(text, &ty.syntax)
        };
        let term = state.borrow().term(syntax).map_err(script_error)?;
        if term.checked.ty() != &ty.checked { return Err(script_error("parsed term has a different type")); }
        Ok(term)
    });
    let state = kernel.clone();
    engine.register_fn(
        "eq",
        move |left: ScriptTerm, right: ScriptTerm| -> EvalResult<ScriptTerm> {
            state
                .borrow()
                .term(hol::equal(&[left.syntax, right.syntax]))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn(
        "app",
        move |function: ScriptTerm, argument: ScriptTerm| -> EvalResult<ScriptTerm> {
            state
                .borrow()
                .term(json!({"$type":"vc.cov.tm#app", "fn":function.syntax,"arg":argument.syntax}))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn(
        "refl",
        move |term: ScriptTerm| -> EvalResult<TheoremHandle> {
            state
                .borrow_mut()
                .infer(&json!({"$type":"vc.cov.proof#eqRefl","term":term.syntax}))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn(
        "refl",
        move |term: ScriptTerm, context: ScriptTerm| -> EvalResult<TheoremHandle> {
            state
                .borrow_mut()
                .infer(
                    &json!({"$type":"vc.cov.proof#eqRefl","term":term.syntax,"lhs":context.syntax}),
                )
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn(
        "assume",
        move |term: ScriptTerm| -> EvalResult<TheoremHandle> {
            state
                .borrow_mut()
                .infer(&json!({"$type":"vc.cov.proof#id","term":term.syntax}))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn(
        "symm",
        move |th: TheoremHandle| -> EvalResult<TheoremHandle> {
            state
                .borrow_mut()
                .infer(&json!({"$type":"vc.cov.proof#eqSymm","premise":proof_link(&th)}))
                .map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn("trans", move |left: TheoremHandle, right: TheoremHandle| -> EvalResult<TheoremHandle> {
        state.borrow_mut().infer(&json!({"$type":"vc.cov.proof#eqTrans","left":proof_link(&left),"right":proof_link(&right)})).map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn("forall", move |th: TheoremHandle, var: ScriptTerm| -> EvalResult<TheoremHandle> {
        state.borrow_mut().infer(&json!({"$type":"vc.cov.proof#forallIntro","premise":proof_link(&th),"var":var.syntax})).map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn("spec", move |th: TheoremHandle, argument: ScriptTerm| -> EvalResult<TheoremHandle> {
        state.borrow_mut().infer(&json!({"$type":"vc.cov.proof#forallElim","premise":proof_link(&th),"arg":argument.syntax})).map_err(script_error)
    });
    let state = kernel.clone();
    engine.register_fn(
        "prove",
        move |term: ScriptTerm| -> EvalResult<TheoremHandle> {
            state.borrow_mut().prove(term).map_err(script_error)
        },
    );
    let state = kernel.clone();
    engine.register_fn("replay", move |proof: &str| -> EvalResult<TheoremHandle> {
        state.borrow_mut().replay(proof).map_err(script_error)
    });
    engine.register_fn("cid", |th: TheoremHandle| th.receipt.proof.to_string());
    engine.register_fn("inspect", |th: TheoremHandle| -> EvalResult<String> {
        receipt(&th.receipt)
            .map(|r| r.to_string())
            .map_err(script_error)
    });
    engine.register_fn("inspect", |term: ScriptTerm| term.syntax.to_string());
    engine.register_fn("inspect", |ty: ScriptTy| ty.syntax.to_string());
    engine.register_fn("to_string", |th: TheoremHandle| -> EvalResult<String> {
        receipt(&th.receipt)
            .map(|r| r.to_string())
            .map_err(script_error)
    });
    engine.register_fn("to_string", |term: ScriptTerm| term.syntax.to_string());
    engine.register_fn("to_string", |ty: ScriptTy| ty.syntax.to_string());
    engine
}

pub struct ReplShell {
    engine: Engine,
    scope: Scope<'static>,
    functions: AST,
    kernel: Rc<RefCell<KernelState>>,
    output: Rc<RefCell<Vec<String>>>,
    history: Vec<Json>,
    revision: u64,
}

impl ReplShell {
    pub fn new() -> Result<Self> {
        let limits = KernelLimits {
            max_proof_nodes: 2048,
            max_block_bytes: 128 * 1024,
            ..KernelLimits::default()
        };
        let kernel = Rc::new(RefCell::new(KernelState {
            session: KernelSession::with_limits(Arc::new(MemoryCas::default()), limits),
            remaining: MAX_INFERENCES,
        }));
        let output = Rc::new(RefCell::new(vec![]));
        let mut scope = Scope::new();
        scope.push_constant("nat", kernel.borrow().ty(hol::nat_type())?);
        scope.push_constant("bool_ty", kernel.borrow().ty(hol::bool_type())?);
        Ok(Self {
            engine: engine(kernel.clone(), output.clone()),
            scope,
            functions: AST::empty(),
            kernel,
            output,
            history: vec![],
            revision: 0,
        })
    }

    pub fn reset(&mut self) -> Result<Json> {
        let mut next = Self::new()?;
        next.revision = self.revision + 1;
        let snapshot = next.snapshot()?;
        *self = next;
        Ok(snapshot)
    }

    pub fn snapshot(&self) -> Result<Json> {
        // Shadowed slots are an implementation detail; show the visible binding.
        let mut bindings = BTreeMap::new();
        for (name, constant, value) in self.scope.iter() {
            bindings.insert(
                name.to_owned(),
                json!({"name":name,"constant":constant,"value":describe(&value)?}),
            );
        }
        let functions = self
            .functions
            .iter_functions()
            .map(|f| json!({"name":f.name,"parameters":f.params}))
            .collect::<Vec<_>>();
        Ok(
            json!({"revision":self.revision,"history":self.history,"bindings":bindings.into_values().collect::<Vec<_>>(),"functions":functions,
            "limits":{"operations":MAX_OPERATIONS,"kernel_inferences":MAX_INFERENCES,"proof_nodes":2048,"atoms":MAX_ATOMS},"language":"Rhai"}),
        )
    }

    /// The version guard runs before compilation. Scope and function definitions
    /// are committed together only after the whole program evaluates successfully.
    pub fn submit(&mut self, source: &str, revision: u64) -> Result<Json> {
        if revision != self.revision {
            return Err(invalid("stale shell submission; reload the session"));
        }
        if source.trim().is_empty() {
            return Err(invalid("enter an expression or program"));
        }
        if source.len() > MAX_SOURCE_BYTES {
            return Err(invalid("program exceeds 16 KiB"));
        }
        if self.history.len() >= MAX_HISTORY {
            return Err(invalid("session transcript is full; start a new session"));
        }
        self.kernel.borrow_mut().remaining = MAX_INFERENCES;
        self.output.borrow_mut().clear();
        let mut candidate_scope = self.scope.clone();
        let evaluated = self
            .engine
            .compile_with_scope(&candidate_scope, source)
            .map_err(|error| error.to_string())
            .and_then(|ast| {
                let mut candidate = self.functions.merge(&ast);
                if candidate.iter_functions().count() > MAX_FUNCTIONS {
                    return Err("session function limit exceeded".into());
                }
                let value = self
                    .engine
                    .eval_ast_with_scope::<Dynamic>(&mut candidate_scope, &candidate)
                    .map_err(|error| error.to_string())?;
                if candidate_scope.len() > MAX_BINDINGS {
                    return Err("session binding limit exceeded".into());
                }
                let result = describe(&value).map_err(|error| error.to_string())?;
                candidate.clear_statements();
                self.functions = candidate;
                self.scope = candidate_scope;
                Ok(result)
            });
        self.revision += 1;
        let output = self.output.borrow().clone();
        let entry = match evaluated {
            Ok(value) => {
                json!({"revision":self.revision,"source":source,"ok":true,"output":output,"result":value})
            }
            Err(error) => {
                json!({"revision":self.revision,"source":source,"ok":false,"output":output,"error":error})
            }
        };
        self.history.push(entry);
        self.snapshot()
    }

    pub fn export(&mut self, proof: &str) -> Result<Json> {
        let mut state = self.kernel.borrow_mut();
        state.remaining = MAX_INFERENCES;
        state.replay(proof)?;
        let mut exported = crate::checked_export::export(&mut state.session, proof)?;
        exported["fresh"] = json!(true);
        Ok(exported)
    }

    /// Reconstruct the identical full sequent in a new kernel containing only
    /// authenticated bundle blocks, without executing any scripting runtime.
    pub fn replay(&mut self, proof: &str) -> Result<Json> {
        let mut state = self.kernel.borrow_mut();
        state.remaining = MAX_INFERENCES;
        let checked = state.replay(proof)?;
        let bundle = host::certificate_bundle(&mut state.session, &checked.receipt.proof)?;
        let mut fresh =
            KernelSession::with_limits(Arc::new(MemoryCas::default()), state.session.limits());
        for block in bundle["blocks"]
            .as_array()
            .ok_or_else(|| invalid("invalid certificate bundle"))?
        {
            let value = Value::from_json(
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
        let replayed = fresh.replay(&checked.receipt.proof)?;
        if replayed != checked.receipt {
            return Err(invalid("fresh replay changed the full sequent"));
        }
        Ok(json!({"receipt":receipt(&replayed)?,"fresh":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(shell: &mut ReplShell, source: &str) -> Json {
        shell.submit(source, shell.revision).unwrap()
    }
    fn last(snapshot: &Json) -> &Json {
        snapshot["history"].as_array().unwrap().last().unwrap()
    }
    fn binding<'a>(snapshot: &'a Json, name: &str) -> &'a Json {
        &snapshot["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == name)
            .unwrap()["value"]
    }

    #[test]
    fn bindings_functions_and_checked_theorems_persist_and_export_replays() {
        let mut shell = ReplShell::new().unwrap();
        let initial = eval(&mut shell, "let x = variable(\"x\", nat); let r = refl(x);");
        assert_eq!(last(&initial)["ok"], true, "{initial}");
        assert_eq!(
            last(&eval(&mut shell, "fn flip(th) { symm(th) }"))["ok"],
            true
        );
        let result = eval(&mut shell, "let flipped = flip(r); trans(r, flipped)");
        assert_eq!(last(&result)["ok"], true);
        let receipt = last(&result)["result"]["receipt"].clone();
        let exported = shell.export(receipt["proof"].as_str().unwrap()).unwrap();
        assert_eq!(exported["receipt"], receipt);
        assert_eq!(exported["fresh"], true);
        assert!(!exported["bundle"]["blocks"].as_array().unwrap().is_empty());
        assert_eq!(binding(&result, "r")["kind"], "theorem");
        assert_eq!(result["functions"][0]["name"], "flip");
        let generalized = eval(&mut shell, "spec(forall(r, x), nat_lit(42))");
        assert_eq!(last(&generalized)["ok"], true);
        shell
            .replay(
                last(&generalized)["result"]["receipt"]["proof"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
    }

    #[test]
    fn failure_rolls_back_bindings_mutations_and_function_definitions() {
        let mut shell = ReplShell::new().unwrap();
        eval(
            &mut shell,
            "let count = 7; let xs = [1]; let m = #{n: 1}; fn keep() { 7 }",
        );
        let before = shell.snapshot().unwrap();
        let failed = eval(
            &mut shell,
            "count = 9; xs[0] = 9; m.n = 9; fn keep() { 9 } fn lost() { 9 } throw \"stop\";",
        );
        assert_eq!(last(&failed)["ok"], false);
        assert_eq!(failed["bindings"], before["bindings"]);
        assert_eq!(failed["functions"], before["functions"]);
        assert_eq!(last(&eval(&mut shell, "keep()"))["result"]["value"], "7");
        assert_eq!(last(&eval(&mut shell, "lost()"))["ok"], false);
    }

    #[test]
    fn runtime_programs_and_prints_are_distinct_from_checked_results() {
        let mut shell = ReplShell::new().unwrap();
        let programmed = eval(
            &mut shell,
            "let count = 0; for n in 1..4 { count += n; } fn twice(n) { n * 2 } print(count); twice(count)",
        );
        let entry = last(&programmed);
        assert_eq!(entry["ok"], true, "{programmed}");
        assert_eq!(entry["output"], json!(["6"]));
        assert_eq!(entry["result"]["kind"], "runtime");
        assert_eq!(entry["result"]["value"], "12");
        assert_eq!(
            last(&eval(&mut shell, "twice(count) + 1"))["result"]["value"],
            "13"
        );
        assert!(
            last(&eval(&mut shell, "count"))["output"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn maps_judgments_and_runtime_numbers_cannot_mint_theorems() {
        let mut shell = ReplShell::new().unwrap();
        for source in [
            "symm(#{proof: \"fake\", judgment: #{lhs: true, rhs: true}})",
            "refl(42)",
            "assume(nat_lit(1))",
            "nat_lit(-1)",
        ] {
            assert_eq!(last(&eval(&mut shell, source))["ok"], false, "{source}");
        }
        let assumed = eval(
            &mut shell,
            "let p = variable(\"p\", bool_ty); let h = assume(p); h",
        );
        assert_eq!(last(&assumed)["ok"], true, "{assumed}");
        let receipt = &last(&assumed)["result"]["receipt"];
        assert_eq!(
            receipt["judgment"]["lhs"],
            hol::variable("p", &hol::bool_type())
        );
        shell.replay(receipt["proof"].as_str().unwrap()).unwrap();
        let judgment = shell
            .kernel
            .borrow_mut()
            .session
            .intern_json(&receipt["judgment"].to_string())
            .unwrap();
        assert!(shell.replay(&judgment.to_string()).is_err());
        assert_eq!(
            last(&eval(
                &mut shell,
                "let x = variable(\"x\", nat); trans(refl(x, p), refl(x))"
            ))["ok"],
            false
        );
    }

    #[test]
    fn work_limits_and_stale_requests_preserve_the_environment() {
        let mut shell = ReplShell::new().unwrap();
        eval(&mut shell, "let saved = 5;");
        for source in [
            "saved = 9; loop {}",
            "let x = variable(\"x\", nat); for i in 0..300 { refl(x); }",
            "fn endless() { endless() } endless()",
        ] {
            let before = shell.snapshot().unwrap();
            let failed = eval(&mut shell, source);
            assert_eq!(last(&failed)["ok"], false, "{source}");
            assert_eq!(failed["bindings"], before["bindings"]);
            assert_eq!(failed["functions"], before["functions"]);
        }
        assert_eq!(last(&eval(&mut shell, "saved + 1"))["result"]["value"], "6");
        let before = shell.snapshot().unwrap();
        assert!(shell.submit("let saved = 99", shell.revision - 1).is_err());
        assert_eq!(shell.snapshot().unwrap(), before);
        assert!(
            shell
                .submit(&"x".repeat(MAX_SOURCE_BYTES + 1), shell.revision)
                .is_err()
        );
        assert_eq!(shell.snapshot().unwrap(), before);
        assert_eq!(
            last(&eval(&mut shell, "import \"/tmp/anything\" as imported;"))["ok"],
            false
        );
    }

    #[test]
    fn bounded_prove_checks_a_tautology_and_rejects_false_claims() {
        let mut shell = ReplShell::new().unwrap();
        let proved = eval(&mut shell, "prove(parse(\"p=>p\"))");
        assert_eq!(last(&proved)["ok"], true, "{proved}");
        shell
            .replay(
                last(&proved)["result"]["receipt"]["proof"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(last(&eval(&mut shell, "prove(parse(\"p\"))"))["ok"], false);
        assert_eq!(
            last(&eval(&mut shell, "prove(parse(\"p||q||r||s\"))"))["ok"],
            false
        );
    }
}
