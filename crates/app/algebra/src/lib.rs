//! Disposable Rust algebra driver shared by the HTTP playground and tactics.
//!
//! Arithmetic laws are explicit universally quantified assumptions. Matching,
//! normalization and component generation propose certificates; only the kernel
//! checks them. The application owns its Memory CAS and browsing labels outside
//! the kernel's storage boundary.

use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Receipt};
use covalence_lib_cid::{Bdasl, Codec};
use covalence_lib_dasl::Value;
use covalence_lib_error::snafu::Snafu;
use covalence_math_nat::{Nat, NatDefinitions};
use covalence_wasm_runtime as host;
use serde_json::json;

pub mod checked_export;
pub mod input;
pub mod logic;
pub mod propositional;
pub mod repl;
pub mod ring;

pub type Json = serde_json::Value;
pub type Result<T> = std::result::Result<T, Error>;
pub const PREFIX: &str = "vc.cov.";

#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    #[snafu(display("{message}"))]
    Invalid { message: String },
    #[snafu(display("{source}"), context(false))]
    Kernel { source: covalence_kernel::Error },
    #[snafu(display("{source}"), context(false))]
    Component { source: host::Error },
    #[snafu(display("{source}"), context(false))]
    Generator { source: covalence_proof_wasm::Error },
    #[snafu(display("{source}"), context(false))]
    Data { source: covalence_lib_dasl::Error },
    #[snafu(display("{source}"), context(false))]
    Cid { source: covalence_lib_cid::Error },
    #[snafu(display("{source}"), context(false))]
    Json { source: serde_json::Error },
    #[snafu(display("{source}"), context(false))]
    Io { source: std::io::Error },
}

pub fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid {
        message: message.into(),
    }
}

pub fn nat() -> Json {
    json!({"$type":"vc.cov.ty#nat"})
}
pub fn numeral(value: u64) -> Json {
    covalence_math_nat::literal(&Nat::from(value))
}
pub fn literal_value(value: &Json) -> Option<Nat> {
    if value["$type"] != "vc.cov.tm#natLit" {
        return None;
    }
    let bytes = STANDARD_NO_PAD
        .decode(value["value"]["$bytes"].as_str()?)
        .ok()?;
    Nat::from_canonical_bytes(&bytes).ok()
}
pub fn link(address: &str) -> Json {
    json!({"$link":address})
}
pub fn eq(lhs: &Json, rhs: &Json) -> Json {
    json!({"$type":"vc.cov.tm#eq","args":[lhs,rhs]})
}
pub fn function(dom: &Json, cod: &Json) -> Json {
    json!({"$type":"vc.cov.ty#fun","dom":dom,"cod":cod})
}
pub fn variable(name: &str) -> Json {
    covalence_math_nat::variable(name)
}
pub fn quantify(mut body: Json, parameters: &[&str]) -> Json {
    for name in parameters.iter().rev() {
        body = json!({"$type":"vc.cov.tm#forall","var":variable(name),"body":body});
    }
    body
}

fn syntax(value: &Json) -> Json {
    match value {
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .filter(|(key, _)| key.as_str() != "meta")
                .map(|(key, value)| (key.clone(), syntax(value)))
                .collect(),
        ),
        Json::Array(values) => Json::Array(values.iter().map(syntax).collect()),
        value => value.clone(),
    }
}

/// A structural syntax key. Inline metadata is ignored; declaration CIDs remain.
pub fn key(term: &Json) -> String {
    let mut term = syntax(term);
    term.sort_all_objects();
    term.to_string()
}

pub fn receipt(checked: &Receipt) -> Result<Json> {
    Ok(
        json!({"proof":checked.proof.to_string(), "judgment":serde_json::from_str::<Json>(&checked.judgment.to_json()?)?}),
    )
}

/// Application storage and labels. Enumeration is a Memory CAS facility.
pub struct Session {
    pub kernel: KernelSession,
    pub cas: Arc<MemoryCas>,
    pub objects: BTreeMap<String, Json>,
    pub trace: Vec<Json>,
    // This remembers only certificates issued by infer. Cached CIDs are still
    // premises to checked kernel operations, never a source of theorem claims.
    compositions: BTreeMap<(String, String), String>,
}

impl Default for Session {
    fn default() -> Self {
        let cas = Arc::new(MemoryCas::default());
        Self {
            kernel: KernelSession::new(cas.clone()),
            cas,
            objects: BTreeMap::new(),
            trace: Vec::new(),
            compositions: BTreeMap::new(),
        }
    }
}

impl Session {
    pub fn intern(&mut self, value: &Json, label: &str) -> Result<String> {
        let address = self.kernel.intern_json(&value.to_string())?.to_string();
        self.objects.insert(
            address.clone(),
            json!({"cid":address,"kind":"syntax","label":label}),
        );
        Ok(address)
    }

    pub fn infer(&mut self, step: &Json) -> Result<Json> {
        let checked = receipt(&self.kernel.submit_json(&step.to_string())?)?;
        let address = checked["proof"]
            .as_str()
            .expect("kernel receipt CID")
            .to_owned();
        self.objects.insert(
            address.clone(),
            json!({"cid":address,"kind":"proof","label":step["$type"]}),
        );
        self.trace.push(json!({"step":step,"receipt":checked}));
        Ok(checked)
    }

    pub fn replay(&mut self, proof: &str) -> Result<Json> {
        receipt(&self.kernel.replay(&proof.parse()?)?)
    }

    pub fn replay_fresh(&self, proof: &str) -> Result<Json> {
        let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
        for fact in self.cas.facts() {
            let fact = fact.cast::<Bdasl>()?.with_codec(Codec::Drisl.code())?;
            fresh.insert_block((*fact.claim()).into(), fact.bytes().clone())?;
        }
        receipt(&fresh.replay(&proof.parse()?)?)
    }

    pub fn list_objects(&self) -> Result<Json> {
        let mut objects = Vec::new();
        for fact in self.cas.facts() {
            let cid = fact
                .cast::<Bdasl>()?
                .with_codec(Codec::Drisl.code())?
                .claim()
                .to_string();
            objects.push(
                self.objects
                    .get(&cid)
                    .cloned()
                    .unwrap_or_else(|| json!({"cid":cid,"kind":"block","label":"stored block"})),
            );
        }
        Ok(json!(objects))
    }

    pub fn inspect(&self, address: &str) -> Result<Json> {
        let bytes = self.kernel.block(&address.parse()?)?;
        let value = Value::decode(&bytes)?;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(
            json!({"cid":address,"value":serde_json::from_str::<Json>(&value.to_json()?)?,"bytes":hex}),
        )
    }
}

/// Untrusted standard definitions. Constants use definition identity, never labels.
#[derive(Clone)]
pub struct Terms {
    pub zero: Json,
    pub one: Json,
    pub add_symbol: Json,
    pub mul_symbol: Json,
    pub pow_symbol: Json,
    pub symbols: BTreeMap<String, String>,
}

impl Terms {
    pub fn new(session: &mut Session) -> Result<Self> {
        let definitions = NatDefinitions::install(|body| {
            session.kernel.define_json(body).map(|cid| cid.to_string())
        })
        .map_err(|error| invalid(error.to_string()))?;
        Ok(Self {
            zero: numeral(0),
            one: numeral(1),
            add_symbol: definitions.add_symbol,
            mul_symbol: definitions.mul_symbol,
            pow_symbol: definitions.pow_symbol,
            symbols: BTreeMap::new(),
        })
    }

    pub fn declare(
        &mut self,
        session: &mut Session,
        name: &str,
        ty: &Json,
        display: Option<&str>,
    ) -> Result<Json> {
        let declaration = session.intern(
            &json!({"$type":"vc.cov.def#decl","name":name,"params":0,"ty":ty}),
            name,
        )?;
        self.symbols
            .insert(declaration.clone(), display.unwrap_or(name).to_owned());
        Ok(json!({"$type":"vc.cov.tm#const","def":link(&declaration),"tys":[],"ty":ty}))
    }

