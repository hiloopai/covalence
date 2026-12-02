//! The reflective proof checker: Milawa-style appeals checked under a
//! levelled checker epoch with deterministic gas.
//!
//! Clean-room: the rules are the textbook first-order rules with equality
//! that the published Milawa papers describe; no ACL2 or Milawa source is
//! used.

use std::collections::HashMap;

use covalence_cas_trait::{Cas, map};
use covalence_lib_dasl::Value;

use crate::canonical::{definition_term, formula_term};
use crate::{
    BTree, Declaration, DeclarationKind, Error, Id, NodeId, SyntaxArena, SyntaxNode, invalid, list,
    load, nat, num, put, record, string,
};

const CHECKER: &str = "vc.cov.milawa.checker.v1";
/// The functions `BASE-EVAL` evaluates, which no definition may rebind.
const PRIMITIVES: [&str; 10] = [
    "IF", "EQUAL", "CONS", "CAR", "CDR", "CONSP", "SYMBOLP", "NATP", "<", "+",
];
/// Symbols the term syntax reserves.
const RESERVED: [&str; 8] = [
    "QUOTE", "LAMBDA", "LET", "FORALL", "EXISTS", "PEQUAL*", "PNOT*", "POR*",
];
/// The deepest appeal or term nesting the kernel follows before rejecting.
const MAX_DEPTH: u32 = 4096;

/// One inference rule, named by its appeal method symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rule {
    /// `AXIOM`: the conclusion is a kernel axiom named in the extras.
    Axiom,
    /// `THEOREM`: the conclusion is a citeable theorem named in the extras.
    Theorem,
    /// `PROPOSITIONAL-SCHEMA`: `(POR* (PNOT* A) A)`.
    PropositionalSchema,
    /// `REFLEXIVITY`: `(PEQUAL* a a)`.
    Reflexivity,
    /// `EXPANSION`: from `A`, conclude `(POR* B A)`.
    Expansion,
    /// `CONTRACTION`: from `(POR* A A)`, conclude `A`.
    Contraction,
    /// `ASSOCIATIVITY`: from `(POR* A (POR* B C))`, conclude `(POR* (POR* A B) C)`.
    Associativity,
    /// `CUT`: from `(POR* A B)` and `(POR* (PNOT* A) C)`, conclude `(POR* B C)`.
    Cut,
    /// `INSTANTIATION`: from `A`, conclude `A` under the extras' `((x . t) ...)`.
    Instantiation,
    /// `BETA-REDUCTION`: `(PEQUAL* ((LAMBDA xs body) as) body[xs := as])`.
    BetaReduction,
    /// `DEFINITION`: `(PEQUAL* (f x1 .. xn) body)` for a defined `f` that is
    /// not a primitive, whose body mentions only its formals, and that does
    /// not call itself through definitions.
    Definition,
    /// `BASE-EVAL`: a primitive applied to constants equals its value.
    BaseEval,
    /// `REWRITE` (level 2): from `(PEQUAL* a b)` and `F`, conclude `F[a := b]`.
    Rewrite,
    /// `TRANSITIVITY` (level 3): from `a = b` and `b = c`, conclude `a = c`.
    Transitivity,
    /// `SYMMETRY` (level 4): from `a = b`, conclude `b = a`.
    Symmetry,
    /// `MODUS-PONENS` (level 5): from `(POR* (PNOT* A) B)` and `A`, conclude `B`.
    ModusPonens,
    /// `CONGRUENCE` (level 6): from `ai = bi`, conclude `(f a..) = (f b..)`.
    Congruence,
    /// `COMMUTATIVITY` (level 7): from `(POR* A B)`, conclude `(POR* B A)`.
    Commutativity,
    /// `THEOREM-INSTANCE` (level 8): an instance of a citeable theorem; the
    /// extras are `(name formula sigma)`.
    TheoremInstance,
}

impl Rule {
    /// Every rule, in the order levels introduce them.
    pub const ALL: [Rule; 19] = [
        Rule::Axiom,
        Rule::Theorem,
        Rule::PropositionalSchema,
        Rule::Reflexivity,
        Rule::Expansion,
        Rule::Contraction,
        Rule::Associativity,
        Rule::Cut,
        Rule::Instantiation,
        Rule::BetaReduction,
        Rule::Definition,
        Rule::BaseEval,
        Rule::Rewrite,
        Rule::Transitivity,
        Rule::Symmetry,
        Rule::ModusPonens,
        Rule::Congruence,
        Rule::Commutativity,
        Rule::TheoremInstance,
    ];

