//! A small verifier for a subset of the Metamath language.
//!
//! The kernel reads a database made of several sources, each with a [`Role`]
//! that limits what it may declare, and checks every proof in it. It never
//! reads files, follows includes or runs code from its input.

use std::collections::{HashMap, HashSet};
use std::fmt;

/// The typecode of provable statements.
pub const PROVABLE: &str = "|-";

/// What one source of a database may declare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Grammar: constants (`$c`), variables (`$v`), floating hypotheses
    /// (`$f`, never of typecode `|-`) and syntax axioms, which are `$a`
    /// statements of any typecode except `|-`. Only grammar may declare these.
    Syntax,
    /// Logic: axioms of typecode `|-` with their hypotheses.
    Theory,
    /// Proved statements (`$p`) with their hypotheses; no axioms.
    Library,
}

/// Work limits for one database.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Tokens across all sources, comments included.
    pub tokens: usize,
    /// Symbols in one statement or proof-stack entry, typecode included.
    pub expression: usize,
    /// Labels in one proof.
    pub steps: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            tokens: 1 << 20,
            expression: 1 << 10,
            steps: 1 << 14,
        }
    }
}

/// Why the kernel refused a database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    /// The index of the source being read.
    pub source: usize,
    /// The statement being read, if it has a label.
    pub label: Option<String>,
    /// What was wrong.
    pub reason: String,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.label {
            Some(label) => write!(f, "source {}, {label}: {}", self.source, self.reason),
            None => write!(f, "source {}: {}", self.source, self.reason),
        }
    }
}

/// The interface of an assertion: what a use must supply and what it yields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Mandatory hypotheses in database order. `true` marks a floating
    /// (`$f`) one. Each is a typecode followed by symbols.
    pub hypotheses: Vec<(bool, Vec<String>)>,
    /// Mandatory disjoint-variable pairs, each pair sorted, the list sorted.
    pub disjoint: Vec<(String, String)>,
    /// The typecode and symbols of the conclusion.
    pub conclusion: Vec<String>,
}

impl Frame {
    /// The conclusion, preceded by any essential hypotheses and followed by
    /// any disjoint-variable pairs: `|- a & |- b => |- c [disjoint x y]`.
    pub fn statement(&self) -> String {
        let essentials: Vec<String> = self
            .hypotheses
            .iter()
            .filter(|(floating, _)| !floating)
            .map(|(_, e)| e.join(" "))
            .collect();
        let mut text = self.conclusion.join(" ");
        if !essentials.is_empty() {
            text = format!("{} => {text}", essentials.join(" & "));
        }
        if !self.disjoint.is_empty() {
            let pairs: Vec<String> = self
                .disjoint
                .iter()
                .map(|(x, y)| format!("{x} {y}"))
                .collect();
            text = format!("{text} [disjoint {}]", pairs.join(", "));
        }
        text
    }
}

/// An axiom or a checked theorem of a database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assertion {
    /// Its label.
    pub label: String,
    /// The index of the source that declared it.
    pub source: usize,
    /// `true` for a `$p` statement whose proof was checked.
    pub proved: bool,
    /// Its interface.
    pub frame: Frame,
}

/// A database whose every proof checked.
#[derive(Clone, Debug)]
pub struct Database {
    assertions: Vec<Assertion>,
    labels: HashMap<String, usize>,
}

impl Database {
    /// Read the sources in order and check every proof.
    ///
    /// The kernel supports `$c`, `$v`, `$f`, `$e`, `$d`, `$a`, `$p`, `${`,
    /// `$}` and comments, with uncompressed proofs. It rejects includes,
    /// compressed or incomplete proofs, non-ASCII input, a statement that
    /// its source's [`Role`] does not allow, and scopes that do not close in
    /// the source that opened them. Constants may only be declared in the
    /// outermost scope, and `$e` and `$d` only inside a block, so neither
    /// reaches another source. Only grammar declares variables and their
    /// floating hypotheses, so a floating hypothesis is never a hidden
    /// premise. Labels are unique and distinct from math symbols.
    pub fn load(sources: &[(Role, &[u8])], limits: Limits) -> Result<Self, Rejection> {
        let mut reader = Reader::new(limits);
        for (index, (role, text)) in sources.iter().enumerate() {
            reader.source = index;
            reader.read(*role, text)?;
        }
        Ok(reader.finish())
    }