    fn apply(operator: &Json, lhs: &Json, rhs: &Json) -> Json {
        json!({"$type":"vc.cov.tm#app", "fn":{"$type":"vc.cov.tm#app","fn":operator,"arg":lhs,"ty":function(&nat(),&nat())},"arg":rhs,"ty":nat()})
    }
    pub fn add(&self, lhs: &Json, rhs: &Json) -> Json {
        Self::apply(&self.add_symbol, lhs, rhs)
    }
    pub fn mul(&self, lhs: &Json, rhs: &Json) -> Json {
        Self::apply(&self.mul_symbol, lhs, rhs)
    }
    pub fn pow(&self, lhs: &Json, rhs: &Json) -> Json {
        Self::apply(&self.pow_symbol, lhs, rhs)
    }
    pub fn nat(value: u64) -> Json {
        numeral(value)
    }

    pub fn binary<'a>(&self, term: &'a Json) -> Option<(&'static str, &'a Json, &'a Json)> {
        if term["$type"] != "vc.cov.tm#app" || term["fn"]["$type"] != "vc.cov.tm#app" {
            return None;
        }
        let operator = &term["fn"]["fn"];
        let kind = if key(operator) == key(&self.add_symbol) {
            "add"
        } else if key(operator) == key(&self.mul_symbol) {
            "mul"
        } else if key(operator) == key(&self.pow_symbol) {
            "pow"
        } else {
            return None;
        };
        Some((kind, &term["fn"]["arg"], &term["arg"]))
    }
}

pub fn binary<'a>(terms: &Terms, term: &'a Json) -> Option<(&'static str, &'a Json, &'a Json)> {
    terms.binary(term)
}

/// Convert displayed operand paths to the raw kernel syntax path.
pub fn at_path<'a>(
    terms: &Terms,
    mut term: &'a Json,
    path: &[usize],
) -> Result<(&'a Json, Vec<&'static str>)> {
    let mut raw = Vec::new();
    for direction in path {
        if *direction > 1 {
            return Err(invalid("an expression path contains only 0 or 1"));
        }
        let (_, left, right) = terms
            .binary(term)
            .ok_or_else(|| invalid("selected path is not inside an addition or multiplication"))?;
        if *direction == 0 {
            raw.extend(["fn", "arg"]);
            term = left;
        } else {
            raw.push("arg");
            term = right;
        }
    }
    Ok((term, raw))
}

/// Match a quantified equation side, refusing repeated or undetermined parameters.
pub fn match_pattern(pattern: &Json, term: &Json, parameters: &[String]) -> Result<Vec<Json>> {
    fn visit(
        expected: &Json,
        actual: &Json,
        parameters: &[String],
        bindings: &mut BTreeMap<String, Json>,
    ) -> Result<()> {
        if expected["$type"] == "vc.cov.tm#var" {
            let name = expected["name"]
                .as_str()
                .filter(|name| parameters.iter().any(|parameter| parameter == name))
                .ok_or_else(|| invalid("law has an unknown named parameter"))?;
            let ty = if actual["$type"] == "vc.cov.tm#natLit" {
                nat()
            } else {
                actual["ty"].clone()
            };
            if !actual.is_object() || key(&expected["ty"]) != key(&ty) {
                return Err(invalid("selected term has the wrong parameter type"));
            }
            if bindings
                .get(name)
                .is_some_and(|previous| key(previous) != key(actual))
            {
                return Err(invalid("repeated law parameter matches different terms"));
            }
            bindings.insert(name.into(), actual.clone());
            return Ok(());
        }
        match (expected, actual) {
            (Json::Object(left), Json::Object(right)) => {
                let left: BTreeMap<_, _> = left
                    .iter()
                    .filter(|(key, _)| key.as_str() != "meta")
                    .collect();
                let right: BTreeMap<_, _> = right
                    .iter()
                    .filter(|(key, _)| key.as_str() != "meta")
                    .collect();
                if left.keys().ne(right.keys()) {
                    return Err(invalid("law does not match the selected term"));
                }
                for (name, child) in left {
                    visit(child, right[name], parameters, bindings)?;
                }
            }
            (Json::Array(left), Json::Array(right)) if left.len() == right.len() => {
                for (child, value) in left.iter().zip(right) {
                    visit(child, value, parameters, bindings)?;
                }
            }
            _ if expected == actual => {}
            _ => return Err(invalid("law does not match the selected term")),
        }
        Ok(())
    }
    let mut bindings = BTreeMap::new();
    visit(pattern, term, parameters, &mut bindings)?;
    if bindings.len() != parameters.len() {
        return Err(invalid(
            "selected equation side does not determine every law parameter",
        ));
    }
    Ok(parameters
        .iter()
        .map(|name| bindings.remove(name).expect("complete parameter match"))
        .collect())
}

#[derive(Clone)]
pub struct State {
    pub term: Json,
    pub receipt: Json,
    pub history: Vec<Json>,
    pub steps: Vec<Json>,
}

pub struct Download {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

pub struct Export {
    pub files: BTreeMap<String, Download>,
    pub receipt: Json,
}

pub struct Algebra {
    pub session: Session,
    pub terms: Terms,
    pub zero: Json,
    pub one: Json,
    pub add_symbol: Json,
    pub mul_symbol: Json,
    pub pow_symbol: Json,
    pub example: String,
    pub laws: Vec<Json>,
    pub law_names: Vec<String>,
    pub law_titles: Vec<String>,
    pub law_parameters: Vec<Vec<String>>,
    pub law_equations: Vec<Json>,
    pub context: Json,
    pub start: Json,
    pub goal: Json,
    pub assumptions: String,
    pub initial: String,
    pub states: BTreeMap<String, State>,
    pub current: String,
    pub exports: BTreeMap<String, Export>,
}

impl Algebra {
    pub fn new(example: &str) -> Result<Self> {
        if !["basic", "polynomial", "polynomial-large"].contains(&example) {
            return Err(invalid("unknown algebra example"));
        }
        let mut session = Session::default();
        let terms = Terms::new(&mut session)?;
        let mut app = Self {
            zero: terms.zero.clone(),
            one: terms.one.clone(),
            add_symbol: terms.add_symbol.clone(),
            mul_symbol: terms.mul_symbol.clone(),
            pow_symbol: terms.pow_symbol.clone(),
            session,
            terms,
            example: example.to_owned(),
            laws: Vec::new(),
            law_names: Vec::new(),
            law_titles: Vec::new(),
            law_parameters: Vec::new(),
            law_equations: Vec::new(),
            context: Json::Null,
            start: Json::Null,
            goal: Json::Null,
            assumptions: String::new(),
            initial: String::new(),
            states: BTreeMap::new(),
            current: String::new(),
            exports: BTreeMap::new(),
        };
        app.init_laws();
        app.context =
            covalence_math_hol::canonical_syntax(&json!({"$type":"vc.cov.tm#all","args":app.laws}));
        if example == "basic" {
            let a = app.symbol("a", None)?;
            let b = app.symbol("b", None)?;
            app.start = app.add(&app.add(&a, &app.zero), &b);
            app.goal = app.add(&b, &a);
        } else if example == "polynomial" {
            let x = app.symbol("x", None)?;
            let summand = app.add(&x, &app.one);
            app.start = app.mul(&summand, &summand);
            app.goal = app.add(&app.mul(&x, &x), &app.add(&x, &app.add(&x, &app.one)));
        } else {
            let x = app.symbol("x", None)?;
            let y = app.symbol("y", None)?;
            let z = app.symbol("z", None)?;
            let middle = app.add(
                &app.add(&x, &app.mul(&y, &app.pow(&z, &numeral(2)))),
                &numeral(3),
            );
            app.start = app.mul(
                &app.mul(&app.add(&x, &y), &middle),
                &app.add(&numeral(2), &z),
            );
            app.goal = Json::Null;
        }
        app.session.intern(&app.start, "start expression")?;
        if !app.goal.is_null() {
            app.session.intern(&app.goal, "goal expression")?;
        }
        app.session
            .intern(&app.context, "explicit quantified laws")?;
        app.assumptions = app
            .session
            .infer(&json!({"$type":"vc.cov.proof#id","term":app.context}))?["proof"]
            .as_str()
            .expect("receipt proof")
            .to_owned();
        let reflexive = app
            .session
            .infer(&json!({"$type":"vc.cov.proof#eqRefl","term":app.start,"lhs":app.context}))?;
        app.initial = reflexive["proof"]
            .as_str()
            .expect("receipt proof")
            .to_owned();
        app.current = app.initial.clone();
        app.states.insert(
            app.initial.clone(),
            State {
                term: app.start.clone(),
                receipt: reflexive,
                history: Vec::new(),
                steps: Vec::new(),
            },
        );
        Ok(app)
    }