    /// The appeal method symbol.
    pub fn method(self) -> &'static str {
        match self {
            Rule::Axiom => "AXIOM",
            Rule::Theorem => "THEOREM",
            Rule::PropositionalSchema => "PROPOSITIONAL-SCHEMA",
            Rule::Reflexivity => "REFLEXIVITY",
            Rule::Expansion => "EXPANSION",
            Rule::Contraction => "CONTRACTION",
            Rule::Associativity => "ASSOCIATIVITY",
            Rule::Cut => "CUT",
            Rule::Instantiation => "INSTANTIATION",
            Rule::BetaReduction => "BETA-REDUCTION",
            Rule::Definition => "DEFINITION",
            Rule::BaseEval => "BASE-EVAL",
            Rule::Rewrite => "REWRITE",
            Rule::Transitivity => "TRANSITIVITY",
            Rule::Symmetry => "SYMMETRY",
            Rule::ModusPonens => "MODUS-PONENS",
            Rule::Congruence => "CONGRUENCE",
            Rule::Commutativity => "COMMUTATIVITY",
            Rule::TheoremInstance => "THEOREM-INSTANCE",
        }
    }

    /// The first checker level that accepts this rule.
    pub fn level(self) -> u8 {
        match self {
            Rule::Rewrite => 2,
            Rule::Transitivity => 3,
            Rule::Symmetry => 4,
            Rule::ModusPonens => 5,
            Rule::Congruence => 6,
            Rule::Commutativity => 7,
            Rule::TheoremInstance => 8,
            _ => 1,
        }
    }

    fn parse(method: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|rule| rule.method() == method)
    }
}

/// One checker epoch: its level, builder symbol and gas budget.
///
/// Level `n` accepts the rules with [`Rule::level`] at most `n`. A `SWITCH`
/// to level `n + 1` names the next builder; the epoch at level `n` must
/// certify it. Its `vc.cov.milawa.checker.v1` record lists the rules, and
/// decoding checks them against the level.
///
/// ```
/// use covalence_proof_milawa::{CheckerEpoch, Rule};
/// let kernel = CheckerEpoch::standard(1, "PROOFP-1")?;
/// assert!(!kernel.allows(Rule::Rewrite));
/// assert!(CheckerEpoch::standard(2, "PROOFP-2")?.allows(Rule::Rewrite));
/// assert!(CheckerEpoch::standard(12, "PROOFP-12").is_err());
/// # Ok::<(), covalence_proof_milawa::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckerEpoch {
    /// The level, from 1 (the kernel) to 11.
    pub level: u8,
    /// The proof-builder symbol this epoch stands for, such as `PROOFP-1`.
    pub builder: String,
    /// The gas each proof action may use.
    pub gas: u64,
}

impl CheckerEpoch {
    /// The gas [`CheckerEpoch::standard`] grants per level.
    pub const GAS_PER_LEVEL: u64 = 1 << 16;

    /// An epoch with `GAS_PER_LEVEL * level` gas.
    ///
    /// Fails with [`Error::Invalid`] unless `level` is in `1..=11`.
    pub fn standard(level: u8, builder: &str) -> Result<Self, Error> {
        Self::new(level, builder, Self::GAS_PER_LEVEL * u64::from(level))
    }

    /// An epoch with an explicit gas budget.
    ///
    /// Fails with [`Error::Invalid`] unless `level` is in `1..=11` and `gas`
    /// fits a DASL integer.
    pub fn new(level: u8, builder: &str, gas: u64) -> Result<Self, Error> {
        if !(1..=11).contains(&level) || i64::try_from(gas).is_err() || builder.is_empty() {
            return Err(invalid("checker level, builder or gas out of range"));
        }
        Ok(Self {
            level,
            builder: builder.into(),
            gas,
        })
    }

    /// Whether this epoch accepts `rule`.
    pub fn allows(&self, rule: Rule) -> bool {
        rule.level() <= self.level
    }

    /// The rules this epoch accepts, in [`Rule::ALL`] order.
    pub fn rules(&self) -> Vec<Rule> {
        Rule::ALL.into_iter().filter(|r| self.allows(*r)).collect()
    }

    fn value(&self) -> Value {
        map([
            ("$type", Value::String(CHECKER.into())),
            ("level", num(self.level.into())),
            ("builder", Value::String(self.builder.clone())),
            ("gas", Value::Integer(self.gas as i64)),
            (
                "rules",
                Value::List(
                    self.rules()
                        .into_iter()
                        .map(|r| Value::String(r.method().into()))
                        .collect(),
                ),
            ),
        ])
    }

    /// The record's CID, computed without storing it.
    pub fn cid(&self) -> Result<Id, Error> {
        Ok(self.value().cid()?)
    }

    /// Store the record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Id, Error> {
        put(cas, &self.value())
    }

    /// Decode a record value, checking its level and rule list.
    pub(crate) fn from_value(value: Value) -> Result<Self, Error> {
        let [level, builder, gas, rules] =
            record(value, CHECKER, ["level", "builder", "gas", "rules"])?;
        let level = u8::try_from(nat(level)?).map_err(|_| invalid("checker level"))?;
        let gas = match gas {
            Value::Integer(n) => u64::try_from(n).map_err(|_| invalid("checker gas"))?,
            _ => return Err(invalid("checker gas")),
        };
        let epoch = Self::new(level, &string(builder)?, gas)?;
        let rules = list(rules)?
            .into_iter()
            .map(string)
            .collect::<Result<Vec<_>, _>>()?;
        if rules != epoch.rules().iter().map(|r| r.method()).collect::<Vec<_>>() {
            return Err(invalid("checker rules do not match its level"));
        }
        Ok(epoch)
    }

    /// Read a stored record.
    pub fn load(cas: &dyn Cas, cid: Id) -> Result<Self, Error> {
        Self::from_value(load(cas, cid)?)
    }
}

/// Why a kernel run stopped without a decision.
#[derive(Debug)]
pub(crate) enum Halt {
    /// The proof is wrong; the reason says where.
    Reject(String),
    /// The gas ran out after `used` units.
    Gas { used: u64 },
    /// Reading the world failed.
    Fail(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Halt::Fail(error)
    }
}