    /// All axioms and theorems, in database order.
    pub fn assertions(&self) -> &[Assertion] {
        &self.assertions
    }

    /// The assertion with this label.
    pub fn assertion(&self, label: &str) -> Option<&Assertion> {
        self.labels.get(label).map(|&i| &self.assertions[i])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Constant,
    Variable,
}

struct Hyp {
    floating: bool,
    expr: Vec<u32>,
}

struct Assert {
    hyps: Vec<usize>,
    disjoint: Vec<(u32, u32)>,
    expr: Vec<u32>,
}

#[derive(Default)]
struct Scope {
    vars: Vec<u32>,
    floats: Vec<(u32, usize)>,
    essentials: Vec<usize>,
    disjoint: Vec<Vec<u32>>,
}

enum Label {
    Hyp(usize),
    Assert(usize),
}

struct Reader {
    limits: Limits,
    source: usize,
    tokens: usize,
    symbols: Vec<String>,
    ids: HashMap<String, u32>,
    kinds: Vec<Kind>,
    active: HashSet<u32>,
    hyps: Vec<Hyp>,
    asserts: Vec<Assert>,
    labels: HashMap<String, Label>,
    scopes: Vec<Scope>,
    public: Vec<Assertion>,
}

fn is_label(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl Reader {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            source: 0,
            tokens: 0,
            symbols: Vec::new(),
            ids: HashMap::new(),
            kinds: Vec::new(),
            active: HashSet::new(),
            hyps: Vec::new(),
            asserts: Vec::new(),
            labels: HashMap::new(),
            scopes: vec![Scope::default()],
            public: Vec::new(),
        }
    }

    fn finish(self) -> Database {
        let labels = self
            .public
            .iter()
            .enumerate()
            .map(|(i, a)| (a.label.clone(), i))
            .collect();
        Database {
            assertions: self.public,
            labels,
        }
    }

    fn reject<T>(&self, label: Option<&str>, reason: impl Into<String>) -> Result<T, Rejection> {
        Err(Rejection {
            source: self.source,
            label: label.map(str::to_owned),
            reason: reason.into(),
        })
    }

    fn read(&mut self, role: Role, text: &[u8]) -> Result<(), Rejection> {
        if let Some(b) = text
            .iter()
            .find(|b| !(b.is_ascii_graphic() || b" \t\r\n\x0c".contains(b)))
        {
            return self.reject(None, format!("byte {b:#04x} is not printable ASCII"));
        }
        let text = std::str::from_utf8(text).expect("checked ASCII");
        let mut tokens = text.split_ascii_whitespace();
        let depth = self.scopes.len();
        while let Some(token) = tokens.next() {
            self.count()?;
            match token {
                "$(" => self.comment(&mut tokens)?,
                "${" => self.scopes.push(Scope::default()),
                "$}" => {
                    if self.scopes.len() <= depth {
                        return self.reject(None, "`$}` without a matching `${` in this source");
                    }
                    let scope = self.scopes.pop().expect("an open scope");
                    for var in scope.vars {
                        self.active.remove(&var);
                    }
                }
                "$c" => {
                    let symbols = self.statement(&mut tokens, None)?;
                    if role != Role::Syntax {
                        return self.reject(None, "only syntax may declare constants");
                    }
                    if self.scopes.len() != 1 {
                        return self.reject(None, "constants belong in the outermost scope");
                    }
                    for symbol in symbols {
                        self.declare(symbol, Kind::Constant)?;
                    }
                }
                "$v" => {
                    let symbols = self.statement(&mut tokens, None)?;
                    if role != Role::Syntax {
                        return self.reject(None, "only syntax may declare variables");
                    }
                    for symbol in symbols {
                        self.declare(symbol, Kind::Variable)?;
                    }
                }
                "$d" => {
                    let symbols = self.statement(&mut tokens, None)?;
                    if self.scopes.len() == 1 {
                        return self.reject(None, "`$d` belongs inside a `${ ... $}` block");
                    }
                    let mut vars = Vec::new();
                    for symbol in &symbols {
                        let id = self.active_var(symbol, None)?;
                        if vars.contains(&id) {
                            return self.reject(None, format!("`$d` repeats {symbol}"));
                        }
                        vars.push(id);
                    }
                    if vars.len() < 2 {
                        return self.reject(None, "`$d` needs two variables");
                    }
                    self.scopes.last_mut().expect("a scope").disjoint.push(vars);
                }
                "$[" => return self.reject(None, "includes are not supported"),
                label if is_label(label) => {
                    let keyword = tokens.next().unwrap_or("");
                    self.count()?;
                    self.labelled(role, label, keyword, &mut tokens)?;
                }
                other => return self.reject(None, format!("unexpected token {other}")),
            }
        }
        if self.scopes.len() != depth {
            return self.reject(None, "a `${` is not closed in this source");
        }
        Ok(())
    }