    pub fn add(&self, lhs: &Json, rhs: &Json) -> Json {
        self.terms.add(lhs, rhs)
    }
    pub fn mul(&self, lhs: &Json, rhs: &Json) -> Json {
        self.terms.mul(lhs, rhs)
    }
    pub fn pow(&self, lhs: &Json, rhs: &Json) -> Json {
        self.terms.pow(lhs, rhs)
    }
    pub fn symbol(&mut self, name: &str, display: Option<&str>) -> Result<Json> {
        self.terms.declare(&mut self.session, name, &nat(), display)
    }

    /// Preview syntax without changing the checked conversation.
    pub fn preview_input(&mut self, text: &str) -> Result<Json> {
        let parsed = input::parse(text)?;
        let lhs = input::elaborate(self, &parsed.lhs, input::Domain::Nat)?;
        let goal = parsed
            .goal
            .as_ref()
            .map(|ast| input::elaborate(self, ast, input::Domain::Nat))
            .transpose()?;
        Ok(
            json!({"expression":self.expression(&lhs), "goal":goal.map(|term|self.expression(&term)), "domain":"Nat"}),
        )
    }

    fn seed_input(&mut self, term: Json, goal: Json) -> Result<()> {
        let checked = self
            .session
            .infer(&json!({"$type":"vc.cov.proof#eqRefl", "term":term, "lhs":self.context}))?;
        self.start = term.clone();
        self.goal = goal;
        self.initial = checked["proof"].as_str().expect("checked proof").into();
        self.current = self.initial.clone();
        self.states = BTreeMap::from([(
            self.initial.clone(),
            State {
                term,
                receipt: checked,
                history: Vec::new(),
                steps: Vec::new(),
            },
        )]);
        Ok(())
    }

    /// An entered equality is only a target; the initial theorem is reflexive.
    pub fn start_input(&mut self, text: &str) -> Result<Json> {
        let parsed = input::parse(text)?;
        let lhs = input::elaborate(self, &parsed.lhs, input::Domain::Nat)?;
        let goal = parsed
            .goal
            .as_ref()
            .map(|ast| input::elaborate(self, ast, input::Domain::Nat))
            .transpose()?
            .unwrap_or(Json::Null);
        self.seed_input(lhs, goal)?;
        self.example = "input".into();
        self.snapshot(None)
    }

    /// Check a proposed next expression through bounded polynomial certificates.
    /// Intermediate normalization states stay private, including on failure.
    pub fn next_input(&mut self, proof: &str, text: &str) -> Result<Json> {
        let parsed = input::parse(text)?;
        if parsed.goal.is_some() {
            return Err(invalid(
                "enter a single expression for the next line; use New goal for an equation",
            ));
        }
        let state = self
            .states
            .get(proof)
            .ok_or_else(|| invalid("unknown or stale proof snapshot"))?
            .clone();
        let proposed = input::elaborate(self, &parsed.lhs, input::Domain::Nat)?;
        let saved = (
            self.start.clone(),
            self.goal.clone(),
            self.initial.clone(),
            self.current.clone(),
            self.states.clone(),
        );
        let trace_start = self.session.trace.len();
        let equation = (|| {
            self.seed_input(state.term.clone(), Json::Null)?;
            let left = ring::simplify(self, None, &[])?["receipt"].clone();
            self.seed_input(proposed.clone(), Json::Null)?;
            let right = ring::simplify(self, None, &[])?["receipt"].clone();
            if key(&left["judgment"]["rhs"]["args"][1]) != key(&right["judgment"]["rhs"]["args"][1])
            {
                return Err(invalid(
                    "the bounded polynomial tactic could not prove this next line",
                ));
            }
            let reverse = self.session.infer(&json!({"$type":"vc.cov.proof#eqSymm", "premise":link(right["proof"].as_str().expect("proof CID"))}))?;
            self.join_equations(&left, &reverse)
        })();
        (
            self.start,
            self.goal,
            self.initial,
            self.current,
            self.states,
        ) = saved;
        let equation = equation?;
        self.append_equation(
            proof,
            &[],
            &equation,
            json!({"kind":"reduce", "label":"Checked next line", "path":[]}),
            trace_start,
        )
    }

    fn law(&mut self, name: &str, title: &str, parameters: &[&str], equation: Json) {
        self.law_names.push(name.to_owned());
        self.law_titles.push(title.to_owned());
        self.law_parameters
            .push(parameters.iter().map(|s| (*s).to_owned()).collect());
        self.law_equations.push(equation.clone());
        self.laws.push(quantify(equation, parameters));
    }

    fn init_laws(&mut self) {
        let u = variable("u");
        self.law(
            "add_zero",
            "Right additive identity",
            &["u"],
            eq(&self.add(&u, &self.zero), &u),
        );
        let (u, v) = (variable("u"), variable("v"));
        self.law(
            "add_comm",
            "Addition commutes",
            &["u", "v"],
            eq(&self.add(&u, &v), &self.add(&v, &u)),
        );
        let (u, v, w) = (variable("u"), variable("v"), variable("w"));
        self.law(
            "add_assoc",
            "Addition associates",
            &["u", "v", "w"],
            eq(
                &self.add(&self.add(&u, &v), &w),
                &self.add(&u, &self.add(&v, &w)),
            ),
        );
        let u = variable("u");
        self.law(
            "zero_add",
            "Left additive identity",
            &["u"],
            eq(&self.add(&self.zero, &u), &u),
        );
        let (u, v) = (variable("u"), variable("v"));
        self.law(
            "mul_comm",
            "Multiplication commutes",
            &["u", "v"],
            eq(&self.mul(&u, &v), &self.mul(&v, &u)),
        );
        let (u, v, w) = (variable("u"), variable("v"), variable("w"));
        self.law(
            "mul_assoc",
            "Multiplication associates",
            &["u", "v", "w"],
            eq(
                &self.mul(&self.mul(&u, &v), &w),
                &self.mul(&u, &self.mul(&v, &w)),
            ),
        );
        let u = variable("u");
        self.law(
            "mul_one",
            "Right multiplicative identity",
            &["u"],
            eq(&self.mul(&u, &self.one), &u),
        );
        self.law(
            "one_mul",
            "Left multiplicative identity",
            &["u"],
            eq(&self.mul(&self.one, &u), &u),
        );
        self.law(
            "mul_zero",
            "Right zero product",
            &["u"],
            eq(&self.mul(&u, &self.zero), &self.zero),
        );
        self.law(
            "zero_mul",
            "Left zero product",
            &["u"],
            eq(&self.mul(&self.zero, &u), &self.zero),
        );
        let (u, v, w) = (variable("u"), variable("v"), variable("w"));
        self.law(
            "distrib_left",
            "Multiply a sum on the left",
            &["u", "v", "w"],
            eq(
                &self.mul(&u, &self.add(&v, &w)),
                &self.add(&self.mul(&u, &v), &self.mul(&u, &w)),
            ),
        );
        self.law(
            "distrib_right",
            "Multiply a sum on the right",
            &["u", "v", "w"],
            eq(
                &self.mul(&self.add(&u, &v), &w),
                &self.add(&self.mul(&u, &w), &self.mul(&v, &w)),
            ),
        );
    }

    pub fn term(&self, proof: Option<&str>) -> Result<&Json> {
        Ok(&self
            .states
            .get(proof.unwrap_or(&self.current))
            .ok_or_else(|| invalid("unknown proof snapshot"))?
            .term)
    }