fn reject<T>(reason: impl Into<String>) -> Result<T, Halt> {
    Err(Halt::Reject(reason.into()))
}

/// Declarations a kernel run may consult.
pub(crate) trait Declarations {
    /// The declaration bound to `name`. With `citeable`, only one a proof may
    /// cite as a theorem.
    fn lookup(&mut self, name: &str, citeable: bool) -> Result<Option<Declaration>, Error>;
}

/// A kernel run: a working arena, gas and memoized results.
pub(crate) struct Kernel<'w> {
    epoch: CheckerEpoch,
    heap: SyntaxArena,
    used: u64,
    world: &'w mut dyn Declarations,
    proved: HashMap<NodeId, NodeId>,
    terms: HashMap<NodeId, ()>,
    formulas: HashMap<NodeId, ()>,
    cache: BTree<(String, bool), Option<Declaration>>,
}

/// The shape of a formula node.
enum Formula {
    Equal(NodeId, NodeId),
    Not(NodeId),
    Or(NodeId, NodeId),
}

impl<'w> Kernel<'w> {
    pub(crate) fn new(epoch: CheckerEpoch, world: &'w mut dyn Declarations) -> Self {
        Self {
            epoch,
            heap: SyntaxArena::default(),
            used: 0,
            world,
            proved: HashMap::new(),
            terms: HashMap::new(),
            formulas: HashMap::new(),
            cache: BTree::new(),
        }
    }

    pub(crate) fn heap(&mut self) -> &mut SyntaxArena {
        &mut self.heap
    }

    /// Copy a term from an event's arena into the working arena, charging
    /// one unit per node copied.
    pub(crate) fn admit(&mut self, arena: &SyntaxArena, root: NodeId) -> Result<NodeId, Halt> {
        let before = self.heap.len();
        let id = self.heap.copy_from(arena, root)?;
        self.charge((self.heap.len() - before) as u64 + 1)?;
        Ok(id)
    }

    pub(crate) fn used(&self) -> u64 {
        self.used
    }

    fn charge(&mut self, units: u64) -> Result<(), Halt> {
        self.used = self.used.saturating_add(units);
        if self.used > self.epoch.gas {
            return Err(Halt::Gas { used: self.used });
        }
        Ok(())
    }

    fn sym(&mut self, name: &str) -> Result<NodeId, Halt> {
        Ok(self.heap.intern_sym(name)?)
    }

    fn list(&self, id: NodeId) -> Result<Vec<NodeId>, Halt> {
        self.heap
            .list(id)
            .map_or_else(|| reject("expected a proper list"), Ok)
    }