    fn count(&mut self) -> Result<(), Rejection> {
        self.tokens += 1;
        if self.tokens > self.limits.tokens {
            return self.reject(None, "token limit exceeded");
        }
        Ok(())
    }

    fn comment<'a>(&mut self, tokens: &mut impl Iterator<Item = &'a str>) -> Result<(), Rejection> {
        loop {
            match tokens.next() {
                None => return self.reject(None, "unterminated comment"),
                Some("$)") => return Ok(()),
                Some(t) if t.contains("$(") || t.contains("$)") => {
                    return self.reject(None, "comment delimiter inside a comment");
                }
                Some(_) => self.count()?,
            }
        }
    }

    /// Tokens up to `$.` (or `$=` when `stop` is given), which must be math symbols.
    fn statement<'a>(
        &mut self,
        tokens: &mut impl Iterator<Item = &'a str>,
        label: Option<&str>,
    ) -> Result<Vec<&'a str>, Rejection> {
        let mut out = Vec::new();
        loop {
            let Some(token) = tokens.next() else {
                return self.reject(label, "statement does not end with `$.`");
            };
            self.count()?;
            match token {
                "$." | "$=" => {
                    if token == "$=" && label.is_none() {
                        return self.reject(label, "unexpected `$=`");
                    }
                    if token == "$=" {
                        out.push("$=");
                    }
                    return Ok(out);
                }
                t if t.contains('$') => {
                    return self.reject(label, format!("unexpected keyword {t}"));
                }
                t => {
                    if out.len() >= self.limits.expression {
                        return self.reject(label, "expression limit exceeded");
                    }
                    out.push(t);
                }
            }
        }
    }

    fn declare(&mut self, symbol: &str, kind: Kind) -> Result<(), Rejection> {
        if self.labels.contains_key(symbol) {
            return self.reject(None, format!("{symbol} is already a label"));
        }
        let id = match self.ids.get(symbol) {
            Some(&id) => {
                if kind == Kind::Constant || self.kinds[id as usize] == Kind::Constant {
                    return self.reject(None, format!("{symbol} is already declared"));
                }
                if self.active.contains(&id) {
                    return self.reject(None, format!("variable {symbol} is already active"));
                }
                id
            }
            None => {
                let id = u32::try_from(self.symbols.len()).expect("token limit bounds symbols");
                self.symbols.push(symbol.to_owned());
                self.ids.insert(symbol.to_owned(), id);
                self.kinds.push(kind);
                id
            }
        };
        if kind == Kind::Variable {
            self.active.insert(id);
            self.scopes.last_mut().expect("a scope").vars.push(id);
        }
        Ok(())
    }

    fn active_var(&self, symbol: &str, label: Option<&str>) -> Result<u32, Rejection> {
        match self.ids.get(symbol) {
            Some(&id) if self.kinds[id as usize] == Kind::Variable && self.active.contains(&id) => {
                Ok(id)
            }
            _ => self.reject(label, format!("{symbol} is not an active variable")),
        }
    }

    fn constant(&self, symbol: &str, label: &str) -> Result<u32, Rejection> {
        match self.ids.get(symbol) {
            Some(&id) if self.kinds[id as usize] == Kind::Constant => Ok(id),
            _ => self.reject(Some(label), format!("typecode {symbol} is not a constant")),
        }
    }

    fn float_of(&self, var: u32) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .flat_map(|s| s.floats.iter())
            .find(|(v, _)| *v == var)
            .map(|&(_, h)| h)
    }

    /// A typecode and symbols, each variable active with an active `$f`.
    fn expression(&self, symbols: &[&str], label: &str) -> Result<Vec<u32>, Rejection> {
        let Some((typecode, rest)) = symbols.split_first() else {
            return self.reject(Some(label), "missing typecode");
        };
        let mut expr = vec![self.constant(typecode, label)?];
        for symbol in rest {
            let Some(&id) = self.ids.get(*symbol) else {
                return self.reject(Some(label), format!("{symbol} is not declared"));
            };
            if self.kinds[id as usize] == Kind::Variable {
                if !self.active.contains(&id) {
                    return self.reject(Some(label), format!("{symbol} is not active"));
                }
                if self.float_of(id).is_none() {
                    return self.reject(Some(label), format!("{symbol} has no active `$f`"));
                }
            }
            expr.push(id);
        }
        Ok(expr)
    }

    fn labelled<'a>(
        &mut self,
        role: Role,
        label: &str,
        keyword: &str,
        tokens: &mut impl Iterator<Item = &'a str>,
    ) -> Result<(), Rejection> {
        if self.labels.contains_key(label) || self.ids.contains_key(label) {
            return self.reject(Some(label), "label is not unique");
        }
        match keyword {
            "$f" => {
                let symbols = self.statement(tokens, None)?;
                let [typecode, var] = symbols[..] else {
                    return self.reject(Some(label), "`$f` takes a typecode and a variable");
                };
                if role != Role::Syntax || typecode == PROVABLE {
                    return self.reject(
                        Some(label),
                        "only syntax may type a variable, and not as `|-`",
                    );
                }
                let typecode = self.constant(typecode, label)?;
                let var = self.active_var(var, Some(label))?;
                if self.float_of(var).is_some() {
                    return self.reject(Some(label), "variable already has an active `$f`");
                }
                let hyp = self.push_hyp(label, true, vec![typecode, var]);
                self.scopes
                    .last_mut()
                    .expect("a scope")
                    .floats
                    .push((var, hyp));
            }
            "$e" => {
                let symbols = self.statement(tokens, None)?;
                if self.scopes.len() == 1 {
                    return self.reject(Some(label), "`$e` belongs inside a `${ ... $}` block");
                }
                let expr = self.expression(&symbols, label)?;
                let hyp = self.push_hyp(label, false, expr);
                self.scopes
                    .last_mut()
                    .expect("a scope")
                    .essentials
                    .push(hyp);
            }
            "$a" => {
                let symbols = self.statement(tokens, None)?;
                let expr = self.expression(&symbols, label)?;
                let provable = self.symbols[expr[0] as usize] == PROVABLE;
                match (role, provable) {
                    (Role::Syntax, false) | (Role::Theory, true) => {}
                    (Role::Syntax, true) => {
                        return self.reject(Some(label), "syntax may not assert `|-`");
                    }
                    (Role::Theory, false) => {
                        return self.reject(Some(label), "a theory axiom must assert `|-`");
                    }
                    (Role::Library, _) => {
                        return self.reject(Some(label), "a library may not add axioms");
                    }
                }
                self.push_assert(label, false, expr);
            }
            "$p" => {
                if role != Role::Library {
                    return self.reject(Some(label), "only a library may prove theorems");
                }
                let mut symbols = self.statement(tokens, Some(label))?;
                if symbols.pop() != Some("$=") {
                    return self.reject(Some(label), "`$p` needs a proof after `$=`");
                }
                let expr = self.expression(&symbols, label)?;
                let mut proof = Vec::new();
                loop {
                    let Some(token) = tokens.next() else {
                        return self.reject(Some(label), "proof does not end with `$.`");
                    };
                    self.count()?;
                    if token == "$." {
                        break;
                    }
                    if proof.len() >= self.limits.steps {
                        return self.reject(Some(label), "proof step limit exceeded");
                    }
                    proof.push(token);
                }
                self.prove(label, &expr, &proof)?;
                self.push_assert(label, true, expr);
            }
            other => return self.reject(Some(label), format!("unexpected keyword {other:?}")),
        }
        Ok(())
    }

    fn push_hyp(&mut self, label: &str, floating: bool, expr: Vec<u32>) -> usize {
        self.hyps.push(Hyp { floating, expr });
        let index = self.hyps.len() - 1;
        self.labels.insert(label.to_owned(), Label::Hyp(index));
        index
    }

    fn active_hyp(&self, hyp: usize) -> bool {
        self.scopes
            .iter()
            .any(|s| s.essentials.contains(&hyp) || s.floats.iter().any(|&(_, h)| h == hyp))
    }

    /// The mandatory hypotheses and disjoint pairs of an assertion of `expr` here.
    fn frame(&self, expr: &[u32]) -> (Vec<usize>, Vec<(u32, u32)>) {
        let essentials: Vec<usize> = self
            .scopes
            .iter()
            .flat_map(|s| s.essentials.iter().copied())
            .collect();
        let mut vars = HashSet::new();
        for e in essentials
            .iter()
            .map(|&h| &self.hyps[h].expr)
            .chain([&expr.to_vec()])
        {
            vars.extend(
                e[1..]
                    .iter()
                    .filter(|&&s| self.kinds[s as usize] == Kind::Variable),
            );
        }
        let mut hyps: Vec<usize> = vars
            .iter()
            .map(|&v| {
                self.float_of(v)
                    .expect("checked when the expression was read")
            })
            .chain(essentials)
            .collect();
        hyps.sort_unstable();
        let mut disjoint: Vec<(u32, u32)> = self
            .all_disjoint()
            .into_iter()
            .filter(|(x, y)| vars.contains(x) && vars.contains(y))
            .collect();
        disjoint.sort_unstable();
        disjoint.dedup();
        (hyps, disjoint)
    }

    /// Every active disjoint pair, each sorted.
    fn all_disjoint(&self) -> HashSet<(u32, u32)> {
        let mut pairs = HashSet::new();
        for set in self.scopes.iter().flat_map(|s| s.disjoint.iter()) {
            for (i, &x) in set.iter().enumerate() {
                for &y in &set[i + 1..] {
                    pairs.insert((x.min(y), x.max(y)));
                }
            }
        }
        pairs
    }

    fn push_assert(&mut self, label: &str, proved: bool, expr: Vec<u32>) {
        let (hyps, disjoint) = self.frame(&expr);
        let render = |e: &[u32]| {
            e.iter()
                .map(|&s| self.symbols[s as usize].clone())
                .collect()
        };
        let frame = Frame {
            hypotheses: hyps
                .iter()
                .map(|&h| (self.hyps[h].floating, render(&self.hyps[h].expr)))
                .collect(),
            disjoint: {
                let mut d: Vec<(String, String)> = disjoint
                    .iter()
                    .map(|&(x, y)| {
                        let (a, b) = (&self.symbols[x as usize], &self.symbols[y as usize]);
                        if a <= b {
                            (a.clone(), b.clone())
                        } else {
                            (b.clone(), a.clone())
                        }
                    })
                    .collect();
                d.sort();
                d
            },
            conclusion: render(&expr),
        };
        self.public.push(Assertion {
            label: label.to_owned(),
            source: self.source,
            proved,
            frame,
        });
        self.asserts.push(Assert {
            hyps,
            disjoint,
            expr,
        });
        self.labels
            .insert(label.to_owned(), Label::Assert(self.asserts.len() - 1));
    }

    fn prove(&self, label: &str, expr: &[u32], proof: &[&str]) -> Result<(), Rejection> {
        if proof.first() == Some(&"(") {
            return self.reject(Some(label), "compressed proofs are not supported");
        }
        let allowed = self.all_disjoint();
        let mut stack: Vec<Vec<u32>> = Vec::new();
        for (step, name) in proof.iter().enumerate() {
            let fail =
                |reason: String| self.reject(Some(label), format!("step {}: {reason}", step + 1));
            match self.labels.get(*name) {
                _ if *name == "?" => return fail("the proof is incomplete".into()),
                Some(Label::Hyp(h)) if self.active_hyp(*h) => {
                    stack.push(self.hyps[*h].expr.clone())
                }
                Some(Label::Assert(a)) => {
                    let assert = &self.asserts[*a];
                    let Some(base) = stack.len().checked_sub(assert.hyps.len()) else {
                        return fail(format!("{name} needs {} hypotheses", assert.hyps.len()));
                    };
                    let mut subst: HashMap<u32, &[u32]> = HashMap::new();
                    for (entry, &h) in stack[base..].iter().zip(&assert.hyps) {
                        let hyp = &self.hyps[h];
                        if hyp.floating {
                            if entry[0] != hyp.expr[0] {
                                return fail(format!("{name}: typecode mismatch"));
                            }
                            subst.insert(hyp.expr[1], &entry[1..]);
                        }
                    }
                    let apply = |e: &[u32]| -> Vec<u32> {
                        e.iter()
                            .flat_map(|s| match subst.get(s) {
                                Some(value) => value.to_vec(),
                                None => vec![*s],
                            })
                            .collect()
                    };
                    for (entry, &h) in stack[base..].iter().zip(&assert.hyps) {
                        let hyp = &self.hyps[h];
                        if !hyp.floating && apply(&hyp.expr) != *entry {
                            return fail(format!("{name}: hypothesis mismatch"));
                        }
                    }
                    for &(x, y) in &assert.disjoint {
                        let vars = |v: u32| {
                            subst[&v]
                                .iter()
                                .copied()
                                .filter(|&s| self.kinds[s as usize] == Kind::Variable)
                                .collect::<Vec<_>>()
                        };
                        for a in vars(x) {
                            for b in vars(y) {
                                if a == b || !allowed.contains(&(a.min(b), a.max(b))) {
                                    return fail(format!("{name}: disjoint variable violation"));
                                }
                            }
                        }
                    }
                    let result = apply(&assert.expr);
                    if result.len() > self.limits.expression {
                        return fail("expression limit exceeded".into());
                    }
                    stack.truncate(base);
                    stack.push(result);
                }
                _ => {
                    return fail(format!(
                        "{name} is not an active hypothesis or earlier assertion"
                    ));
                }
            }
        }
        match stack.as_slice() {
            [only] if only == expr => Ok(()),
            [_] => self.reject(Some(label), "the proof proves a different statement"),
            _ => self.reject(
                Some(label),
                format!("the proof leaves {} entries on the stack", stack.len()),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The demo0.mm example from the Metamath book (public domain), split by role.
    const DEMO_SYNTAX: &str = "$c 0 + = -> ( ) term wff |- $. $v t r s P Q $.
        tt $f term t $. tr $f term r $. ts $f term s $. wp $f wff P $. wq $f wff Q $.
        tze $a term 0 $. tpl $a term ( t + r ) $. weq $a wff t = r $. wim $a wff ( P -> Q ) $.";
    const DEMO_THEORY: &str =
        "a1 $a |- ( t = r -> ( t = s -> r = s ) ) $. a2 $a |- ( t + 0 ) = t $.
        ${ min $e |- P $. maj $e |- ( P -> Q ) $. mp $a |- Q $. $}";
    const DEMO_PROOF: &str = "th1 $p |- t = t $= tt tze tpl tt weq tt tt weq tt a2 tt tze tpl
        tt weq tt tze tpl tt weq tt tt weq wim tt a2 tt tze tpl tt tt a1 mp mp $.";

    fn load(proof: &str) -> Result<Database, Rejection> {
        Database::load(
            &[
                (Role::Syntax, DEMO_SYNTAX.as_bytes()),
                (Role::Theory, DEMO_THEORY.as_bytes()),
                (Role::Library, proof.as_bytes()),
            ],
            Limits::default(),
        )
    }

    #[test]
    fn metamath_book_demo0() {
        let db = load(DEMO_PROOF).unwrap();
        let th1 = db.assertion("th1").unwrap();
        assert!(th1.proved);
        assert_eq!(th1.frame.conclusion.join(" "), "|- t = t");
        assert_eq!(
            th1.frame.hypotheses,
            vec![(true, vec!["term".into(), "t".into()])]
        );
        let mp = db.assertion("mp").unwrap();
        assert_eq!(mp.frame.hypotheses.len(), 4);
    }

    #[test]
    fn rejects_bad_proofs_and_roles() {
        let wrong_step = DEMO_PROOF.replace("tt tt a1 mp mp", "tt tt a1 mp");
        assert!(
            load(&wrong_step)
                .unwrap_err()
                .reason
                .contains("entries on the stack")
        );
        let swapped = DEMO_PROOF.replace("tt a2 tt tze tpl tt tt", "tt a2 tt tze tpl tt tze");
        assert!(load(&swapped).is_err());
        let axiom = "bad $a |- t = r $.";
        assert!(
            load(axiom)
                .unwrap_err()
                .reason
                .contains("may not add axioms")
        );
        let incomplete = "th1 $p |- t = t $= ? $.";
        assert!(load(incomplete).unwrap_err().reason.contains("incomplete"));
        let compressed = "th1 $p |- t = t $= ( tze ) AB $.";
        assert!(load(compressed).unwrap_err().reason.contains("compressed"));
        let include = "$[ other.mm $]";
        assert!(load(include).unwrap_err().reason.contains("includes"));
        let unbalanced = "${ th1 $p |- t = t $= ? $.";
        assert!(load(unbalanced).is_err());
        let non_ascii = "th1 $p |- t = t $= tt \u{e9} $.";
        assert!(load(non_ascii).unwrap_err().reason.contains("ASCII"));
    }

    #[test]
    fn hypotheses_stay_in_their_source() {
        let leak = "h $e |- t = r $.";
        assert!(load(leak).unwrap_err().reason.contains("inside"));
        // A `|-` variable would be an assumption hidden in the frame.
        for typed in [
            "$v z $. hz $f |- z $.",
            "${ $v z $. hz $f wff z $. $}",
            "hz $f |- t $.",
        ] {
            assert!(load(typed).is_err(), "{typed}");
        }
        let scoped = "${ h $e |- t = r $. th $p |- t = r $= h $. $}";
        let db = load(scoped).unwrap();
        assert_eq!(
            db.assertion("th").unwrap().frame.statement(),
            "|- t = r => |- t = r"
        );
        assert_eq!(
            db.assertion("mp").unwrap().frame.statement(),
            "|- P & |- ( P -> Q ) => |- Q"
        );
    }

    #[test]
    fn enforces_disjoint_variables() {
        let syntax = "$c wff |- A $. $v x y $. vx $f wff x $. vy $f wff y $. wa $a wff A $.";
        let theory = "${ $d x y $. ax-d $a |- x y $. $}";
        let ok = "${ $d x y $. th $p |- x y $= vx vy ax-d $. $}";
        let bad = "th $p |- x x $= vx vx ax-d $.";
        let missing = "th $p |- x y $= vx vy ax-d $.";
        let run = |library: &str| {
            Database::load(
                &[
                    (Role::Syntax, syntax.as_bytes()),
                    (Role::Theory, theory.as_bytes()),
                    (Role::Library, library.as_bytes()),
                ],
                Limits::default(),
            )
        };
        assert!(run(ok).is_ok());
        assert!(run(bad).unwrap_err().reason.contains("disjoint"));
        assert!(run(missing).unwrap_err().reason.contains("disjoint"));
    }

    #[test]
    fn limits_bound_growth() {
        let limits = Limits {
            expression: 8,
            ..Limits::default()
        };
        let err = Database::load(
            &[
                (Role::Syntax, DEMO_SYNTAX.as_bytes()),
                (Role::Theory, DEMO_THEORY.as_bytes()),
                (Role::Library, DEMO_PROOF.as_bytes()),
            ],
            limits,
        )
        .unwrap_err();
        assert!(err.reason.contains("limit"));
    }
}