    fn display(&self, term: &Json, path: &[usize], parameters: Option<&[String]>) -> Json {
        let tag = term["$type"].as_str().unwrap_or("term");
        let kind = tag.rsplit('#').next().unwrap_or(tag);
        if kind == "const" {
            let identity = term["def"]["$link"].as_str().unwrap_or("");
            return json!({"kind":"symbol","text":self.terms.symbols.get(identity).map(String::as_str).unwrap_or("constant"),"identity":identity,"path":path,"children":[]});
        }
        if kind == "var" {
            let name = term["name"].as_str().unwrap_or("?");
            let index =
                parameters.and_then(|params| params.iter().position(|parameter| parameter == name));
            return json!({"kind":"var","text":name,"name":name,"index":index,"path":path,"children":[]});
        }
        if kind == "natLit" {
            let text = literal_value(term)
                .map(|number| number.to_string())
                .unwrap_or_else(|| "?".into());
            return json!({"kind":"numeral","text":text,"value":text,"path":path,"children":[]});
        }
        if let Some((operator, left, right)) = self.terms.binary(term) {
            let lhs = self.display(left, &[path, &[0]].concat(), parameters);
            let rhs = self.display(right, &[path, &[1]].concat(), parameters);
            let sign = match operator {
                "add" => "+",
                "mul" => "×",
                _ => "^",
            };
            let text = format!(
                "({} {sign} {})",
                lhs["text"].as_str().unwrap_or(""),
                rhs["text"].as_str().unwrap_or("")
            );
            return json!({"kind":operator,"text":text,"path":path,"children":[lhs,rhs]});
        }
        if kind == "eq" {
            let lhs = self.display(&term["args"][0], &[path, &[0]].concat(), parameters);
            let rhs = self.display(&term["args"][1], &[path, &[1]].concat(), parameters);
            let text = format!(
                "{} = {}",
                lhs["text"].as_str().unwrap_or(""),
                rhs["text"].as_str().unwrap_or("")
            );
            return json!({"kind":"eq","text":text,"path":path,"children":[lhs,rhs]});
        }
        json!({"kind":kind,"text":term.to_string(),"path":path,"children":[]})
    }

    pub fn expression(&self, term: &Json) -> Json {
        self.expression_with(term, None)
    }
    fn expression_with(&self, term: &Json, parameters: Option<&[String]>) -> Json {
        let tree = self.display(term, &[], parameters);
        json!({"text":tree["text"],"tree":tree})
    }

    pub fn snapshot(&self, proof: Option<&str>) -> Result<Json> {
        let state = self
            .states
            .get(proof.unwrap_or(&self.current))
            .ok_or_else(|| invalid("unknown proof snapshot"))?;
        let initial = &self.states[&self.initial];
        let mut history = vec![
            json!({"expression":self.expression(&self.start),"receipt":initial.receipt,"step":{"kind":"start"}}),
        ];
        history.extend(state.history.clone());
        let mut laws:Vec<Json>=self.law_names.iter().enumerate().map(|(i,name)| {
            let expression=self.expression_with(&self.law_equations[i],Some(&self.law_parameters[i]));
            json!({"index":i,"name":name,"title":self.law_titles[i],"parameters":self.law_parameters[i],"quantified":format!("∀ {} : Nat.",self.law_parameters[i].join(", ")),"text":expression["text"],"tree":expression["tree"]})
        }).collect();
        let u = variable("u");
        for (offset, name, title, equation) in [
            (
                0,
                "square",
                "Square: derived by checked power unfolding",
                eq(&self.pow(&u, &numeral(2)), &self.mul(&u, &u)),
            ),
            (
                1,
                "double",
                "Double: derived by distribution and identities",
                eq(&self.mul(&numeral(2), &u), &self.add(&u, &u)),
            ),
        ] {
            let expression = self.expression_with(&equation, Some(&["u".into()]));
            laws.push(json!({"index":self.laws.len()+offset,"name":name,"title":title,"parameters":["u"],"derived":true,"text":expression["text"],"tree":expression["tree"]}));
        }
        let goal_reached = !self.goal.is_null()
            && state.receipt["judgment"]["lhs"] == self.context
            && key(&state.receipt["judgment"]["rhs"]) == key(&eq(&self.start, &self.goal));
        for entry in &mut history {
            entry["goal_reached"] = json!(
                !self.goal.is_null()
                    && entry["receipt"]["judgment"]["lhs"] == self.context
                    && key(&entry["receipt"]["judgment"]["rhs"])
                        == key(&eq(&self.start, &self.goal))
            );
        }
        Ok(
            json!({"expression":self.expression(&state.term),"start":self.expression(&self.start),"goal":if self.goal.is_null(){Json::Null}else{self.expression(&self.goal)},"goal_reached":goal_reached,"example":self.example,"examples":[{"id":"basic","title":"An additive identity"},{"id":"polynomial","title":"Expand a square"},{"id":"polynomial-large","title":"A multivariate polynomial"}],"tactics":[],"laws":laws,"receipt":state.receipt,"history":history,"objects":self.session.list_objects()?,"trace":state.steps}),
        )
    }

    pub fn rewrite_law(
        &mut self,
        proof: &str,
        path: &[usize],
        name: &str,
        direction: &str,
    ) -> Result<Json> {
        if ["square", "double"].contains(&name) {
            return self.convert_at(proof, path, name, direction);
        }
        let index = self
            .law_names
            .iter()
            .position(|law| law == name)
            .ok_or_else(|| invalid("unknown equation law"))?;
        self.rewrite(&json!({"proof":proof,"path":path,"lemma":index,"direction":direction}))
    }

    /// Compose the ordered rewrite leaves as a balanced certificate tree.
    /// Completed power-of-two prefixes retain their CIDs as more steps arrive.
    /// Saved history receipts remain immutable; fresh replay needs logarithmic
    /// composition depth rather than one recursive frame per interactive step.
    fn compose_rewrites(&mut self, state: &State, rewritten: &Json) -> Result<(Json, Vec<Json>)> {
        fn compose(
            session: &mut Session,
            leaves: &[String],
            proofs: &mut Vec<Json>,
        ) -> Result<String> {
            if leaves.len() == 1 {
                return Ok(leaves[0].clone());
            }
            let split = leaves.len().next_power_of_two() / 2;
            let left = compose(session, &leaves[..split], proofs)?;
            let right = compose(session, &leaves[split..], proofs)?;
            if let Some(proof) = session.compositions.get(&(left.clone(), right.clone())) {
                return Ok(proof.clone());
            }
            let checked = session.infer(
                &json!({"$type":"vc.cov.proof#eqTrans","left":link(&left),"right":link(&right)}),
            )?;
            proofs.push(checked["proof"].clone());
            let address = checked["proof"].as_str().expect("proof CID").to_owned();
            session.compositions.insert((left, right), address.clone());
            Ok(address)
        }
        let mut leaves = vec![self.initial.clone()];
        for step in &state.steps {
            leaves.push(
                step["rewrite_proof"]
                    .as_str()
                    .ok_or_else(|| invalid("rewrite history has no checked equation certificate"))?
                    .to_owned(),
            );
        }
        leaves.push(rewritten["proof"].as_str().expect("proof CID").to_owned());
        let mut compositions = Vec::new();
        let address = compose(&mut self.session, &leaves, &mut compositions)?;
        let checked = self.session.replay(&address)?;
        Ok((checked, compositions))
    }

