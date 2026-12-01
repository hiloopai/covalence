//! A bounded surface-syntax game. Every move is a proposal to the HOL writer;
//! only a checked receipt changes the visible history.
use crate::{Json, Result, invalid, receipt};
use base64::{Engine, engine::general_purpose::STANDARD};
use covalence_cas_memory::MemoryCas;
use covalence_kernel::KernelSession;
use covalence_math_hol::{self as hol, Hol};
use covalence_wasm_runtime as host;
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};

pub const MAX_ATOMS: usize = 4;
pub const MAX_NODES: usize = 48;
pub const MAX_PROOF_STEPS: usize = 256;
const MAX_TERM_BYTES: usize = 96 * 1024;

/// These paths are surface paths, never paths into the encoded implication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Formula {
    Atom(String),
    Bool(bool),
    Not(Box<Formula>),
    And(Box<Formula>, Box<Formula>),
    Or(Box<Formula>, Box<Formula>),
    Imp(Box<Formula>, Box<Formula>),
    Iff(Box<Formula>, Box<Formula>),
}
impl Formula {
    pub fn term(&self) -> Json {
        match self {
            Self::Atom(name) => hol::variable(name, &hol::bool_type()),
            Self::Bool(value) => hol::boolean(*value),
            Self::Not(a) => hol::not(&a.term()),
            Self::And(a, b) => hol::all(&[a.term(), b.term()]),
            Self::Or(a, b) => hol::or(&a.term(), &b.term()),
            Self::Imp(a, b) => hol::imp(&a.term(), &b.term()),
            Self::Iff(a, b) => hol::equal(&[a.term(), b.term()]),
        }
    }
    fn names(&self, names: &mut BTreeSet<String>) {
        if let Self::Atom(name) = self {
            names.insert(name.clone());
        }
        for child in self.children() {
            child.names(names);
        }
    }
    pub fn atoms(&self) -> Vec<Json> {
        let mut names = BTreeSet::new();
        self.names(&mut names);
        names
            .into_iter()
            .map(|name| hol::variable(&name, &hol::bool_type()))
            .collect()
    }
    fn children(&self) -> Vec<&Self> {
        match self {
            Self::Not(a) => vec![a],
            Self::And(a, b) | Self::Or(a, b) | Self::Imp(a, b) | Self::Iff(a, b) => vec![a, b],
            _ => vec![],
        }
    }
    fn nodes(&self) -> usize {
        1 + self.children().iter().map(|c| c.nodes()).sum::<usize>()
    }
    fn depth(&self) -> usize {
        1 + self.children().iter().map(|c| c.depth()).max().unwrap_or(0)
    }
    fn json(&self) -> Json {
        match self {
            Self::Atom(name) => json!({"kind":"atom","name":name,"children":[]}),
            Self::Bool(value) => json!({"kind":"bool","value":value,"children":[]}),
            _ => {
                json!({"kind":match self { Self::Not(_) => "not",Self::And(..)=>"and",Self::Or(..)=>"or",Self::Imp(..)=>"imp",_=>"iff" },"children":self.children().iter().map(|c|c.json()).collect::<Vec<_>>() })
            }
        }
    }
    fn at(&self, path: &[usize]) -> Result<&Self> {
        if let Some((first, rest)) = path.split_first() {
            self.children()
                .get(*first)
                .ok_or_else(|| invalid("unknown visible subterm"))?
                .at(rest)
        } else {
            Ok(self)
        }
    }
    fn replace(&self, path: &[usize], replacement: &Self) -> Result<Self> {
        if path.is_empty() {
            return Ok(replacement.clone());
        }
        let (index, rest) = (path[0], &path[1..]);
        let mut children = self
            .children()
            .iter()
            .map(|c| (*c).clone())
            .collect::<Vec<_>>();
        let child = children
            .get_mut(index)
            .ok_or_else(|| invalid("unknown visible subterm"))?;
        *child = child.replace(rest, replacement)?;
        Ok(match self {
            Self::Not(_) => not(children.remove(0)),
            Self::And(..) => and(children[0].clone(), children[1].clone()),
            Self::Or(..) => or(children[0].clone(), children[1].clone()),
            Self::Imp(..) => imp(children[0].clone(), children[1].clone()),
            Self::Iff(..) => iff(children[0].clone(), children[1].clone()),
            _ => return Err(invalid("atomic formula has no children")),
        })
    }
    // Implication and negation duplicate their operands in the kernel encoding.
    // Bound their expansion before allocating JSON, including rejected inputs.
    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Atom(_) => 160,
            Self::Bool(_) => 64,
            Self::Not(a) => a.estimated_bytes().saturating_mul(2).saturating_add(160),
            Self::And(a, b) | Self::Iff(a, b) => a
                .estimated_bytes()
                .saturating_add(b.estimated_bytes())
                .saturating_add(64),
            Self::Imp(a, b) => a
                .estimated_bytes()
                .saturating_mul(2)
                .saturating_add(b.estimated_bytes())
                .saturating_add(128),
            Self::Or(a, b) => a
                .estimated_bytes()
                .saturating_add(b.estimated_bytes())
                .saturating_mul(4)
                .saturating_add(960),
        }
    }
    fn validate(&self) -> Result<()> {
        if self.nodes() > MAX_NODES || self.depth() > 24 {
            return Err(invalid("formula limit: 48 nodes and 24 levels"));
        }
        if self.atoms().len() > MAX_ATOMS {
            return Err(invalid("formula limit: four distinct Boolean atoms"));
        }
        if self.estimated_bytes() > MAX_TERM_BYTES || self.term().to_string().len() > MAX_TERM_BYTES
        {
            return Err(invalid("encoded formula exceeds the work budget"));
        }
        Ok(())
    }
}
fn not(a: Formula) -> Formula {
    Formula::Not(Box::new(a))
}
fn and(a: Formula, b: Formula) -> Formula {
    Formula::And(Box::new(a), Box::new(b))
}
fn or(a: Formula, b: Formula) -> Formula {
    Formula::Or(Box::new(a), Box::new(b))
}
fn imp(a: Formula, b: Formula) -> Formula {
    Formula::Imp(Box::new(a), Box::new(b))
}
fn iff(a: Formula, b: Formula) -> Formula {
    Formula::Iff(Box::new(a), Box::new(b))
}