    fn lookup(&mut self, name: &str, citeable: bool) -> Result<Option<Declaration>, Halt> {
        let key = (name.to_owned(), citeable);
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.clone());
        }
        self.charge(16)?;
        let found = self.world.lookup(name, citeable)?;
        self.cache.insert(key, found.clone());
        Ok(found)
    }

    /// Whether `id` is a variable: a symbol other than `T`.
    fn variable(&self, id: NodeId) -> bool {
        matches!(self.heap.symbol(id), Some(name) if name != "T")
    }

    /// Check that `id` is a kernel term.
    ///
    /// Terms are variables, `(QUOTE x)`, `(f a ...)` for a function symbol
    /// `f`, and `((LAMBDA (x ...) body) a ...)` with distinct formals, as
    /// many actuals, and a body whose variables are formals.
    pub(crate) fn term(&mut self, id: NodeId, depth: u32) -> Result<(), Halt> {
        if self.terms.contains_key(&id) {
            return Ok(());
        }
        if depth > MAX_DEPTH {
            return reject("term nesting is too deep");
        }
        self.charge(1)?;
        if self.variable(id) {
            self.terms.insert(id, ());
            return Ok(());
        }
        let Some((head, rest)) = self.heap.cons(id) else {
            return reject("an atom other than a variable must be quoted");
        };
        let args = self.list(rest)?;
        match self.heap.symbol(head) {
            Some("QUOTE") if args.len() == 1 => {}
            Some(
                "QUOTE" | "LAMBDA" | "LET" | "FORALL" | "EXISTS" | "PEQUAL*" | "PNOT*" | "POR*",
            ) => return reject("a reserved symbol is not a function"),
            Some(_) => {
                for arg in args {
                    self.term(arg, depth + 1)?;
                }
            }
            None => {
                let (formals, body) = self.lambda(head)?;
                if formals.len() != args.len() {
                    return reject("a lambda has as many actuals as formals");
                }
                self.term(body, depth + 1)?;
                let mut free = Vec::new();
                self.free_variables(body, &mut free, depth + 1)?;
                if free.iter().any(|v| !formals.contains(v)) {
                    return reject("a lambda body mentions only its formals");
                }
                for arg in args {
                    self.term(arg, depth + 1)?;
                }
            }
        }
        self.terms.insert(id, ());
        Ok(())
    }

    /// The formals and body of a `(LAMBDA (x ...) body)` head.
    fn lambda(&mut self, head: NodeId) -> Result<(Vec<NodeId>, NodeId), Halt> {
        let parts = match self.heap.cons(head) {
            Some((lambda, rest)) if self.heap.symbol(lambda) == Some("LAMBDA") => {
                self.list(rest)?
            }
            _ => return reject("expected a function symbol or LAMBDA form"),
        };
        let [formals, body] = parts[..] else {
            return reject("a LAMBDA has formals and a body");
        };
        let formals = self.list(formals)?;
        for (i, &x) in formals.iter().enumerate() {
            if !self.variable(x) || formals[..i].contains(&x) {
                return reject("lambda formals are distinct variables");
            }
        }
        Ok((formals, body))
    }

    /// Free variables of a valid term, in first-occurrence order.
    fn free_variables(
        &mut self,
        id: NodeId,
        out: &mut Vec<NodeId>,
        depth: u32,
    ) -> Result<(), Halt> {
        if depth > MAX_DEPTH {
            return reject("term nesting is too deep");
        }
        self.charge(1)?;
        if self.variable(id) {
            if !out.contains(&id) {
                out.push(id);
            }
            return Ok(());
        }
        let Some((head, rest)) = self.heap.cons(id) else {
            return Ok(());
        };
        if self.heap.symbol(head) == Some("QUOTE") {
            return Ok(());
        }
        for arg in self.list(rest)? {
            self.free_variables(arg, out, depth + 1)?;
        }
        Ok(())
    }

    fn shape(&mut self, id: NodeId) -> Result<Formula, Halt> {
        let Some((head, rest)) = self.heap.cons(id) else {
            return reject("expected a formula");
        };
        let args = self.list(rest)?;
        match (self.heap.symbol(head), &args[..]) {
            (Some("PEQUAL*"), &[a, b]) => Ok(Formula::Equal(a, b)),
            (Some("PNOT*"), &[a]) => Ok(Formula::Not(a)),
            (Some("POR*"), &[a, b]) => Ok(Formula::Or(a, b)),
            _ => reject("expected PEQUAL*, PNOT* or POR*"),
        }
    }

    /// Check that `id` is a formula over kernel terms.
    pub(crate) fn formula(&mut self, id: NodeId, depth: u32) -> Result<(), Halt> {
        if self.formulas.contains_key(&id) {
            return Ok(());
        }
        if depth > MAX_DEPTH {
            return reject("formula nesting is too deep");
        }
        self.charge(1)?;
        match self.shape(id)? {
            Formula::Equal(a, b) => {
                self.term(a, depth + 1)?;
                self.term(b, depth + 1)?;
            }
            Formula::Not(a) => self.formula(a, depth + 1)?,
            Formula::Or(a, b) => {
                self.formula(a, depth + 1)?;
                self.formula(b, depth + 1)?;
            }
        }
        self.formulas.insert(id, ());
        Ok(())
    }

    fn intern(&mut self, items: &[NodeId]) -> Result<NodeId, Halt> {
        self.charge(items.len() as u64)?;
        Ok(self.heap.intern_list(items, None)?)
    }

    fn make(&mut self, head: &str, args: &[NodeId]) -> Result<NodeId, Halt> {
        let mut items = vec![self.sym(head)?];
        items.extend_from_slice(args);
        self.intern(&items)
    }

    /// Replace in a term: variables by `sigma`, or occurrences of `from` by
    /// `to`. Lambda bodies are closed and quotations are data, so neither is
    /// entered.
    fn replace(
        &mut self,
        id: NodeId,
        edit: &Edit,
        memo: &mut HashMap<NodeId, NodeId>,
        depth: u32,
    ) -> Result<NodeId, Halt> {
        if let Some(&done) = memo.get(&id) {
            return Ok(done);
        }
        if depth > MAX_DEPTH {
            return reject("term nesting is too deep");
        }
        self.charge(1)?;
        let result = match edit {
            Edit::Term { from, to } if *from == id => *to,
            Edit::Sigma(sigma) if self.variable(id) => sigma.get(&id).copied().unwrap_or(id),
            _ => match self.heap.cons(id) {
                Some((head, rest)) if self.heap.symbol(head) != Some("QUOTE") => {
                    let args = self.list(rest)?;
                    let mut items = vec![head];
                    for arg in args {
                        items.push(self.replace(arg, edit, memo, depth + 1)?);
                    }
                    self.intern(&items)?
                }
                _ => id,
            },
        };
        memo.insert(id, result);
        Ok(result)
    }

    fn replace_formula(
        &mut self,
        id: NodeId,
        edit: &Edit,
        memo: &mut HashMap<NodeId, NodeId>,
        depth: u32,
    ) -> Result<NodeId, Halt> {
        if depth > MAX_DEPTH {
            return reject("formula nesting is too deep");
        }
        self.charge(1)?;
        match self.shape(id)? {
            Formula::Equal(a, b) => {
                let a = self.replace(a, edit, memo, depth + 1)?;
                let b = self.replace(b, edit, memo, depth + 1)?;
                self.make("PEQUAL*", &[a, b])
            }
            Formula::Not(a) => {
                let a = self.replace_formula(a, edit, memo, depth + 1)?;
                self.make("PNOT*", &[a])
            }
            Formula::Or(a, b) => {
                let a = self.replace_formula(a, edit, memo, depth + 1)?;
                let b = self.replace_formula(b, edit, memo, depth + 1)?;
                self.make("POR*", &[a, b])
            }
        }
    }

    /// A substitution list `((x . t) ...)` of distinct variables to terms.
    fn sigma(&mut self, extras: NodeId) -> Result<Edit, Halt> {
        let mut sigma = HashMap::new();
        for pair in self.list(extras)? {
            let Some((x, t)) = self.heap.cons(pair) else {
                return reject("a substitution pairs a variable with a term");
            };
            if !self.variable(x) || sigma.contains_key(&x) {
                return reject("a substitution binds distinct variables");
            }
            self.term(t, 0)?;
            sigma.insert(x, t);
        }
        Ok(Edit::Sigma(sigma))
    }

    fn quoted(&self, id: NodeId) -> Option<NodeId> {
        let (head, rest) = self.heap.cons(id)?;
        let (datum, nil) = self.heap.cons(rest)?;
        (self.heap.symbol(head) == Some("QUOTE") && self.heap.node(nil) == Some(SyntaxNode::Nil))
            .then_some(datum)
    }

    fn natural(&self, id: NodeId) -> Option<u128> {
        self.heap.integer(id)?.parse().ok()
    }

    /// The value of a primitive on constant data, or `None` if `f` is not a
    /// primitive of this arity or the data are out of its range.
    fn evaluate(&mut self, f: &str, data: &[NodeId]) -> Result<Option<NodeId>, Halt> {
        let truth = |kernel: &mut Self, b: bool| -> Result<NodeId, Halt> {
            if b {
                kernel.sym("T")
            } else {
                Ok(kernel.heap.intern_nil()?)
            }
        };
        let nil = self.heap.intern_nil()?;
        Ok(Some(match (f, data) {
            ("IF", &[c, a, b]) => {
                if c != nil {
                    a
                } else {
                    b
                }
            }
            ("EQUAL", &[a, b]) => truth(self, a == b)?,
            ("CONS", &[a, b]) => self.heap.intern_cons(a, b)?,
            ("CAR", &[a]) => self.heap.cons(a).map_or(nil, |(car, _)| car),
            ("CDR", &[a]) => self.heap.cons(a).map_or(nil, |(_, cdr)| cdr),
            ("CONSP", &[a]) => truth(self, self.heap.cons(a).is_some())?,
            ("SYMBOLP", &[a]) => {
                let symbol = a == nil || self.heap.symbol(a).is_some();
                truth(self, symbol)?
            }
            ("NATP", &[a]) => {
                let natural = self.heap.integer(a).is_some_and(|n| !n.starts_with('-'));
                truth(self, natural)?
            }
            ("<", &[a, b]) => match (self.natural(a), self.natural(b)) {
                (Some(a), Some(b)) => truth(self, a < b)?,
                _ => return Ok(None),
            },
            ("+", &[a, b]) => match (self.natural(a), self.natural(b)) {
                (Some(a), Some(b)) => match a.checked_add(b) {
                    Some(sum) => self.heap.intern_int(&sum.to_string())?,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }))
    }

    fn equation(&mut self, id: NodeId) -> Result<(NodeId, NodeId), Halt> {
        match self.shape(id)? {
            Formula::Equal(a, b) => Ok((a, b)),
            _ => reject("expected an equation"),
        }
    }

    fn disjunction(&mut self, id: NodeId) -> Result<(NodeId, NodeId), Halt> {
        match self.shape(id)? {
            Formula::Or(a, b) => Ok((a, b)),
            _ => reject("expected a disjunction"),
        }
    }

    fn negation(&mut self, id: NodeId) -> Result<NodeId, Halt> {
        match self.shape(id)? {
            Formula::Not(a) => Ok(a),
            _ => reject("expected a negation"),
        }
    }

    fn named(&self, extras: NodeId) -> Result<String, Halt> {
        match self.heap.symbol(extras) {
            Some(name) => Ok(name.to_owned()),
            None => reject("the extras must name a declaration"),
        }
    }

    /// Whether the conclusion is, up to renaming its free variables, the
    /// stored declaration of `kind` named `name`.
    fn cites(
        &mut self,
        name: &str,
        kinds: &[DeclarationKind],
        citeable: bool,
        formula: NodeId,
    ) -> Result<bool, Halt> {
        let Some(decl) = self.lookup(name, citeable)? else {
            return reject(format!("{name} is not a citeable declaration here"));
        };
        if !kinds.contains(&decl.kind) {
            return reject(format!("{name} is not of the cited kind"));
        }
        self.charge(64)?;
        Ok(formula_term(&self.heap, formula)? == decl.term)
    }

    /// Whether `name`'s definition reaches `name` again through the
    /// definitions it calls in this world.
    fn recursive(&mut self, name: &str, decl: &Declaration) -> Result<bool, Halt> {
        let mut seen = std::collections::BTreeSet::new();
        let mut pending: Vec<String> = decl.references().into_iter().collect();
        while let Some(callee) = pending.pop() {
            if callee == name {
                return Ok(true);
            }
            if !seen.insert(callee.clone()) {
                continue;
            }
            if let Some(found) = self.lookup(&callee, false)?
                && matches!(
                    found.kind,
                    DeclarationKind::Define | DeclarationKind::Skolem
                )
            {
                pending.extend(found.references());
            }
        }
        Ok(false)
    }

    /// Check an appeal `(method conclusion [subproofs [extras]])` and return
    /// its conclusion.
    ///
    /// A subproof shared in the arena is checked once.
    pub(crate) fn prove(&mut self, appeal: NodeId, depth: u32) -> Result<NodeId, Halt> {
        if let Some(&conclusion) = self.proved.get(&appeal) {
            return Ok(conclusion);
        }
        if depth > MAX_DEPTH {
            return reject("proof nesting is too deep");
        }
        self.charge(8)?;
        let parts = self.list(appeal)?;
        let (method, conclusion, subproofs, extras) = match parts[..] {
            [m, c] => (m, c, None, None),
            [m, c, s] => (m, c, Some(s), None),
            [m, c, s, e] => (m, c, Some(s), Some(e)),
            _ => return reject("an appeal has a method, a conclusion, subproofs and extras"),
        };
        let nil = self.heap.intern_nil()?;
        let extras = extras.unwrap_or(nil);
        let method_name = self.heap.symbol(method).unwrap_or_default().to_owned();
        let Some(rule) = Rule::parse(&method_name) else {
            return reject(format!("unknown method {method_name}"));
        };
        if !self.epoch.allows(rule) {
            return reject(format!(
                "{method_name} needs level {}; this checker is level {}",
                rule.level(),
                self.epoch.level
            ));
        }
        self.formula(conclusion, 0)?;
        let mut premises = Vec::new();
        for sub in self.list(subproofs.unwrap_or(nil))? {
            premises.push(self.prove(sub, depth + 1)?);
        }
        let arity = match rule {
            Rule::Expansion
            | Rule::Contraction
            | Rule::Associativity
            | Rule::Instantiation
            | Rule::Symmetry
            | Rule::Commutativity => Some(1),
            Rule::Cut | Rule::Rewrite | Rule::Transitivity | Rule::ModusPonens => Some(2),
            Rule::Congruence => None,
            _ => Some(0),
        };
        if arity.is_some_and(|n| n != premises.len()) {
            return reject(format!(
                "{method_name} takes {} subproofs",
                arity.unwrap_or(0)
            ));
        }
        let ok = match rule {
            Rule::Axiom => {
                let name = self.named(extras)?;
                self.cites(&name, &[DeclarationKind::Axiom], false, conclusion)?
            }
            Rule::Theorem => {
                let name = self.named(extras)?;
                self.cites(
                    &name,
                    &[DeclarationKind::Theorem, DeclarationKind::Axiom],
                    true,
                    conclusion,
                )?
            }
            Rule::PropositionalSchema => {
                let (left, right) = self.disjunction(conclusion)?;
                self.negation(left).ok() == Some(right)
            }
            Rule::Reflexivity => {
                let (a, b) = self.equation(conclusion)?;
                a == b
            }
            Rule::Expansion => self.disjunction(conclusion)?.1 == premises[0],
            Rule::Contraction => {
                let (a, b) = self.disjunction(premises[0])?;
                a == b && a == conclusion
            }
            Rule::Associativity => {
                let (a, bc) = self.disjunction(premises[0])?;
                let (b, c) = self.disjunction(bc)?;
                let ab = self.make("POR*", &[a, b])?;
                self.make("POR*", &[ab, c])? == conclusion
            }
            Rule::Cut => {
                let (a, b) = self.disjunction(premises[0])?;
                let (not_a, c) = self.disjunction(premises[1])?;
                self.negation(not_a)? == a && self.make("POR*", &[b, c])? == conclusion
            }
            Rule::Instantiation => {
                let sigma = self.sigma(extras)?;
                self.replace_formula(premises[0], &sigma, &mut HashMap::new(), 0)? == conclusion
            }
            Rule::BetaReduction => {
                let (redex, reduct) = self.equation(conclusion)?;
                let Some((head, rest)) = self.heap.cons(redex) else {
                    return reject("expected a lambda application");
                };
                if self.heap.symbol(head).is_some() {
                    return reject("expected a lambda application");
                }
                let (formals, body) = self.lambda(head)?;
                let actuals = self.list(rest)?;
                let sigma = Edit::Sigma(formals.into_iter().zip(actuals).collect());
                self.replace(body, &sigma, &mut HashMap::new(), 0)? == reduct
            }
            Rule::Definition => {
                let (call, body) = self.equation(conclusion)?;
                let Some((f, rest)) = self.heap.cons(call) else {
                    return reject("expected a function call");
                };
                let name = self.named(f)?;
                let formals = self.list(rest)?;
                for (i, &x) in formals.iter().enumerate() {
                    if !self.variable(x) || formals[..i].contains(&x) {
                        return reject("definition formals are distinct variables");
                    }
                }
                if PRIMITIVES.contains(&name.as_str()) || RESERVED.contains(&name.as_str()) {
                    return reject(format!("{name} is a primitive, not a definition"));
                }
                let mut free = Vec::new();
                self.free_variables(body, &mut free, 0)?;
                if free.iter().any(|v| !formals.contains(v)) {
                    return reject("a definition body mentions only its formals");
                }
                let Some(decl) = self.lookup(&name, false)? else {
                    return reject(format!("{name} is not defined here"));
                };
                self.charge(64)?;
                let matches = decl.kind == DeclarationKind::Define
                    && decl.arity as usize == formals.len()
                    && definition_term(&self.heap, &formals, body)? == decl.term;
                if matches && self.recursive(&name, &decl)? {
                    return reject(format!(
                        "{name} calls itself; recursive definitions need a termination argument"
                    ));
                }
                matches
            }
            Rule::BaseEval => {
                let (call, value) = self.equation(conclusion)?;
                let Some((f, rest)) = self.heap.cons(call) else {
                    return reject("expected a primitive call");
                };
                let f = self.named(f)?;
                let mut data = Vec::new();
                for arg in self.list(rest)? {
                    match self.quoted(arg) {
                        Some(datum) => data.push(datum),
                        None => return reject("BASE-EVAL needs quoted arguments"),
                    }
                }
                match (self.evaluate(&f, &data)?, self.quoted(value)) {
                    (Some(expected), Some(found)) => expected == found,
                    _ => false,
                }
            }
            Rule::Rewrite => {
                let (from, to) = self.equation(premises[0])?;
                let edit = Edit::Term { from, to };
                self.replace_formula(premises[1], &edit, &mut HashMap::new(), 0)? == conclusion
            }
            Rule::Transitivity => {
                let (a, b) = self.equation(premises[0])?;
                let (b2, c) = self.equation(premises[1])?;
                b == b2 && self.make("PEQUAL*", &[a, c])? == conclusion
            }
            Rule::Symmetry => {
                let (a, b) = self.equation(premises[0])?;
                self.make("PEQUAL*", &[b, a])? == conclusion
            }
            Rule::ModusPonens => {
                let (not_a, b) = self.disjunction(premises[0])?;
                self.negation(not_a)? == premises[1] && b == conclusion
            }
            Rule::Congruence => {
                let (left, right) = self.equation(conclusion)?;
                match (self.heap.cons(left), self.heap.cons(right)) {
                    (Some((f, a)), Some((g, b))) if f == g && self.heap.symbol(f).is_some() => {
                        let (a, b) = (self.list(a)?, self.list(b)?);
                        let mut equal = a.len() == premises.len() && b.len() == premises.len();
                        for (i, &premise) in premises.iter().enumerate().take(a.len().min(b.len()))
                        {
                            equal &= self.equation(premise)? == (a[i], b[i]);
                        }
                        equal && self.heap.symbol(f) != Some("QUOTE")
                    }
                    _ => false,
                }
            }
            Rule::Commutativity => {
                let (a, b) = self.disjunction(premises[0])?;
                self.make("POR*", &[b, a])? == conclusion
            }
            Rule::TheoremInstance => {
                let [name, general, sigma] = self.list(extras)?[..] else {
                    return reject("THEOREM-INSTANCE extras are (name formula sigma)");
                };
                let name = self.named(name)?;
                self.formula(general, 0)?;
                let sigma = self.sigma(sigma)?;
                self.cites(
                    &name,
                    &[DeclarationKind::Theorem, DeclarationKind::Axiom],
                    true,
                    general,
                )? && self.replace_formula(general, &sigma, &mut HashMap::new(), 0)? == conclusion
            }
        };
        if !ok {
            return reject(format!("{method_name} does not justify its conclusion"));
        }
        self.proved.insert(appeal, conclusion);
        Ok(conclusion)
    }
}

enum Edit {
    Sigma(HashMap<NodeId, NodeId>),
    Term { from: NodeId, to: NodeId },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reader;

    #[derive(Default)]
    struct Fixed(Vec<(String, Declaration, bool)>);

    impl Declarations for Fixed {
        fn lookup(&mut self, name: &str, citeable: bool) -> Result<Option<Declaration>, Error> {
            Ok(self
                .0
                .iter()
                .find(|(n, _, c)| n == name && (*c || !citeable))
                .map(|(_, d, _)| d.clone()))
        }
    }

    fn decl(text: &str) -> (String, Declaration) {
        let mut arena = SyntaxArena::default();
        let root = Reader::new(text).read(&mut arena).unwrap().unwrap();
        let event = crate::Event::new(&arena, root).unwrap();
        (
            event.name().map_or_else(
                || arena.symbol(event.arguments()[0]).unwrap().to_owned(),
                str::to_owned,
            ),
            crate::declaration(&event).unwrap().unwrap(),
        )
    }

    fn run(level: u8, world: &mut Fixed, proof: &str) -> Result<String, Halt> {
        let mut kernel = Kernel::new(CheckerEpoch::standard(level, "P").unwrap(), world);
        let appeal = Reader::new(proof).read(kernel.heap()).unwrap().unwrap();
        let conclusion = kernel.prove(appeal, 0)?;
        Ok(kernel.heap.to_sexpr(conclusion).unwrap())
    }

    fn world() -> Fixed {
        let mut world = Fixed::default();
        for (text, citeable) in [
            ("(AXIOM IF-TRUE (PEQUAL* (IF (QUOTE T) Y Z) Y))", true),
            ("(DEFUN TWICE (X) (CONS X X))", false),
            ("(VERIFY OLD (PEQUAL* (TWICE A) (CONS A A)) P)", true),
            ("(VERIFY NEW (PEQUAL* (TWICE B) B) P)", false),
            ("(DEFUN LOOSE (X) Y)", false),
            ("(DEFUN SPIN (X) (TURN X))", false),
            ("(DEFUN TURN (X) (SPIN X))", false),
            ("(DEFUN CAR (X) (QUOTE 5))", false),
        ] {
            let (name, d) = decl(text);
            world.0.push((name, d, citeable));
        }
        world
    }

    #[test]
    fn core_rules_accept_valid_steps() {
        let mut w = world();
        for proof in [
            "(REFLEXIVITY (PEQUAL* X X))",
            "(PROPOSITIONAL-SCHEMA (POR* (PNOT* (PEQUAL* X Y)) (PEQUAL* X Y)))",
            "(DEFINITION (PEQUAL* (TWICE Q) (CONS Q Q)))",
            "(AXIOM (PEQUAL* (IF (QUOTE T) B C) B) () IF-TRUE)",
            "(THEOREM (PEQUAL* (TWICE Z) (CONS Z Z)) () OLD)",
            "(INSTANTIATION (PEQUAL* (TWICE (QUOTE 1)) (CONS (QUOTE 1) (QUOTE 1))) \
               ((DEFINITION (PEQUAL* (TWICE X) (CONS X X)))) ((X . (QUOTE 1))))",
            "(BETA-REDUCTION (PEQUAL* ((LAMBDA (X Y) (CONS Y X)) A (QUOTE 2)) (CONS (QUOTE 2) A)))",
            "(BASE-EVAL (PEQUAL* (+ (QUOTE 2) (QUOTE 40)) (QUOTE 42)))",
            "(BASE-EVAL (PEQUAL* (CAR (QUOTE (A . B))) (QUOTE A)))",
            "(BASE-EVAL (PEQUAL* (NATP (QUOTE 340282366920938463463374607431768211456)) (QUOTE T)))",
            "(CONTRACTION (PEQUAL* X X) ((EXPANSION (POR* (PEQUAL* X X) (PEQUAL* X X)) \
               ((REFLEXIVITY (PEQUAL* X X))))))",
        ] {
            assert!(run(1, &mut w, proof).is_ok(), "{proof}");
        }
    }

    #[test]
    fn wrong_steps_and_uncertified_rules_are_rejected() {
        let mut w = world();
        for (level, proof) in [
            (1, "(REFLEXIVITY (PEQUAL* X Y))"),
            (1, "(THEOREM (PEQUAL* (TWICE B) B) () NEW)"),
            (1, "(AXIOM (PEQUAL* (TWICE Z) (CONS Z Z)) () OLD)"),
            (1, "(DEFINITION (PEQUAL* (TWICE Q) (CONS Q R)))"),
            (1, "(BASE-EVAL (PEQUAL* (+ (QUOTE 2) (QUOTE 2)) (QUOTE 5)))"),
            (1, "(REFLEXIVITY (PEQUAL* T T))"),
            (1, "(SYMMETRY (PEQUAL* Y X) ((REFLEXIVITY (PEQUAL* X X))))"),
            (3, "(SYMMETRY (PEQUAL* X X) ((REFLEXIVITY (PEQUAL* X X))))"),
            (1, "(BETA-REDUCTION (PEQUAL* ((LAMBDA (X) Y) A) Y))"),
            (1, "(DEFINITION (PEQUAL* (LOOSE X) Y))"),
            (1, "(DEFINITION (PEQUAL* (SPIN X) (TURN X)))"),
            (1, "(DEFINITION (PEQUAL* (CAR X) (QUOTE 5)))"),
            (
                1,
                "(BASE-EVAL (PEQUAL* (NATP (QUOTE 340282366920938463463374607431768211456)) \
                 (QUOTE NIL)))",
            ),
        ] {
            assert!(
                matches!(run(level, &mut w, proof), Err(Halt::Reject(_))),
                "{proof}"
            );
        }
        assert!(
            run(
                4,
                &mut w,
                "(SYMMETRY (PEQUAL* X X) ((REFLEXIVITY (PEQUAL* X X))))"
            )
            .is_ok()
        );
    }

    #[test]
    fn shared_subproofs_are_checked_once_and_gas_is_bounded() {
        let mut w = world();
        // A subproof used twice, labelled or written out, is one node and
        // is checked once.
        for proof in [
            "(TRANSITIVITY (PEQUAL* X X) (#1=(REFLEXIVITY (PEQUAL* X X)) #1#))",
            "(TRANSITIVITY (PEQUAL* X X) ((REFLEXIVITY (PEQUAL* X X)) (REFLEXIVITY (PEQUAL* X X))))",
        ] {
            let mut kernel = Kernel::new(CheckerEpoch::standard(3, "P").unwrap(), &mut w);
            let appeal = Reader::new(proof).read(kernel.heap()).unwrap().unwrap();
            kernel.prove(appeal, 0).unwrap();
            assert_eq!(kernel.proved.len(), 2);
        }
        let mut kernel = Kernel::new(CheckerEpoch::new(1, "P", 10).unwrap(), &mut w);
        let appeal = Reader::new("(DEFINITION (PEQUAL* (TWICE Q) (CONS Q Q)))")
            .read(kernel.heap())
            .unwrap()
            .unwrap();
        assert!(matches!(kernel.prove(appeal, 0), Err(Halt::Gas { used }) if used > 10));
    }

    #[test]
    fn epoch_records_round_trip_and_check_rules() {
        let epoch = CheckerEpoch::standard(5, "PROOFP-5").unwrap();
        assert_eq!(CheckerEpoch::from_value(epoch.value()).unwrap(), epoch);
        let Value::Map(mut fields) = epoch.value() else {
            unreachable!()
        };
        fields.insert("level".into(), num(6));
        assert!(CheckerEpoch::from_value(Value::Map(fields)).is_err());
    }
}