    pub fn rewrite(&mut self, request: &Json) -> Result<Json> {
        if !request.is_object() {
            return Err(invalid("request must be an object"));
        }
        let proof = match request.get("proof") {
            None | Some(Json::Null) => self.current.clone(),
            Some(Json::String(proof)) if proof.is_empty() => self.current.clone(),
            Some(Json::String(proof)) => proof.clone(),
            _ => return Err(invalid("proof must be a certificate CID string")),
        };
        let state = self
            .states
            .get(&proof)
            .ok_or_else(|| invalid("unknown proof snapshot"))?
            .clone();
        let index = request["lemma"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|i| *i < self.laws.len() + 2)
            .ok_or_else(|| invalid("unknown equation law"))?;
        let direction = match request.get("direction") {
            None => "forward",
            Some(Json::String(direction)) => direction.as_str(),
            _ => return Err(invalid("direction must be forward or backward")),
        };
        if !["forward", "backward", "reverse"].contains(&direction) {
            return Err(invalid("direction must be forward or backward"));
        }
        let path = match request.get("path") {
            Some(value) => parse_path(value)?,
            None => Vec::new(),
        };
        if index >= self.laws.len() {
            return self.convert_at(
                &proof,
                &path,
                if index == self.laws.len() {
                    "square"
                } else {
                    "double"
                },
                direction,
            );
        }
        let (selected, raw) = at_path(&self.terms, &state.term, &path)?;
        let pattern = &self.law_equations[index]["args"][usize::from(direction != "forward")];
        let arguments = match_pattern(pattern, selected, &self.law_parameters[index])?;
        let mut concrete=self.session.infer(&json!({"$type":"vc.cov.proof#allElim","premise":link(&self.assumptions),"index":index}))?;
        let mut primitives = vec![concrete["proof"].clone()];
        for argument in &arguments {
            concrete=self.session.infer(&json!({"$type":"vc.cov.proof#forallElim","premise":link(concrete["proof"].as_str().expect("proof CID")),"arg":argument}))?;
            primitives.push(concrete["proof"].clone());
        }
        if direction != "forward" {
            concrete=self.session.infer(&json!({"$type":"vc.cov.proof#eqSymm","premise":link(concrete["proof"].as_str().expect("proof CID"))}))?;
            primitives.push(concrete["proof"].clone());
        }
        let rewritten=self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(concrete["proof"].as_str().expect("proof CID")),"term":state.term,"path":raw}))?;
        let (checked, compositions) = self.compose_rewrites(&state, &rewritten)?;
        let after = rewritten["judgment"]["rhs"]["args"][1].clone();
        primitives.push(rewritten["proof"].clone());
        primitives.extend(compositions);
        let args:Vec<Json>=self.law_parameters[index].iter().zip(&arguments).map(|(parameter,argument)| {
            let expression=self.expression(argument);
            json!({"parameter":parameter,"term":argument,"text":expression["text"],"tree":expression["tree"]})
        }).collect();
        let step = json!({"kind":"rewrite","lemma":index,"law":self.law_names[index],"path":path,"direction":if direction=="forward"{"forward"}else{"backward"},"before":self.expression(&state.term)["text"],"after":self.expression(&after)["text"],"arguments":args,"primitive_proofs":primitives,"equation_proof":concrete["proof"],"rewrite_proof":rewritten["proof"]});
        let mut history = state.history;
        history.push(json!({"expression":self.expression(&after),"receipt":checked,"step":step}));
        let mut steps = state.steps;
        steps.push(step);
        let address = checked["proof"].as_str().expect("proof CID").to_owned();
        self.states.insert(
            address.clone(),
            State {
                term: after,
                receipt: checked,
                history,
                steps,
            },
        );
        self.current = address;
        self.snapshot(None)
    }

    /// Ask the kernel to reduce one numeral operation or literal exponent.
    /// The equation is then rewritten and composed just like a law instance.
    pub fn reduce_at(&mut self, proof: &str, path: &[usize]) -> Result<Json> {
        let state = self
            .states
            .get(proof)
            .ok_or_else(|| invalid("unknown proof snapshot"))?
            .clone();
        let (selected, raw) = at_path(&self.terms, &state.term, path)?;
        let selected = selected.clone();
        let trace_start = self.session.trace.len();
        let symbolic_power =
            self.terms
                .binary(&selected)
                .is_some_and(|(operator, base, exponent)| {
                    operator == "pow"
                        && literal_value(base).is_none()
                        && literal_value(exponent).is_some()
                });
        let equation = if symbolic_power {
            self.power_equation(&selected)?
        } else {
            self.session.infer(
                &json!({"$type":"vc.cov.proof#natReduce","term":selected,"lhs":self.context}),
            )?
        };
        let mut primitives: Vec<Json> = self.session.trace[trace_start..]
            .iter()
            .map(|entry| entry["receipt"]["proof"].clone())
            .collect();
        let rewritten=self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(equation["proof"].as_str().expect("proof CID")),"term":state.term,"path":raw}))?;
        let (checked, compositions) = self.compose_rewrites(&state, &rewritten)?;
        let after = rewritten["judgment"]["rhs"]["args"][1].clone();
        primitives.push(rewritten["proof"].clone());
        primitives.extend(compositions);
        let step = json!({"kind":"reduce","label":"Numeral reduction","path":path,"before":self.expression(&state.term)["text"],"after":self.expression(&after)["text"],"primitive_proofs":primitives,"equation_proof":equation["proof"],"rewrite_proof":rewritten["proof"]});
        let mut history = state.history;
        history.push(json!({"expression":self.expression(&after),"receipt":checked,"step":step}));
        let mut steps = state.steps;
        steps.push(step);
        let address = checked["proof"].as_str().expect("proof CID").to_owned();
        self.states.insert(
            address.clone(),
            State {
                term: after,
                receipt: checked,
                history,
                steps,
            },
        );
        self.current = address;
        self.snapshot(None)
    }

    /// Record one whole checked conversion while retaining every primitive CID.
    fn append_equation(
        &mut self,
        proof: &str,
        path: &[usize],
        equation: &Json,
        mut step: Json,
        trace_start: usize,
    ) -> Result<Json> {
        let state = self
            .states
            .get(proof)
            .ok_or_else(|| invalid("unknown proof snapshot"))?
            .clone();
        let (_, raw) = at_path(&self.terms, &state.term, path)?;
        let mut primitives: Vec<Json> = self.session.trace[trace_start..]
            .iter()
            .map(|entry| entry["receipt"]["proof"].clone())
            .collect();
        let rewritten = self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite", "equation":link(equation["proof"].as_str().expect("proof CID")), "term":state.term, "path":raw}))?;
        let (checked, compositions) = self.compose_rewrites(&state, &rewritten)?;
        let after = rewritten["judgment"]["rhs"]["args"][1].clone();
        if checked["judgment"]["lhs"] != self.context
            || key(&checked["judgment"]["rhs"]) != key(&eq(&self.start, &after))
        {
            return Err(invalid("checked conversion changed the original sequent"));
        }
        primitives.push(rewritten["proof"].clone());
        primitives.extend(compositions);
        step["path"] = json!(path);
        step["before"] = self.expression(&state.term)["text"].clone();
        step["after"] = self.expression(&after)["text"].clone();
        step["primitive_proofs"] = json!(primitives);
        step["equation_proof"] = equation["proof"].clone();
        step["rewrite_proof"] = rewritten["proof"].clone();
        let mut history = state.history;
        history.push(json!({"expression":self.expression(&after),"receipt":checked,"step":step}));
        let mut steps = state.steps;
        steps.push(step);
        let address = checked["proof"].as_str().expect("proof CID").to_owned();
        self.states.insert(
            address.clone(),
            State {
                term: after,
                receipt: checked,
                history,
                steps,
            },
        );
        self.current = address;
        self.snapshot(None)
    }

    // Instantiate only an existing explicit law, then lift it through congruence.
    fn law_equation_at(&mut self, term: &Json, path: &[usize], name: &str) -> Result<Json> {
        let index = self
            .law_names
            .iter()
            .position(|law| law == name)
            .ok_or_else(|| invalid("unknown equation law"))?;
        let (selected, raw) = at_path(&self.terms, term, path)?;
        let arguments = match_pattern(
            &self.law_equations[index]["args"][0],
            selected,
            &self.law_parameters[index],
        )?;
        let mut checked = self.session.infer(&json!({"$type":"vc.cov.proof#allElim","premise":link(&self.assumptions),"index":index}))?;
        for argument in arguments {
            checked = self.session.infer(&json!({"$type":"vc.cov.proof#forallElim","premise":link(checked["proof"].as_str().expect("proof CID")),"arg":argument}))?;
        }
        if path.is_empty() {
            Ok(checked)
        } else {
            self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(checked["proof"].as_str().expect("proof CID")),"term":term,"path":raw}))
        }
    }

    /// Bidirectional square/double are derived certificates, never new axioms.
    pub fn convert_at(
        &mut self,
        proof: &str,
        path: &[usize],
        name: &str,
        direction: &str,
    ) -> Result<Json> {
        if !["forward", "backward", "reverse"].contains(&direction) {
            return Err(invalid("direction must be forward or backward"));
        }
        let state = self
            .states
            .get(proof)
            .ok_or_else(|| invalid("unknown proof snapshot"))?;
        let selected = at_path(&self.terms, &state.term, path)?.0.clone();
        let u = variable("u");
        let (equation, offset) = match name {
            "square" => (eq(&self.pow(&u, &numeral(2)), &self.mul(&u, &u)), 0),
            "double" => (eq(&self.mul(&numeral(2), &u), &self.add(&u, &u)), 1),
            _ => return Err(invalid("unknown conversion")),
        };
        let forward = direction == "forward";
        let arguments = match_pattern(
            &equation["args"][usize::from(!forward)],
            &selected,
            &["u".into()],
        )?;
        let base = &arguments[0];
        let trace_start = self.session.trace.len();
        let mut checked = if name == "square" {
            let power = self.pow(base, &numeral(2));
            let first = self.power_equation(&power)?;
            let power_one = self.pow(base, &numeral(1));
            let reduced = self.power_equation(&power_one)?;
            let current = first["judgment"]["rhs"]["args"][1].clone();
            let lifted = self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(reduced["proof"].as_str().expect("proof CID")),"term":current,"path":["arg"]}))?;
            self.join_equations(&first, &lifted)?
        } else {
            let addition = self.add(&numeral(1), &numeral(1));
            let reduced = self.session.infer(
                &json!({"$type":"vc.cov.proof#natReduce","term":addition,"lhs":self.context}),
            )?;
            let reverse = self.session.infer(&json!({"$type":"vc.cov.proof#eqSymm","premise":link(reduced["proof"].as_str().expect("proof CID"))}))?;
            let product = self.mul(&numeral(2), base);
            let mut result = self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(reverse["proof"].as_str().expect("proof CID")),"term":product,"path":["fn","arg"]}))?;
            for (path, law) in [
                (&[][..], "distrib_right"),
                (&[0][..], "one_mul"),
                (&[1][..], "one_mul"),
            ] {
                let current = result["judgment"]["rhs"]["args"][1].clone();
                let next = self.law_equation_at(&current, path, law)?;
                result = self.join_equations(&result, &next)?;
            }
            result
        };
        if !forward {
            checked = self.session.infer(&json!({"$type":"vc.cov.proof#eqSymm","premise":link(checked["proof"].as_str().expect("proof CID"))}))?;
        }
        let expected = match name {
            "square" if forward => self.mul(base, base),
            "square" => self.pow(base, &numeral(2)),
            "double" if forward => self.add(base, base),
            _ => self.mul(&numeral(2), base),
        };
        if checked["judgment"]["lhs"] != self.context
            || key(&checked["judgment"]["rhs"]) != key(&eq(&selected, &expected))
        {
            return Err(invalid("conversion certificate has an unexpected sequent"));
        }
        self.append_equation(proof, path, &checked, json!({"kind":"rewrite","law":name,"lemma":self.laws.len()+offset,"direction":if forward{"forward"}else{"backward"}}), trace_start)
    }

    fn join_equations(&mut self, left: &Json, right: &Json) -> Result<Json> {
        self.session.infer(&json!({"$type":"vc.cov.proof#eqTrans","left":link(left["proof"].as_str().expect("proof CID")),"right":link(right["proof"].as_str().expect("proof CID"))}))
    }

    // Derive a whole-term equation for a single checked primitive at a raw path.
    fn primitive_at(&mut self, term: &Json, path: &[&str], rule: &str) -> Result<Json> {
        let selected = path.iter().fold(term, |term, field| &term[*field]);
        let equation = self.session.infer(
            &json!({"$type":format!("vc.cov.proof#{rule}"),"term":selected,"lhs":self.context}),
        )?;
        if path.is_empty() {
            return Ok(equation);
        }
        self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(equation["proof"].as_str().expect("proof CID")),"term":term,"path":path}))
    }

    // Delta then two beta reductions expose an ordinary curried definition.
    fn unfold_binary_definition(&mut self, term: &Json) -> Result<Json> {
        let mut result = self.primitive_at(term, &["fn", "fn"], "defElim")?;
        for path in [&["fn"][..], &[][..]] {
            let current = result["judgment"]["rhs"]["args"][1].clone();
            let next = self.primitive_at(&current, path, "betaReduce")?;
            result = self.join_equations(&result, &next)?;
        }
        Ok(result)
    }

    // Preserve a useful polynomial shape using generic checked reduction rules.
    // No arithmetic symbol or caller-proposed answer is interpreted by the TCB.
    fn power_equation(&mut self, term: &Json) -> Result<Json> {
        let (base, exponent) = self
            .terms
            .binary(term)
            .filter(|(operator, _, _)| *operator == "pow")
            .map(|(_, base, exponent)| (base.clone(), literal_value(exponent)))
            .ok_or_else(|| invalid("selected term is not a standard power"))?;
        let exponent =
            exponent.ok_or_else(|| invalid("power unfolding requires a natural literal"))?;
        let mut result = self.unfold_binary_definition(term)?;
        let current = result["judgment"]["rhs"]["args"][1].clone();
        let step = self.primitive_at(&current, &[], "natrecReduce")?;
        result = self.join_equations(&result, &step)?;
        if exponent.is_zero() {
            return Ok(result);
        }

        for path in [&["fn"][..], &[][..]] {
            let current = result["judgment"]["rhs"]["args"][1].clone();
            let step = self.primitive_at(&current, path, "betaReduce")?;
            result = self.join_equations(&result, &step)?;
        }
        let current = result["judgment"]["rhs"]["args"][1].clone();
        let step = if exponent == Nat::from(1u8) {
            self.primitive_at(&current, &["arg"], "natrecReduce")?
        } else {
            let predecessor = exponent
                .checked_sub(&Nat::from(1u8))
                .expect("positive exponent");
            let power = self.pow(&base, &covalence_math_nat::literal(&predecessor));
            let unfolded = self.unfold_binary_definition(&power)?;
            let reverse = self.session.infer(&json!({"$type":"vc.cov.proof#eqSymm","premise":link(unfolded["proof"].as_str().expect("proof CID"))}))?;
            self.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(reverse["proof"].as_str().expect("proof CID")),"term":current,"path":["arg"]}))?
        };
        result = self.join_equations(&result, &step)?;
        if exponent == Nat::from(1u8) {
            // This interface has explicit ring assumptions; retain them exactly
            // when using the already displayed multiplicative identity.
            let index = self
                .law_names
                .iter()
                .position(|name| name == "mul_one")
                .expect("standard identity law");
            let projected = self.session.infer(&json!({"$type":"vc.cov.proof#allElim","premise":link(&self.assumptions),"index":index}))?;
            let identity = self.session.infer(&json!({"$type":"vc.cov.proof#forallElim","premise":link(projected["proof"].as_str().expect("proof CID")),"arg":base}))?;
            result = self.join_equations(&result, &identity)?;
        }
        Ok(result)
    }

    pub fn objects(&self) -> Result<Json> {
        self.session.list_objects()
    }
    pub fn inspect(&self, address: &str) -> Result<Json> {
        self.session.inspect(address)
    }
    /// Address inline syntax for browsing without turning it into a premise.
    pub fn inspect_target(
        &mut self,
        proof: Option<&str>,
        target: &str,
        path: &[usize],
    ) -> Result<Json> {
        let proof = proof.unwrap_or(&self.current).to_owned();
        let state = self
            .states
            .get(&proof)
            .ok_or_else(|| invalid("unknown proof snapshot"))?;
        let address = match target {
            "certificate" => proof.clone(),
            "subterm" | "proposition" | "judgment" => {
                let value = match target {
                    "subterm" => at_path(&self.terms, &state.term, path)?.0.clone(),
                    "proposition" => state.receipt["judgment"]["rhs"].clone(),
                    _ => state.receipt["judgment"].clone(),
                };
                self.session.intern(&value, target)?
            }
            _ => return Err(invalid("unknown inspection target")),
        };
        let mut inspected = self.session.inspect(&address)?;
        inspected["target"] = json!(target);
        inspected["proof"] = json!(proof);
        Ok(inspected)
    }
    pub fn replay_fresh(&self, proof: Option<&str>) -> Result<Json> {
        self.session.replay_fresh(proof.unwrap_or(&self.current))
    }

    pub fn bundle(&mut self, proof: Option<&str>) -> Result<Json> {
        let proof = proof.unwrap_or(&self.current).to_owned();
        let cid = proof.parse()?;
        let bundle = host::certificate_bundle(&mut self.session.kernel, &cid)?;
        let checked = self.session.replay(&proof)?;
        Ok(json!({"bundle":bundle,"receipt":checked}))
    }

    pub fn register_component(
        &mut self,
        proof: &str,
        data: &[u8],
        program: Option<Json>,
    ) -> Result<Json> {
        let expected = self.session.kernel.replay(&proof.parse()?)?;
        let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
        let checked = host::run_component(&mut fresh, data, "", Some(&expected.judgment))?;
        if checked != expected {
            return Err(invalid("component returned a different proof certificate"));
        }
        let checked = receipt(&checked)?;
        let address = host::component_cid(data).to_string();
        let bundle = host::certificate_bundle(&mut self.session.kernel, &proof.parse()?)?;
        let dependencies: Vec<Json> = bundle["blocks"]
            .as_array()
            .expect("bundle blocks")
            .iter()
            .map(|block| json!({"$link":block["cid"]}))
            .collect();
        let manifest = json!({"component":link(&address),"proof":link(proof),"judgment":checked["judgment"],"dependencies":dependencies,"checker":"covalence-kernel-v0","abi":"covalence:kernel/proof@0.1.0"});
        let mut files = BTreeMap::from([
            (
                "component.wasm".to_owned(),
                Download {
                    bytes: data.to_vec(),
                    content_type: "application/wasm",
                },
            ),
            (
                "certificate.json".to_owned(),
                Download {
                    bytes: serde_json::to_vec_pretty(
                        &json!({"manifest":manifest,"bundle":bundle}),
                    )?,
                    content_type: "application/json",
                },
            ),
        ]);
        let mut response = json!({"component_cid":address,"component_url":format!("/api/exports/{address}/component.wasm"),"certificate_url":format!("/api/exports/{address}/certificate.json"),"receipt":checked});
        if let Some(program) = program {
            files.insert(
                "program.json".to_owned(),
                Download {
                    bytes: serde_json::to_vec_pretty(&program)?,
                    content_type: "application/json",
                },
            );
            response["ir_url"] = json!(format!("/api/exports/{address}/program.json"));
        }
        self.exports.insert(
            address,
            Export {
                files,
                receipt: checked,
            },
        );
        Ok(response)
    }

    pub fn export(&mut self, proof: Option<&str>) -> Result<Json> {
        let proof = proof.unwrap_or(&self.current).to_owned();
        let bundle = host::certificate_bundle(&mut self.session.kernel, &proof.parse()?)?;
        let generated = covalence_proof_wasm::generate_json(&bundle.to_string())?;
        self.register_component(
            &proof,
            &generated.bytes,
            Some(serde_json::to_value(generated.program)?),
        )
    }

    /// Optional legacy Rust-template experiment, separate from the direct emitter.
    pub fn export_rust(&mut self, proof: Option<&str>) -> Result<Json> {
        fn source(directory: &Path) -> std::io::Result<Option<Vec<u8>>> {
            for item in fs::read_dir(directory)? {
                let path = item?.path();
                if path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
                if path.is_dir() {
                    if let Some(bytes) = source(&path)? {
                        return Ok(Some(bytes));
                    }
                } else if path.file_name().is_some_and(|name| name == "lib.rs") {
                    return Ok(Some(fs::read(path)?));
                }
            }
            Ok(None)
        }
        let proof = proof.unwrap_or(&self.current).to_owned();
        let directory = tempfile::tempdir()?;
        let exported =
            host::build_export(&mut self.session.kernel, &proof.parse()?, directory.path())?;
        let mut response = self.register_component(&proof, &exported.bytes, None)?;
        let address = response["component_cid"]
            .as_str()
            .expect("component CID")
            .to_owned();
        if let Some(bytes) = source(&directory.path().join("source"))? {
            self.exports
                .get_mut(&address)
                .expect("registered export")
                .files
                .insert(
                    "proof.rs".to_owned(),
                    Download {
                        bytes,
                        content_type: "text/plain; charset=utf-8",
                    },
                );
            response["source_url"] = json!(format!("/api/exports/{address}/proof.rs"));
        }
        Ok(response)
    }

    pub fn run_component(&mut self, address: &str) -> Result<Json> {
        let exported = self
            .exports
            .get(address)
            .ok_or_else(|| invalid("unknown exported component"))?;
        let expected = Value::from_json(&exported.receipt["judgment"].to_string())?;
        let checked = receipt(&host::run_component(
            &mut self.session.kernel,
            &exported.files["component.wasm"].bytes,
            "",
            Some(&expected),
        )?)?;
        if checked != exported.receipt {
            return Err(invalid("component returned a different proof certificate"));
        }
        Ok(json!({"receipt":checked,"component_cid":address}))
    }

    pub fn download(&self, address: &str, name: &str) -> Result<(&[u8], &str)> {
        let file = self
            .exports
            .get(address)
            .and_then(|export| export.files.get(name))
            .ok_or_else(|| invalid("unknown exported file"))?;
        Ok((&file.bytes, file.content_type))
    }
}