/// Conventional Boolean input; parsing does not make any theorem or assumption.
pub fn parse_formula(text: &str) -> Result<Formula> {
    if text.len() > 512 {
        return Err(invalid("formula input limit: 512 bytes"));
    }
    let mut parser = Parser {
        text,
        pos: 0,
        depth: 0,
        nodes: 0,
    };
    let formula = parser.expression(0)?;
    parser.space();
    if parser.pos != text.len() {
        return Err(invalid(format!(
            "unexpected input at character {}",
            parser.pos + 1
        )));
    }
    formula.validate()?;
    Ok(formula)
}
struct Parser<'a> {
    text: &'a str,
    pos: usize,
    depth: usize,
    nodes: usize,
}
impl Parser<'_> {
    fn space(&mut self) {
        while self.text[self.pos..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
        {
            self.pos += self.text[self.pos..]
                .chars()
                .next()
                .expect("checked")
                .len_utf8();
        }
    }
    fn take(&mut self, token: &str) -> bool {
        self.space();
        if self.text[self.pos..].starts_with(token) {
            self.pos += token.len();
            true
        } else {
            false
        }
    }
    fn expression(&mut self, minimum: u8) -> Result<Formula> {
        self.depth += 1;
        self.nodes += 1;
        if self.depth > 24 || self.nodes > MAX_NODES {
            return Err(invalid("formula limit: 48 nodes and 24 levels"));
        }
        let mut lhs = if self.take("!") || self.take("¬") {
            not(self.expression(5)?)
        } else if self.take("(") {
            let inner = self.expression(0)?;
            if !self.take(")") {
                return Err(invalid("expected closing parenthesis"));
            }
            inner
        } else {
            self.space();
            let start = self.pos;
            while self.text[self.pos..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
            {
                self.pos += 1;
            }
            let name = &self.text[start..self.pos];
            match name {
                "true" => Formula::Bool(true),
                "false" => Formula::Bool(false),
                "" => {
                    if self.take("⊤") {
                        Formula::Bool(true)
                    } else if self.take("⊥") {
                        Formula::Bool(false)
                    } else {
                        return Err(invalid(format!(
                            "expected formula at character {}",
                            self.pos + 1
                        )));
                    }
                }
                _ if name.len() <= 24 => Formula::Atom(name.into()),
                _ => return Err(invalid("atom names must have at most 24 ASCII letters")),
            }
        };
        loop {
            self.space();
            let rest = &self.text[self.pos..];
            let operator = [
                ("<=>", 1, 1, "iff"),
                ("<->", 1, 1, "iff"),
                ("⇔", 1, 1, "iff"),
                ("=>", 2, 2, "imp"),
                ("->", 2, 2, "imp"),
                ("⇒", 2, 2, "imp"),
                ("=", 1, 1, "iff"),
                ("||", 3, 4, "or"),
                ("∨", 3, 4, "or"),
                ("&&", 4, 5, "and"),
                ("∧", 4, 5, "and"),
            ]
            .into_iter()
            .find(|(token, ..)| rest.starts_with(token));
            let Some((token, left, right, kind)) = operator else {
                break;
            };
            if left < minimum {
                break;
            }
            self.pos += token.len();
            self.nodes += 1;
            if self.nodes > MAX_NODES {
                return Err(invalid("formula limit: 48 nodes"));
            }
            let rhs = self.expression(right)?;
            lhs = match kind {
                "iff" => iff(lhs, rhs),
                "imp" => imp(lhs, rhs),
                "and" => and(lhs, rhs),
                _ => or(lhs, rhs),
            };
        }
        self.depth -= 1;
        Ok(lhs)
    }
}

#[derive(Clone)]
struct Move {
    rule: &'static str,
    label: &'static str,
    direction: &'static str,
    description: &'static str,
    result: Formula,
}
impl Move {
    fn json(&self) -> Json {
        json!({"rule":self.rule,"label":self.label,"direction":self.direction,"description":self.description,"result":self.result.json(),"requires_operand":self.direction=="reverse"&&matches!(self.label,"compl"|"absorb")})
    }
}
fn moves(formula: &Formula, atom: &Formula) -> Vec<Move> {
    use Formula::*;
    let mut output = Vec::new();
    let mut add = |rule, label, direction, description, result| {
        output.push(Move {
            rule,
            label,
            direction,
            description,
            result,
        })
    };
    match formula {
        Imp(a, b) => add(
            "imp",
            "imp",
            "forward",
            "Expand implication",
            or(not((**a).clone()), (**b).clone()),
        ),
        Or(a, b) if matches!(&**a, Not(_)) => {
            if let Not(p) = &**a {
                add(
                    "imp",
                    "imp",
                    "reverse",
                    "Fold implication",
                    imp((**p).clone(), (**b).clone()),
                );
            }
        }
        _ => (),
    }
    if let Not(a) = formula
        && let Not(p) = &**a
    {
        add(
            "dneg",
            "dneg",
            "forward",
            "Remove double negation",
            (**p).clone(),
        );
    }
    add(
        "dneg",
        "dneg",
        "reverse",
        "Introduce double negation",
        not(not(formula.clone())),
    );
    if let Not(a) = formula {
        match &**a {
            And(p, q) => add(
                "demorgan-and",
                "demorgan",
                "forward",
                "Negate conjunction",
                or(not((**p).clone()), not((**q).clone())),
            ),
            Or(p, q) => add(
                "demorgan-or",
                "demorgan",
                "forward",
                "Negate disjunction",
                and(not((**p).clone()), not((**q).clone())),
            ),
            _ => (),
        }
    }
    if let And(a, b) | Or(a, b) = formula {
        let is_and = matches!(formula, And(..));
        let join = if is_and { and } else { or };
        let dual = if is_and { or } else { and };
        add(
            "comm",
            "comm",
            "forward",
            "Swap operands",
            join((**b).clone(), (**a).clone()),
        );
        add(
            "comm",
            "comm",
            "reverse",
            "Swap operands",
            join((**b).clone(), (**a).clone()),
        );
        if let Not(p) = &**a
            && let Not(q) = &**b
        {
            add(
                if is_and {
                    "demorgan-or"
                } else {
                    "demorgan-and"
                },
                "demorgan",
                "reverse",
                "Fold De Morgan",
                not(dual((**p).clone(), (**q).clone())),
            );
        }
        match (&**a, &**b) {
            (And(p, q), _) if is_and => add(
                "assoc",
                "assoc",
                "forward",
                "Associate to the right",
                join((**p).clone(), join((**q).clone(), (**b).clone())),
            ),
            (Or(p, q), _) if !is_and => add(
                "assoc",
                "assoc",
                "forward",
                "Associate to the right",
                join((**p).clone(), join((**q).clone(), (**b).clone())),
            ),
            _ => (),
        }
        match &**b {
            And(p, q) if is_and => add(
                "assoc",
                "assoc",
                "reverse",
                "Associate to the left",
                join(join((**a).clone(), (**p).clone()), (**q).clone()),
            ),
            Or(p, q) if !is_and => add(
                "assoc",
                "assoc",
                "reverse",
                "Associate to the left",
                join(join((**a).clone(), (**p).clone()), (**q).clone()),
            ),
            _ => (),
        }
        if **a == Bool(is_and) {
            add(
                if is_and { "id-and" } else { "id-or" },
                "id",
                "forward",
                "Remove identity",
                (**b).clone(),
            );
        }
        if **b == Bool(is_and) {
            add(
                if is_and { "id-and" } else { "id-or" },
                "id",
                "forward",
                "Remove identity",
                (**a).clone(),
            );
        }
        if a == b {
            add(
                "idempotent",
                "id",
                "forward",
                "Remove repeated operand",
                (**a).clone(),
            );
        }
        if matches!(&**a,Not(p) if p==b) || matches!(&**b,Not(p) if p==a) {
            add("compl", "compl", "forward", "Complement", Bool(!is_and));
        }
        if **a == Bool(!is_and) || **b == Bool(!is_and) {
            add("annihilator", "id", "forward", "Annihilator", Bool(!is_and));
        }
        for (plain, nested) in [(a, b), (b, a)] {
            let pair = match &**nested {
                Or(p, q) if is_and => Some((p, q)),
                And(p, q) if !is_and => Some((p, q)),
                _ => None,
            };
            if let Some((p, q)) = pair
                && (plain == p || plain == q)
            {
                add(
                    "absorb",
                    "absorb",
                    "forward",
                    "Absorb nested operand",
                    (**plain).clone(),
                );
            }
        }
        let pair = match &**b {
            Or(p, q) if is_and => Some((p, q)),
            And(p, q) if !is_and => Some((p, q)),
            _ => None,
        };
        if let Some((p, q)) = pair {
            add(
                "ldist",
                "ldist",
                "forward",
                "Distribute left operand",
                dual(
                    join((**a).clone(), (**p).clone()),
                    join((**a).clone(), (**q).clone()),
                ),
            );
        }
        let pair = match &**a {
            Or(p, q) if is_and => Some((p, q)),
            And(p, q) if !is_and => Some((p, q)),
            _ => None,
        };
        if let Some((p, q)) = pair {
            add(
                "rdist",
                "rdist",
                "forward",
                "Distribute right operand",
                dual(
                    join((**p).clone(), (**b).clone()),
                    join((**q).clone(), (**b).clone()),
                ),
            );
        }
        let pairs = match (&**a, &**b) {
            (And(p, q), And(r, s)) if !is_and => Some((p, q, r, s)),
            (Or(p, q), Or(r, s)) if is_and => Some((p, q, r, s)),
            _ => None,
        };
        if let Some((p, q, r, s)) = pairs {
            if p == r {
                add(
                    "ldist",
                    "ldist",
                    "reverse",
                    "Factor left operand",
                    dual((**p).clone(), join((**q).clone(), (**s).clone())),
                );
            }
            if q == s {
                add(
                    "rdist",
                    "rdist",
                    "reverse",
                    "Factor right operand",
                    dual(join((**p).clone(), (**r).clone()), (**q).clone()),
                );
            }
        }
    }
    if let Iff(a, b) = formula
        && a == b
    {
        add(
            "id-eq",
            "id",
            "forward",
            "Reflexive equivalence",
            Bool(true),
        );
    }
    add(
        "id-and",
        "id",
        "reverse",
        "Introduce conjunction identity",
        and(formula.clone(), Bool(true)),
    );
    add(
        "id-or",
        "id",
        "reverse",
        "Introduce disjunction identity",
        or(formula.clone(), Bool(false)),
    );
    add(
        "idempotent-and",
        "id",
        "reverse",
        "Repeat conjunction operand",
        and(formula.clone(), formula.clone()),
    );
    add(
        "idempotent-or",
        "id",
        "reverse",
        "Repeat disjunction operand",
        or(formula.clone(), formula.clone()),
    );
    add(
        "absorb",
        "absorb",
        "reverse",
        "Introduce absorption",
        and(formula.clone(), or(formula.clone(), atom.clone())),
    );
    add(
        "absorb-or",
        "absorb",
        "reverse",
        "Introduce absorption",
        or(formula.clone(), and(formula.clone(), atom.clone())),
    );
    if let Bool(value) = formula {
        add(
            "compl",
            "compl",
            "reverse",
            "Introduce complementary pair",
            if *value {
                or(atom.clone(), not(atom.clone()))
            } else {
                and(atom.clone(), not(atom.clone()))
            },
        );
    }
    output
}

#[derive(Clone)]
struct Step {
    formula: Formula,
    label: String,
    receipt: Json,
    win: Option<Json>,
    equivalence: Option<Json>,
    explanation: Option<Json>,
}
pub struct PropositionalGame {
    session: KernelSession,
    start: Formula,
    assumptions: Vec<Formula>,
    context: Json,
    history: Vec<Step>,
    cursor: usize,
    revision: u64,
}
impl Default for PropositionalGame {
    fn default() -> Self {
        let mut game = Self {
            session: KernelSession::new(Arc::new(MemoryCas::default())),
            start: imp(Formula::Atom("p".into()), Formula::Atom("p".into())),
            assumptions: vec![],
            context: hol::all(&[]),
            history: vec![],
            cursor: 0,
            revision: 0,
        };
        game.initialize()
            .expect("checked initial propositional reflexivity");
        game
    }
}
impl PropositionalGame {
    fn initialize(&mut self) -> Result<()> {
        let checked = self.session.submit_json(
            &json!({"$type":"vc.cov.proof#eqRefl","term":self.start.term(),"lhs":self.context})
                .to_string(),
        )?;
        self.history = vec![Step {
            formula: self.start.clone(),
            label: "start".into(),
            receipt: receipt(&checked)?,
            win: None,
            equivalence: None,
            explanation: None,
        }];
        self.cursor = 0;
        Ok(())
    }
    pub fn start(&mut self, text: &str, assumptions: &[String]) -> Result<Json> {
        if assumptions.len() > 8 {
            return Err(invalid("assumption limit: eight fixed formulas"));
        }
        let start = parse_formula(text)?;
        let assumptions = assumptions
            .iter()
            .map(|a| parse_formula(a))
            .collect::<Result<Vec<_>>>()?;
        let mut names = BTreeSet::new();
        start.names(&mut names);
        for assumption in &assumptions {
            assumption.names(&mut names);
        }
        if names.len() > MAX_ATOMS {
            return Err(invalid(
                "game limit: four distinct Boolean atoms including assumptions",
            ));
        }
        let context = hol::all(&assumptions.iter().map(Formula::term).collect::<Vec<_>>());
        if context.to_string().len() > MAX_TERM_BYTES {
            return Err(invalid("assumptions exceed the work budget"));
        }
        let mut next = Self {
            session: KernelSession::new(Arc::new(MemoryCas::default())),
            start,
            assumptions,
            context,
            history: vec![],
            cursor: 0,
            revision: self.revision + 1,
        };
        next.initialize()?;
        let snapshot = next.snapshot()?;
        *self = next;
        Ok(snapshot)
    }
    fn current(&self) -> &Step {
        &self.history[self.cursor]
    }
    fn check_revision(&self, revision: u64) -> Result<()> {
        if revision != self.revision {
            Err(invalid("stale game revision; refresh before another move"))
        } else {
            Ok(())
        }
    }
    pub fn snapshot(&self) -> Result<Json> {
        fn selections(
            formula: &Formula,
            path: &mut Vec<usize>,
            atom: &Formula,
            items: &mut Vec<Json>,
        ) {
            items.push(json!({"path":path,"formula":formula.json(),"moves":moves(formula,atom).iter().map(Move::json).collect::<Vec<_>>()}));
            for (index, child) in formula.children().iter().enumerate() {
                path.push(index);
                selections(child, path, atom, items);
                path.pop();
            }
        }
        let mut selected = vec![];
        selections(
            &self.current().formula,
            &mut vec![],
            &Formula::Atom("operand".into()),
            &mut selected,
        );
        Ok(
            json!({"revision":self.revision,"start":self.start.json(),"assumptions":self.assumptions.iter().map(Formula::json).collect::<Vec<_>>(),"context":self.context,"formula":self.current().formula.json(),"receipt":self.current().receipt,"win":self.current().win,"history":self.history[..=self.cursor].iter().map(|step|json!({"formula":step.formula.json(),"label":step.label,"receipt":step.receipt,"win":step.win,"equivalence":step.equivalence,"explanation":step.explanation})).collect::<Vec<_>>(),"can_undo":self.cursor>0,"can_redo":self.cursor+1<self.history.len(),"selections":selected,"limits":{"atoms":MAX_ATOMS,"nodes":MAX_NODES,"proof_steps":MAX_PROOF_STEPS}}),
        )
    }
    /// Proof templates use fresh atoms absent from Gamma. Only leaf truth and
    /// reduction certificates receive Gamma; all case/quantifier rules then
    /// preserve that exact checked context, including nested conjunctions.
    fn equivalence(&mut self, before: &Formula, after: &Formula) -> Result<String> {
        before.validate()?;
        after.validate()?;
        let equation = iff(before.clone(), after.clone());
        if equation.term().to_string().len() > MAX_TERM_BYTES * 2 {
            return Err(invalid("equivalence exceeds the work budget"));
        }
        let mut names = BTreeSet::new();
        equation.names(&mut names);
        for assumption in &self.assumptions {
            assumption.names(&mut names);
        }
        let atoms = names
            .into_iter()
            .map(|name| hol::variable(&name, &hol::bool_type()))
            .collect::<Vec<_>>();
        if atoms.len() > MAX_ATOMS {
            return Err(invalid("move limit: four distinct Boolean atoms"));
        }
        let bindings = atoms
            .iter()
            .enumerate()
            .map(|(i, atom)| {
                (
                    hol::variable(&format!("__covalence_game_atom_{i}"), &hol::bool_type()),
                    atom.clone(),
                )
            })
            .collect::<Vec<_>>();
        fn template(formula: &Formula, bindings: &[(Json, Json)]) -> Json {
            match formula {
                Formula::Atom(_) => bindings
                    .iter()
                    .find(|(_, atom)| atom == &formula.term())
                    .expect("collected atom")
                    .0
                    .clone(),
                Formula::Bool(b) => hol::boolean(*b),
                Formula::Not(a) => hol::not(&template(a, bindings)),
                Formula::And(a, b) => hol::all(&[template(a, bindings), template(b, bindings)]),
                Formula::Or(a, b) => hol::or(&template(a, bindings), &template(b, bindings)),
                Formula::Imp(a, b) => hol::imp(&template(a, bindings), &template(b, bindings)),
                Formula::Iff(a, b) => hol::equal(&[template(a, bindings), template(b, bindings)]),
            }
        }
        let template_context = hol::all(
            &self
                .assumptions
                .iter()
                .map(|a| template(a, &bindings))
                .collect::<Vec<_>>(),
        );
        let template = hol::imp(&template_context, &template(&equation, &bindings));
        if template.to_string().len() > MAX_TERM_BYTES * 3 {
            return Err(invalid("contextual equivalence exceeds the work budget"));
        }
        let context = self.context.clone();
        let mut work = 0;
        let mut infer = |text: &str| -> Result<String> {
            work += 1;
            if work > MAX_PROOF_STEPS {
                return Err(invalid("checked proof work limit reached"));
            }
            let mut certificate: Json = serde_json::from_str(text)?;
            if matches!(
                certificate["$type"].as_str(),
                Some("vc.cov.proof#truth" | "vc.cov.proof#termReduce")
            ) {
                certificate["lhs"] = context.clone();
            }
            Ok(self
                .session
                .submit_json(&certificate.to_string())?
                .proof
                .to_string())
        };
        let mut writer = Hol::new(&mut infer);
        let implication = writer.boolean_tautology(&template, &bindings)?;
        let assumed = writer.identity(&context)?;
        writer.implication_elim(&implication, &assumed)
    }
    fn append(&mut self, next: Formula, label: &str, explanation: Json) -> Result<Json> {
        next.validate()?;
        let old = self.current().formula.clone();
        let old_proof = self.current().receipt["proof"]
            .as_str()
            .expect("checked proof")
            .to_owned();
        let equation = self.equivalence(&old, &next)?;
        let local = self.session.replay(&equation.parse()?)?;
        let local = receipt(&local)?;
        if local["judgment"]["lhs"] != self.context
            || local["judgment"]["rhs"] != hol::equal(&[old.term(), next.term()])
        {
            return Err(invalid(
                "checked move has different endpoints or assumptions",
            ));
        }
        let checked=self.session.submit_json(&json!({"$type":"vc.cov.proof#eqTrans","left":crate::link(&old_proof),"right":crate::link(&equation)}).to_string())?;
        let checked = receipt(&checked)?;
        if checked["judgment"]["lhs"] != self.context
            || checked["judgment"]["rhs"] != hol::equal(&[self.start.term(), next.term()])
        {
            return Err(invalid(
                "checked game receipt has different endpoints or assumptions",
            ));
        }
        let win = if next == Formula::Bool(true) {
            let reversed=self.session.submit_json(&json!({"$type":"vc.cov.proof#eqSymm","premise":crate::link(checked["proof"].as_str().expect("checked proof"))}).to_string())?;
            let truth = self.session.submit_json(
                &json!({"$type":"vc.cov.proof#truth","lhs":self.context}).to_string(),
            )?;
            let theorem=self.session.submit_json(&json!({"$type":"vc.cov.proof#eqMp","equation":crate::link(&reversed.proof.to_string()),"premise":crate::link(&truth.proof.to_string())}).to_string())?;
            let theorem = receipt(&theorem)?;
            if theorem["judgment"]["lhs"] != self.context
                || theorem["judgment"]["rhs"] != self.start.term()
            {
                return Err(invalid(
                    "completion theorem differs from the exact game goal",
                ));
            }
            Some(theorem)
        } else {
            None
        };
        self.history.truncate(self.cursor + 1);
        self.history.push(Step {
            formula: next,
            label: label.into(),
            receipt: checked,
            win,
            equivalence: Some(local),
            explanation: Some(explanation),
        });
        self.cursor += 1;
        self.revision += 1;
        self.snapshot()
    }
    pub fn rewrite(&mut self, request: &Json) -> Result<Json> {
        let revision = request["revision"]
            .as_u64()
            .ok_or_else(|| invalid("missing game revision"))?;
        self.check_revision(revision)?;
        let path = crate::parse_path(request.get("path").unwrap_or(&json!([])))?;
        let rule = request["rule"]
            .as_str()
            .ok_or_else(|| invalid("missing rule"))?;
        let direction = request["direction"]
            .as_str()
            .ok_or_else(|| invalid("missing direction"))?;
        let current = &self.current().formula;
        let selected = current.at(&path)?;
        let mut candidate = moves(selected, &Formula::Atom("operand".into()))
            .into_iter()
            .find(|m| m.rule == rule && m.direction == direction)
            .ok_or_else(|| invalid("rule does not apply to the selected visible subterm"))?;
        if candidate.direction == "reverse" && matches!(candidate.label, "compl" | "absorb") {
            let operand = parse_formula(
                request["operand"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        invalid("this reverse rule requires an explicit operand formula")
                    })?,
            )?;
            candidate = moves(selected, &operand)
                .into_iter()
                .find(|m| m.rule == rule && m.direction == direction)
                .expect("same rule with explicit operand");
        }
        let next = current.replace(&path, &candidate.result)?;
        self.append(next, candidate.label,json!({"path":path,"rule":rule,"direction":direction,"operand":request.get("operand"),"description":candidate.description}))
    }
    pub fn propose(&mut self, text: &str, revision: u64) -> Result<Json> {
        self.check_revision(revision)?;
        self.append(parse_formula(text)?, "checked input", json!({"input":text}))
    }
    pub fn undo(&mut self, revision: u64) -> Result<Json> {
        self.check_revision(revision)?;
        if self.cursor == 0 {
            return Err(invalid("nothing to undo"));
        }
        self.cursor -= 1;
        self.revision += 1;
        self.snapshot()
    }
    pub fn redo(&mut self, revision: u64) -> Result<Json> {
        self.check_revision(revision)?;
        if self.cursor + 1 == self.history.len() {
            return Err(invalid("nothing to redo"));
        }
        self.cursor += 1;
        self.revision += 1;
        self.snapshot()
    }
    fn known_proof(&self, proof: &str) -> Result<()> {
        if self.history.iter().any(|s| {
            s.receipt["proof"].as_str() == Some(proof)
                || s.equivalence
                    .as_ref()
                    .is_some_and(|r| r["proof"].as_str() == Some(proof))
                || s.win
                    .as_ref()
                    .is_some_and(|w| w["proof"].as_str() == Some(proof))
        }) {
            Ok(())
        } else {
            Err(invalid("proof is not a checked game result"))
        }
    }
    /// Inspect syntax selected by a surface path, anchored to a checked result.
    /// The path never walks the raw duplicated implication/negation encoding.
    pub fn inspect(&mut self, request: &Json) -> Result<Json> {
        let proof = request["proof"]
            .as_str()
            .ok_or_else(|| invalid("missing checked proof"))?;
        self.known_proof(proof)?;
        let path = crate::parse_path(request.get("path").unwrap_or(&json!([])))?;
        let target = request["target"]
            .as_str()
            .ok_or_else(|| invalid("missing inspection target"))?;
        let step = self
            .history
            .iter()
            .find(|s| {
                s.receipt["proof"].as_str() == Some(proof)
                    || s.equivalence
                        .as_ref()
                        .is_some_and(|r| r["proof"].as_str() == Some(proof))
                    || s.win
                        .as_ref()
                        .is_some_and(|w| w["proof"].as_str() == Some(proof))
            })
            .expect("known game proof");
        let checked = self.session.replay(&proof.parse()?)?;
        let checked = receipt(&checked)?;
        let value = match target {
            "subterm" => {
                let surface = if step.receipt["proof"].as_str() == Some(proof)
                    || step
                        .equivalence
                        .as_ref()
                        .is_some_and(|r| r["proof"].as_str() == Some(proof))
                {
                    &step.formula
                } else {
                    &self.start
                };
                surface.at(&path)?.term()
            }
            "proposition" => checked["judgment"]["rhs"].clone(),
            "judgment" => checked["judgment"].clone(),
            "certificate" => serde_json::from_str(
                &covalence_kernel::Value::decode(&self.session.block(&proof.parse()?)?)?
                    .to_json()?,
            )?,
            _ => {
                return Err(invalid(
                    "inspection target must be subterm, proposition, judgment or certificate",
                ));
            }
        };
        let cid = if target == "certificate" {
            proof.parse()?
        } else {
            self.session.intern_json(&value.to_string())?
        };
        let bytes = self.session.block(&cid)?;
        Ok(
            json!({"cid":cid.to_string(),"target":target,"path":path,"value":value,"bytes":STANDARD.encode(bytes),"receipt":checked}),
        )
    }
    /// Export a component only after fresh execution checks the full sequent.
    pub fn export(&mut self, proof: &str) -> Result<Json> {
        self.known_proof(proof)?;
        crate::checked_export::export(&mut self.session, proof)
    }
    pub fn replay(&mut self, proof: &str) -> Result<Json> {
        self.known_proof(proof)?;
        let cid = proof.parse()?;
        let bundle = host::certificate_bundle(&mut self.session, &cid)?;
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
        let checked = fresh.replay(&cid)?;
        Ok(json!({"receipt":receipt(&checked)?}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn revision(game: &PropositionalGame) -> u64 {
        game.revision
    }
    fn rewrite(game: &mut PropositionalGame, path: Json, rule: &str, direction: &str) -> Json {
        game.rewrite(&json!({"revision":revision(game),"path":path,"rule":rule,"direction":direction,"operand":"p"})).unwrap()
    }
    #[test]
    fn implication_paths_are_visible_and_win_has_fresh_exact_proof() {
        let mut game = PropositionalGame::default();
        game.start("p=>p", &["q".into(), "q=>r".into()]).unwrap();
        let context = game.context.clone();
        let first = rewrite(&mut game, json!([]), "imp", "forward");
        assert_eq!(first["formula"]["kind"], "or");
        assert_eq!(
            first["selections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["path"].clone())
                .collect::<Vec<_>>(),
            vec![json!([]), json!([0]), json!([0, 0]), json!([1])]
        );
        let inspected = game
            .inspect(&json!({"proof":first["receipt"]["proof"],"path":[0,0],"target":"subterm"}))
            .unwrap();
        assert_eq!(inspected["value"], parse_formula("p").unwrap().term());
        let nested = rewrite(&mut game, json!([0, 0]), "dneg", "reverse");
        assert_eq!(nested["formula"], parse_formula("!!!p||p").unwrap().json());
        let nested_proof = nested["receipt"]["proof"].as_str().unwrap();
        assert_eq!(
            game.replay(nested_proof).unwrap()["receipt"],
            nested["receipt"]
        );
        game.undo(revision(&game)).unwrap();
        let second = rewrite(&mut game, json!([]), "compl", "forward");
        assert_eq!(second["receipt"]["judgment"]["lhs"], context);
        assert_eq!(
            second["win"]["judgment"],
            json!({"$type":"vc.cov.judgment","lhs":context,"rhs":parse_formula("p=>p").unwrap().term()})
        );
        let proof = second["win"]["proof"].as_str().unwrap();
        let replay = game.replay(proof).unwrap();
        assert_eq!(replay["receipt"], second["win"]);
        let exported = game.export(proof).unwrap();
        assert_eq!(exported["receipt"], second["win"]);
        assert!(exported["component"]["base64"].as_str().unwrap().len() > 80);
        assert_eq!(
            parse_formula("p->q").unwrap(),
            parse_formula("p=>q").unwrap()
        );
        assert_eq!(
            parse_formula("p<->q").unwrap(),
            parse_formula("p=q").unwrap()
        );
    }
    #[test]
    fn edits_and_stale_moves_preserve_checked_history() {
        let mut game = PropositionalGame::default();
        let snapshot = game.snapshot().unwrap();
        assert!(game.propose("p=>", revision(&game)).is_err());
        assert!(game.propose("p", revision(&game)).is_err());
        assert_eq!(game.snapshot().unwrap(), snapshot);
        let old = revision(&game);
        rewrite(&mut game, json!([]), "imp", "forward");
        assert!(game.propose("true", old).is_err());
        let checked = game.current().receipt.clone();
        game.undo(revision(&game)).unwrap();
        game.redo(revision(&game)).unwrap();
        assert_eq!(game.current().receipt, checked);
        game.undo(revision(&game)).unwrap();
        let nested = rewrite(&mut game, json!([0]), "dneg", "reverse");
        assert_eq!(nested["formula"], parse_formula("!!p=>p").unwrap().json());
        assert!(!game.snapshot().unwrap()["can_redo"].as_bool().unwrap());
    }
    #[test]
    fn demorgan_game_and_bidirectional_rules_are_checked() {
        let mut game = PropositionalGame::default();
        game.start("!(p&&q)=(!p||!q)", &[]).unwrap();
        rewrite(&mut game, json!([0]), "demorgan-and", "forward");
        let done = rewrite(&mut game, json!([]), "id-eq", "forward");
        assert!(done["win"].is_object());
        let cases = [
            ("p=>q", "imp"),
            ("!!p", "dneg"),
            ("!(p&&q)", "demorgan-and"),
            ("(p&&q)&&r", "assoc"),
            ("p&&(q||r)", "ldist"),
            ("(p||q)&&r", "rdist"),
            ("p||!p", "compl"),
            ("p&&true", "id-and"),
        ];
        for (input, rule) in cases {
            game.start(input, &[]).unwrap();
            let before = game.current().formula.clone();
            rewrite(&mut game, json!([]), rule, "forward");
            rewrite(&mut game, json!([]), rule, "reverse");
            assert_eq!(game.current().formula, before, "{rule}");
        }
    }
    #[test]
    fn assumptions_are_usable_without_changing_exact_context() {
        let mut game = PropositionalGame::default();
        game.start("q", &["p".into(), "p=>q".into()]).unwrap();
        let context = game.context.clone();
        let done = game.propose("true", revision(&game)).unwrap();
        assert_eq!(done["win"]["judgment"]["lhs"], context);
        assert_eq!(
            done["win"]["judgment"]["rhs"],
            parse_formula("q").unwrap().term()
        );
        let proof = done["win"]["proof"].as_str().unwrap();
        assert_eq!(game.replay(proof).unwrap()["receipt"], done["win"]);
        game.start("true", &[]).unwrap();
        let old = game.snapshot().unwrap();
        assert!(
            game.rewrite(
                &json!({"revision":revision(&game),"path":[],"rule":"compl","direction":"reverse"})
            )
            .is_err()
        );
        assert_eq!(game.snapshot().unwrap(), old);
        let expanded=game.rewrite(&json!({"revision":revision(&game),"path":[],"rule":"compl","direction":"reverse","operand":"q"})).unwrap();
        assert_eq!(expanded["formula"], parse_formula("q||!q").unwrap().json());
    }
    #[test]
    fn parsing_and_proof_budgets_cannot_advance_history() {
        assert!(parse_formula("p||q||r||s||t").is_err());
        assert!(parse_formula(&"!".repeat(100)).is_err());
        assert!(parse_formula(&format!("{}p", "!".repeat(23))).is_err());
        assert!(parse_formula("p+q").is_err());
        let mut game = PropositionalGame::default();
        let old = game.snapshot().unwrap();
        assert!(game.start("p||q||r||s||t", &[]).is_err());
        assert_eq!(game.snapshot().unwrap(), old);
        game.start("p||q||r||s", &[]).unwrap();
        assert!(game.propose("p||q||r||s||t", revision(&game)).is_err());
        assert!(
            game.replay("bafyr4iaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .is_err()
        );
    }
}
