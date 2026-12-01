//! Symbol-table and arity inference (lane c).
//!
//! For a text with its imports, every free name is classified by its uses:
//! `Const` (term position only), `Fn(n)` / `Rel(n)` at head position with `n` arguments, or
//! `FnVariadic` / `RelVariadic` when some use passes a sequence marker (the shallow field is then
//! `List α → α` / `List α → Prop`). A name with both term and head uses is *mixed*: the text is
//! not segregated (`Silmaril.Logic.CommonLogic.Formula.Segregated`), and the shallow emitter
//! reports `Unsupported::MixedKinds`. Module names (`cl-module p`) are unary relations.
//!
//! Details (see also `tools/clif-lean/EMITTERS.md`):
//!
//! * Quoted strings (`'time interval'`) and numerals are names, keyed by their text (CLIF's
//!   built-in datatypes are not modelled).
//! * Bound names are scoped: a quantifier binds its names in its body and in the sorts of the
//!   *later* restricted bindings of the same quantifier; a restricted binding `(x T)` is a use of
//!   `T` at `Rel(1)` (`(forall ((x T)) φ)` is `∀x, T x → φ`).
//! * A bound name used at a head, or a function term used at a head, is not recorded here (the
//!   shallow emitter rejects it, `Unsupported::VariableHead` / `ComplexHead`); the arguments of
//!   such an application are still walked.
//! * Normalization: once a name has a variadic use at a role, every fixed-arity use at that role
//!   goes through lists too, so `Rel(n)` is dropped when `RelVariadic` is present (likewise
//!   `Fn(n)` for `FnVariadic`).
//! * `cl:outdiscourse` names are not uses; `cl-excludes` names are ignored.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::ast::{Arg, Binding, Document, Item, Sentence, Term};

/// One way a name is used.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum Use {
    Const,
    Fn(usize),
    Rel(usize),
    FnVariadic,
    RelVariadic,
}

impl Use {
    /// The suffix of a field name for a name with several uses (`leq_2`, `f_fn2`, `p_list`).
    pub fn suffix(&self) -> String {
        match self {
            Use::Const => "c".into(),
            Use::Fn(n) => format!("fn{n}"),
            Use::Rel(n) => format!("{n}"),
            Use::FnVariadic => "fnlist".into(),
            Use::RelVariadic => "list".into(),
        }
    }

    /// Whether this is a use at a head position (function or relation).
    pub fn is_head(&self) -> bool {
        *self != Use::Const
    }

    /// The role and arity columns of the `symbol` table (`schema.sql`).
    pub fn role_arity(&self) -> (&'static str, Option<usize>) {
        match self {
            Use::Const => ("const", None),
            Use::Fn(n) => ("fn", Some(*n)),
            Use::Rel(n) => ("rel", Some(*n)),
            Use::FnVariadic => ("fn_var", None),
            Use::RelVariadic => ("rel_var", None),
        }
    }
}

/// The uses of every free name of a document, plus whether sequence markers occur.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SymbolTable {
    pub uses: BTreeMap<String, Vec<Use>>,
    pub has_seq_markers: bool,
}

impl SymbolTable {
    /// Names with both `Const` and head uses.
    pub fn mixed(&self) -> Vec<&str> {
        self.uses
            .iter()
            .filter(|(_, us)| us.contains(&Use::Const) && us.iter().any(|u| *u != Use::Const))
            .map(|(n, _)| n.as_str())
            .collect()
    }

    /// Record one use (deduplicated, kept sorted).
    pub fn add(&mut self, name: &str, u: Use) {
        let us = self.uses.entry(name.to_string()).or_default();
        if !us.contains(&u) {
            us.push(u);
            us.sort();
        }
    }

    /// Merge another table (e.g. an import's) into this one, then normalize.
    pub fn merge(&mut self, other: &SymbolTable) {
        for (n, us) in &other.uses {
            for u in us {
                self.add(n, u.clone());
            }
        }
        self.has_seq_markers |= other.has_seq_markers;
        self.normalize();
    }

    /// Drop fixed-arity uses subsumed by a variadic use at the same role.
    pub fn normalize(&mut self) {
        for us in self.uses.values_mut() {
            if us.contains(&Use::RelVariadic) {
                us.retain(|u| !matches!(u, Use::Rel(_)));
            }
            if us.contains(&Use::FnVariadic) {
                us.retain(|u| !matches!(u, Use::Fn(_)));
            }
        }
    }