pub fn parse_path(value: &Json) -> Result<Vec<usize>> {
    value
        .as_array()
        .ok_or_else(|| invalid("path must be a list"))?
        .iter()
        .map(|value| {
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n <= 1)
                .ok_or_else(|| invalid("an expression path contains only 0 or 1"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_context_preserves_every_assumption_at_the_conversion_boundary() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let displayed_laws = json!({"$type":"vc.cov.tm#all","args":app.laws});
        assert_ne!(displayed_laws, app.context);
        assert_eq!(
            app.context,
            covalence_math_hol::canonical_syntax(&displayed_laws)
        );
        app.start_input("2+3=5")?;
        let seed = app.current.clone();
        let before = app.snapshot(None)?;
        let original_context = app.context.clone();
        let trace_start = app.session.trace.len();
        let equation = app.session.infer(&json!({
            "$type":"vc.cov.proof#natReduce", "term":app.start, "lhs":displayed_laws
        }))?;
        assert_eq!(equation["judgment"]["lhs"], original_context);

        // This is a checked equality with the same conclusion but fewer
        // assumptions. It cannot be composed into the seeded full sequent.
        let truth_context = json!({"$type":"vc.cov.tm#all", "args":[]});
        let weaker = app.session.infer(&json!({
            "$type":"vc.cov.proof#natReduce", "term":app.start, "lhs":truth_context
        }))?;
        assert!(
            app.append_equation(&seed, &[], &weaker, json!({}), trace_start)
                .is_err()
        );
        assert_eq!(app.current, seed);
        assert_eq!(app.snapshot(None)?["history"], before["history"]);

        // Complete-context validation also refuses an otherwise valid
        // certificate when the app's expected assumptions have changed.
        app.context = truth_context;
        assert!(
            app.append_equation(&seed, &[], &equation, json!({}), trace_start)
                .is_err()
        );
        assert_eq!(app.current, seed);
        assert_eq!(app.snapshot(None)?["history"], before["history"]);
        app.context = original_context.clone();

        let checked = app.append_equation(&seed, &[], &equation, json!({}), trace_start)?;
        assert_eq!(checked["receipt"]["judgment"]["lhs"], original_context);
        assert_eq!(
            checked["receipt"]["judgment"]["rhs"],
            eq(&app.start, &numeral(5))
        );
        assert_eq!(checked["goal_reached"], true);
        assert_eq!(app.replay_fresh(None)?, checked["receipt"]);
        Ok(())
    }

    #[test]
    fn basic_rewrites_are_generic_quantified_and_replay_fresh() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        assert!(
            app.laws
                .iter()
                .all(|law| law["$type"] == "vc.cov.tm#forall")
        );
        let seed = app.initial.clone();
        let first = app.rewrite_law(&seed, &[0], "add_zero", "forward")?;
        assert_eq!(first["expression"]["text"], "(a + b)");
        let proof = app.current.clone();
        let second = app.rewrite_law(&proof, &[], "add_comm", "forward")?;
        assert_eq!(second["expression"]["text"], "(b + a)");
        let proof = app.current.clone();
        let third = app.rewrite_law(&proof, &[], "add_comm", "forward")?;
        assert_eq!(third["expression"]["text"], "(a + b)");
        assert_eq!(third["receipt"]["judgment"]["lhs"], app.context);
        assert_eq!(third["receipt"]["judgment"]["rhs"]["args"][0], app.start);
        assert_eq!(app.replay_fresh(None)?, third["receipt"]);
        assert_eq!(
            app.snapshot(Some(&seed))?["history"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn refused_rewrites_and_wrong_match_proposals_do_not_advance_state() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let seed = app.initial.clone();
        assert!(
            app.rewrite_law(&seed, &[0, 1], "mul_zero", "backward")
                .is_err()
        );
        assert!(app.rewrite(&json!({"path":[true],"lemma":0})).is_err());
        assert!(app.rewrite_law(&seed, &[], "add_zero", "forward").is_err());
        let law = app.session.infer(
            &json!({"$type":"vc.cov.proof#allElim","premise":link(&app.assumptions),"index":0}),
        )?;
        let wrong=app.session.infer(&json!({"$type":"vc.cov.proof#forallElim","premise":link(law["proof"].as_str().unwrap()),"arg":app.zero}))?;
        assert!(app.session.infer(&json!({"$type":"vc.cov.proof#eqRewrite","equation":link(wrong["proof"].as_str().unwrap()),"term":app.start,"path":["fn","arg"]})).is_err());
        assert_eq!(app.current, seed);
        Ok(())
    }

    #[test]
    fn matching_repeated_parameters_and_symbols_uses_identity() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let a = app.symbol("a", None)?;
        let b = app.symbol("b", None)?;
        let pattern = &app.law_equations[10]["args"][1];
        let valid = app.add(&app.mul(&a, &b), &app.mul(&a, &app.one));
        assert_eq!(
            match_pattern(pattern, &valid, &app.law_parameters[10])?,
            vec![a.clone(), b.clone(), app.one.clone()]
        );
        let invalid_term = app.add(&app.mul(&a, &b), &app.mul(&b, &app.one));
        assert!(match_pattern(pattern, &invalid_term, &app.law_parameters[10]).is_err());
        let impostor = app.symbol("another-zero", Some("0"))?;
        assert_ne!(key(&impostor), key(&app.zero));
        assert!(
            match_pattern(
                &app.law_equations[0]["args"][0],
                &app.add(&a, &impostor),
                &app.law_parameters[0]
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn square_proof_exports_replays_and_executes_exact_certificate() -> Result<()> {
        let mut app = Algebra::new("polynomial")?;
        for (path, name) in [
            (&[][..], "distrib_right"),
            (&[0][..], "distrib_left"),
            (&[0, 1][..], "mul_one"),
            (&[1][..], "one_mul"),
            (&[][..], "add_assoc"),
        ] {
            app.rewrite_law(&app.current.clone(), path, name, "forward")?;
        }
        let snapshot = app.snapshot(None)?;
        assert_eq!(snapshot["goal_reached"], true);
        assert_eq!(snapshot["history"].as_array().unwrap().len(), 6);
        assert_eq!(app.replay_fresh(None)?, snapshot["receipt"]);
        let exported = app.export(None)?;
        assert_eq!(exported["receipt"], snapshot["receipt"]);
        let address = exported["component_cid"].as_str().unwrap();
        assert_eq!(app.run_component(address)?["receipt"], snapshot["receipt"]);
        let generated = covalence_proof_wasm::generate_json(
            &app.bundle(Some(&app.initial.clone()))?["bundle"].to_string(),
        )?;
        let current = app.current.clone();
        assert!(
            app.register_component(&current, &generated.bytes, None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn numeral_reduction_and_power_unfolding_are_checked_steps() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let x = app.symbol("x", None)?;
        app.start = app.add(
            &app.mul(&numeral(2), &numeral(3)),
            &app.pow(&x, &numeral(2)),
        );
        let seed = app
            .session
            .infer(&json!({"$type":"vc.cov.proof#eqRefl","term":app.start,"lhs":app.context}))?;
        app.initial = seed["proof"].as_str().unwrap().to_owned();
        app.current = app.initial.clone();
        app.states.clear();
        app.states.insert(
            app.initial.clone(),
            State {
                term: app.start.clone(),
                receipt: seed,
                history: Vec::new(),
                steps: Vec::new(),
            },
        );
        let first = app.reduce_at(&app.current.clone(), &[0])?;
        assert_eq!(first["expression"]["tree"]["children"][0]["value"], "6");
        assert_eq!(first["history"][1]["step"]["kind"], "reduce");
        assert!(first["history"][1]["step"].get("lemma").is_none());
        let unfolded = app.reduce_at(&app.current.clone(), &[1])?;
        assert_eq!(unfolded["expression"]["tree"]["children"][1]["kind"], "mul");
        assert_eq!(unfolded["receipt"]["judgment"]["lhs"], app.context);
        assert_eq!(app.replay_fresh(None)?, unfolded["receipt"]);
        let exported = app.export(None)?;
        assert_eq!(
            app.run_component(exported["component_cid"].as_str().unwrap())?["receipt"],
            unfolded["receipt"]
        );
        Ok(())
    }

    #[test]
    fn arbitrary_precision_numerals_compute_and_export_without_json_rounding() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let large = Nat::from(2u8).pow(256);
        app.start = app.add(&covalence_math_nat::literal(&large), &numeral(3));
        let seed = app
            .session
            .infer(&json!({"$type":"vc.cov.proof#eqRefl","term":app.start,"lhs":app.context}))?;
        app.initial = seed["proof"].as_str().unwrap().to_owned();
        app.current = app.initial.clone();
        app.states = BTreeMap::from([(
            app.initial.clone(),
            State {
                term: app.start.clone(),
                receipt: seed,
                history: Vec::new(),
                steps: Vec::new(),
            },
        )]);
        let expected = &large + &Nat::from(3u8);
        let result = app.reduce_at(&app.current.clone(), &[])?;
        assert_eq!(result["expression"]["tree"]["value"], expected.to_string());
        assert_eq!(literal_value(app.term(None)?), Some(expected));
        assert_eq!(result["receipt"]["judgment"]["lhs"], app.context);
        assert_eq!(app.replay_fresh(None)?, result["receipt"]);
        let exported = app.export(None)?;
        assert_eq!(
            app.run_component(exported["component_cid"].as_str().unwrap())?["receipt"],
            result["receipt"]
        );
        Ok(())
    }

    #[test]
    fn operator_display_names_never_supply_computation_authority() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let impostor = app.terms.declare(
            &mut app.session,
            "add",
            &function(&nat(), &function(&nat(), &nat())),
            Some("+"),
        )?;
        let expression = Terms::apply(&impostor, &numeral(2), &numeral(3));
        assert!(app.terms.binary(&expression).is_none());
        assert!(
            app.session
                .infer(&json!({"$type":"vc.cov.proof#natReduce","term":expression}))
                .is_err()
        );
        let actual = app.add(&numeral(2), &numeral(3));
        let checked = app
            .session
            .infer(&json!({"$type":"vc.cov.proof#natReduce","term":actual}))?;
        assert_eq!(
            literal_value(&checked["judgment"]["rhs"]["args"][1]),
            Some(Nat::from(5u8))
        );
        assert!(
            app.session
                .infer(
                    &json!({"$type":"vc.cov.proof#natReduce","term":actual,"result":numeral(99)})
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn inspecting_inline_syntax_addresses_data_without_granting_proof_authority() -> Result<()> {
        let mut app = Algebra::new("basic")?;
        let seed = app.current.clone();
        let checked = app.rewrite_law(&seed, &[0], "add_zero", "forward")?["receipt"].clone();
        let current = app.current.clone();
        for (proof, path) in [(seed.as_str(), &[0, 1][..]), (current.as_str(), &[0][..])] {
            let state = app.states[proof].clone();
            for target in ["certificate", "subterm", "proposition", "judgment"] {
                let inspected = app.inspect_target(Some(proof), target, path)?;
                let cid = inspected["cid"].as_str().unwrap();
                assert_eq!(
                    Value::from_json(&inspected["value"].to_string())?
                        .cid()?
                        .to_string(),
                    cid
                );
                match target {
                    "certificate" => assert_eq!(cid, proof),
                    "subterm" => assert_eq!(
                        inspected["value"],
                        *at_path(&app.terms, &state.term, path)?.0
                    ),
                    "proposition" => {
                        assert_eq!(inspected["value"], state.receipt["judgment"]["rhs"])
                    }
                    _ => assert_eq!(inspected["value"], state.receipt["judgment"]),
                }
                if target != "certificate" {
                    assert!(app.session.kernel.replay(&cid.parse()?).is_err());
                }
            }
        }
        assert!(app.inspect_target(Some(&seed), "subterm", &[9]).is_err());
        assert!(app.inspect_target(Some(&seed), "unknown", &[]).is_err());
        assert!(
            app.inspect_target(Some("unknown"), "certificate", &[])
                .is_err()
        );
        assert_eq!(app.current, current);
        assert_eq!(app.replay_fresh(None)?, checked);
        Ok(())
    }
}