    /// The use of `name` at a head with `n` arguments, after normalization: variadic when the
    /// application passes a sequence marker or the name has a variadic use at that role.
    pub fn head_use(&self, name: &str, rel: bool, n: usize, variadic: bool) -> Use {
        let has = |u: &Use| self.uses.get(name).is_some_and(|us| us.contains(u));
        let var = variadic
            || has(if rel {
                &Use::RelVariadic
            } else {
                &Use::FnVariadic
            });
        match (rel, var) {
            (true, true) => Use::RelVariadic,
            (true, false) => Use::Rel(n),
            (false, true) => Use::FnVariadic,
            (false, false) => Use::Fn(n),
        }
    }
}

/// The name of a term when it is a name (free or bound), a quoted string or a numeral.
pub fn term_name(t: &Term) -> Option<&str> {
    match t {
        Term::Name(n) | Term::Quoted(n) | Term::Numeral(n) => Some(n),
        Term::App { .. } => None,
    }
}

/// Whether an argument sequence passes a sequence marker.
pub fn has_marker(args: &[Arg]) -> bool {
    args.iter().any(|a| matches!(a, Arg::SeqMarker(_)))
}

struct Walker<'a> {
    table: &'a mut SymbolTable,
    bound: Vec<String>,
}

impl Walker<'_> {
    fn is_bound(&self, n: &str) -> bool {
        self.bound.iter().any(|b| b == n)
    }

    fn args(&mut self, args: &[Arg]) {
        for a in args {
            match a {
                Arg::Term(t) => self.term(t),
                Arg::SeqMarker(_) => self.table.has_seq_markers = true,
            }
        }
    }

    fn head(&mut self, head: &Term, args: &[Arg], rel: bool) {
        self.args(args);
        match term_name(head) {
            None => self.term(head),
            Some(n) if self.is_bound(n) => {}
            Some(n) => {
                let u = match (rel, has_marker(args)) {
                    (true, true) => Use::RelVariadic,
                    (true, false) => Use::Rel(args.len()),
                    (false, true) => Use::FnVariadic,
                    (false, false) => Use::Fn(args.len()),
                };
                self.table.add(n, u);
            }
        }
    }

    fn term(&mut self, t: &Term) {
        match t {
            Term::App { head, args } => self.head(head, args, false),
            t => {
                let n = term_name(t).unwrap_or_default();
                if !self.is_bound(n) {
                    self.table.add(n, Use::Const);
                }
            }
        }
    }

    fn quantifier(&mut self, bindings: &[Binding], body: &Sentence) {
        let depth = self.bound.len();
        for b in bindings {
            match b {
                Binding::Name(n) => self.bound.push(n.clone()),
                Binding::SeqMarker(m) => {
                    self.table.has_seq_markers = true;
                    self.bound.push(m.clone());
                }
                Binding::Restricted { name, sort } => {
                    // `(x T)` is `T x` with `x` bound: a use of `T` at `Rel(1)`.
                    match term_name(sort) {
                        None => self.term(sort),
                        Some(n) if self.is_bound(n) => {}
                        Some(n) => self.table.add(n, Use::Rel(1)),
                    }
                    self.bound.push(name.clone());
                }
            }
        }
        self.sentence(body);
        self.bound.truncate(depth);
    }

    fn sentence(&mut self, s: &Sentence) {
        match s {
            Sentence::Atom { head, args, .. } => self.head(head, args, true),
            Sentence::Eq { lhs, rhs, .. } => {
                self.term(lhs);
                self.term(rhs);
            }
            Sentence::And { conjuncts: xs, .. } | Sentence::Or { disjuncts: xs, .. } => {
                for x in xs {
                    self.sentence(x);
                }
            }
            Sentence::Not { body, .. } | Sentence::Commented { body, .. } => self.sentence(body),
            Sentence::If {
                antecedent: a,
                consequent: b,
                ..
            }
            | Sentence::Iff { lhs: a, rhs: b, .. } => {
                self.sentence(a);
                self.sentence(b);
            }
            Sentence::Forall { bindings, body, .. } | Sentence::Exists { bindings, body, .. } => {
                self.quantifier(bindings, body)
            }
        }
    }

    fn items(&mut self, items: &[Item]) {
        for it in items {
            match it {
                Item::Sentence(s) => self.sentence(s),
                Item::Module { name, items, .. } => {
                    self.table.add(name, Use::Rel(1));
                    self.items(items);
                }
                Item::Text(t) => self.items(&t.items),
                Item::Imports { .. } | Item::Comment { .. } | Item::OutDiscourse { .. } => {}
            }
        }
    }
}

/// Infer the symbol table of one document (its own sentences; imports are merged by the caller).
pub fn infer(doc: &Document) -> SymbolTable {
    let mut table = SymbolTable::default();
    let mut w = Walker {
        table: &mut table,
        bound: Vec::new(),
    };
    for t in &doc.texts {
        w.items(&t.items);
    }
    table.normalize();
    table
}
