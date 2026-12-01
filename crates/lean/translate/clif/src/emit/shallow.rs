//! Shallow emitter (lane c): one Lean `structure` per CLIF module.
//!
//! ```lean
//! /- <licence header> -/
//! module
//! public import Silmaril.Ontology.Colore.Generated.Shallow.Orderings.PartialOrdering   -- one per import
//! @[expose] public section
//! namespace Silmaril.Ontology.Colore.Generated.Shallow.Orderings.LinearOrdering
//! /-- `ontologies/orderings/linear_ordering.clif` -/
//! structure Theory (α : Type) extends
//!     to_orderings_partial_ordering : Silmaril.Ontology.Colore.Generated.Shallow.Orderings.PartialOrdering.Theory α
//!   where
//!   /-- line 14: `(forall (x y) (or (leq x y) (leq y x) (= x y)))` -/
//!   orderings_linear_ordering_ax1 : ∀ x : α, ∀ y : α, (leq x y ∨ leq y x ∨ x = y)
//! end Silmaril.Ontology.Colore.Generated.Shallow.Orderings.LinearOrdering
//! ```
//!
//! * The domain is one type `α`; quantifiers range over all of `α` (so CL models correspond via
//!   `Silmaril.Logic.CommonLogic.ShallowModel.toInterp`/`ofInterp`, with constants in the
//!   universe of discourse).
//! * Symbols become fields from `symbols::infer`: `Rel(n)` → `α → … → Prop`, `Fn(n)` →
//!   `α → … → α`, `Const` → `α`, variadic uses → `List α → Prop` / `List α → α`. Fields already
//!   provided by an imported structure are not repeated: the field of a (name, use) pair is
//!   fixed by the first module of the import closure that introduces it.
//! * Imports become `extends` clauses with named parent projections
//!   (`to_<tag> : <Imported>.Theory α`), so two imports may share fields (diamonds). Imports that
//!   assign different fields to the same (name, use), or the same field to different pairs, are
//!   reported (`Unsupported::Other`).
//! * Axiom fields are `<tag>_ax<n>`, where `<tag>` is `mangle::path_tag` of the source path and
//!   `n` the 1-based index of the sentence in text order (the deep emitter's `ax<n>`): a bare
//!   `ax<n>` would clash with the imported structures' axiom fields.
//! * Modules (`cl-module p`) relativize their body to the field `p : α → Prop`
//!   (`∀ x : α, p x → φ`, `∃ x : α, p x ∧ φ`), as `Formula.relativize` does; an import inside a
//!   module cannot be relativized by `extends` and is reported. `cl:outdiscourse` of a name that
//!   is not a constant holds by construction (symbols are not domain elements) and is recorded in
//!   a comment; of a constant, it is reported.
//! * Generated files import only other generated shallow files (no Mathlib), so building all of
//!   them stays cheap.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::deep::{doc_text, sentence_line, show_sentence};
use super::symbols::{SymbolTable, Use, has_marker, infer, term_name};
use super::{LeanFile, Provenance, Unsupported, header, mangle};
use crate::ast::{Arg, Binding, Document, Item, Sentence, Term};

/// What a shallow module exports to its importers.
#[derive(Clone, Debug, Default)]
pub struct Interface {
    /// Source path.
    pub path: String,
    /// Lean module name.
    pub module: String,
    /// Field of every (CL name, use) pair of the import closure.
    pub fields: BTreeMap<(String, Use), String>,
    /// Axiom fields of the import closure (for collision checks).
    pub axioms: BTreeSet<String>,
    /// Parent-projection names of the import closure.
    pub parents: BTreeSet<String>,
    /// Paths of every structure this one extends, transitively.
    pub ancestors: BTreeSet<String>,
    /// The axioms of the import closure, for inlining under a `cl-module`.
    pub closure: Rc<Vec<Rc<ClosureAxiom>>>,
}

/// The Lean type of a field.
pub fn field_type(u: &Use) -> String {
    match u {
        Use::Const => "α".into(),
        Use::Fn(n) => format!("{}α", "α → ".repeat(*n)),
        Use::Rel(n) => format!("{}Prop", "α → ".repeat(*n)),
        Use::FnVariadic => "List α → α".into(),
        Use::RelVariadic => "List α → Prop".into(),
    }
}

fn describe(u: &Use) -> String {
    match u {
        Use::Const => "constant".into(),
        Use::Fn(n) => format!("function, arity {n}"),
        Use::Rel(n) => format!("relation, arity {n}"),
        Use::FnVariadic => "function on sequences".into(),
        Use::RelVariadic => "relation on sequences".into(),
    }
}

/// Identifiers that generated fields and variables must avoid.
fn reserved(s: &str) -> bool {
    let bare = s.trim_start_matches('«').trim_end_matches('»');
    matches!(
        bare,
        "α" | "mk"
            | "rec"
            | "recOn"
            | "casesOn"
            | "noConfusion"
            | "noConfusionType"
            | "ext"
            | "ext_iff"
            | "Theory"
            | "List"
            | "Prop"
            | "True"
            | "False"
    ) || bare.starts_with("to_")
}

struct Ctx<'a> {
    fields: &'a BTreeMap<(String, Use), String>,
    /// Field idents of other CL names, which a bound variable must not shadow.
    idents: &'a BTreeMap<String, String>,
    table: &'a SymbolTable,
}

#[derive(Clone, Default)]
struct Scope {
    /// (CL name, Lean name), innermost last.
    vars: Vec<(String, String)>,
    markers: Vec<(String, String)>,
    /// Module guards (field idents), outermost first.
    guards: Vec<String>,
}

impl Scope {
    fn var(&self, n: &str) -> Option<&str> {
        self.vars
            .iter()
            .rev()
            .find(|(c, _)| c == n)
            .map(|(_, l)| l.as_str())
    }
    fn marker(&self, n: &str) -> Option<&str> {
        self.markers
            .iter()
            .rev()
            .find(|(c, _)| c == n)
            .map(|(_, l)| l.as_str())
    }
}

impl Ctx<'_> {
    fn field(&self, name: &str, u: Use) -> Result<String, Unsupported> {
        self.fields
            .get(&(name.to_string(), u.clone()))
            .cloned()
            .ok_or_else(|| Unsupported::Other(format!("no field for `{name}` at {u:?}")))
    }

    /// A Lean name for a bound CL name, avoiding fields of *other* CL names.
    fn fresh(&self, cl: &str, base: String, sc: &Scope) -> String {
        let clash = |s: &str| {
            reserved(s)
                || self.idents.get(s).is_some_and(|owner| owner != cl)
                || sc.vars.iter().any(|(c, l)| l == s && c != cl)
                || sc.markers.iter().any(|(c, l)| l == s && c != cl)
        };
        let mut name = base;
        while clash(&name) {
            name = match name.strip_suffix('»') {
                Some(n) => format!("{n}'»"),
                None => format!("{name}'"),
            };
        }
        name
    }

    fn term(&self, t: &Term, sc: &Scope) -> Result<String, Unsupported> {
        match t {
            Term::App { head, args } => self.app(head, args, false, sc).map(|s| format!("({s})")),
            t => {
                let n = term_name(t).unwrap_or_default();
                match sc.var(n) {
                    Some(v) => Ok(v.to_string()),
                    None => self.field(n, Use::Const),
                }
            }
        }
    }

    /// `head args` without outer parentheses.
    fn app(&self, head: &Term, args: &[Arg], rel: bool, sc: &Scope) -> Result<String, Unsupported> {
        let n = match head {
            Term::App { .. } => return Err(Unsupported::ComplexHead),
            t => term_name(t).unwrap_or_default(),
        };
        if sc.var(n).is_some() || sc.marker(n).is_some() {
            return Err(Unsupported::VariableHead {
                name: n.to_string(),
            });
        }
        let u = self.table.head_use(n, rel, args.len(), has_marker(args));
        let f = self.field(n, u.clone())?;
        if matches!(u, Use::RelVariadic | Use::FnVariadic) {
            let mut parts = Vec::new();
            let mut run = Vec::new();
            for a in args {
                match a {
                    Arg::Term(t) => run.push(self.term(t, sc)?),
                    Arg::SeqMarker(m) => {
                        let Some(v) = sc.marker(m) else {
                            return Err(Unsupported::SequenceMarker { marker: m.clone() });
                        };
                        if !run.is_empty() {
                            parts.push(format!("[{}]", run.join(", ")));
                            run.clear();
                        }
                        parts.push(v.to_string());
                    }
                }
            }
            if !run.is_empty() || parts.is_empty() {
                parts.push(format!("[{}]", run.join(", ")));
            }
            Ok(format!("{f} ({})", parts.join(" ++ ")))
        } else {
            let mut out = f;
            for a in args {
                match a {
                    Arg::Term(t) => {
                        out.push(' ');
                        out.push_str(&self.term(t, sc)?);
                    }
                    Arg::SeqMarker(m) => {
                        return Err(Unsupported::SequenceMarker { marker: m.clone() });
                    }
                }
            }
            Ok(out)
        }
    }

    fn fold(
        &self,
        op: &str,
        unit: &str,
        xs: &[Sentence],
        sc: &Scope,
    ) -> Result<String, Unsupported> {
        match xs {
            [] => Ok(unit.into()),
            [x] => self.sentence(x, sc),
            xs => {
                let parts: Result<Vec<String>, _> =
                    xs.iter().map(|x| self.sentence(x, sc)).collect();
                Ok(format!("({})", parts?.join(&format!(" {op} "))))
            }
        }
    }

    fn quantified(
        &self,
        universal: bool,
        bs: &[Binding],
        body: &Sentence,
        sc: &Scope,
    ) -> Result<String, Unsupported> {
        let Some((b, rest)) = bs.split_first() else {
            return self.sentence(body, sc);
        };
        let (q, conn) = if universal {
            ("∀", "→")
        } else {
            ("∃", "∧")
        };
        let mut inner = sc.clone();
        match b {
            Binding::Name(n) | Binding::Restricted { name: n, .. } => {
                let sort = match b {
                    Binding::Restricted { sort, .. } => {
                        // The sort is read outside the binder.
                        let s = match sort {
                            Term::App { .. } => return Err(Unsupported::ComplexHead),
                            t => term_name(t).unwrap_or_default(),
                        };
                        if sc.var(s).is_some() {
                            return Err(Unsupported::VariableHead {
                                name: s.to_string(),
                            });
                        }
                        Some(self.field(s, Use::Rel(1))?)
                    }
                    _ => None,
                };
                let v = self.fresh(n, mangle::ident(n), sc);
                inner.vars.push((n.clone(), v.clone()));
                let mut guards: Vec<String> =
                    sc.guards.iter().map(|g| format!("{g} {v}")).collect();
                // An unused binder (no guard, no occurrence) is named `_x`, for the linter.
                let v = if sc.guards.is_empty() && sort.is_none() && !free_in(n, rest, body) {
                    underscore(&v)
                } else {
                    v
                };
                if let Some(s) = sort {
                    guards.push(format!("{s} {v}"));
                }
                let body = self.quantified(universal, rest, body, &inner)?;
                let mut out = body;
                for g in guards.iter().rev() {
                    out = format!("({g} {conn} {out})");
                }
                Ok(format!("({q} {v} : α, {out})"))
            }
            Binding::SeqMarker(m) => {
                let base = m.trim_start_matches("...");
                let base = if base.is_empty() {
                    "seq".to_string()
                } else {
                    format!("seq_{base}")
                };
                let v = self.fresh(m, mangle::ident(&base), sc);
                inner.markers.push((m.clone(), v.clone()));
                let v = if free_in(m, rest, body) {
                    v
                } else {
                    underscore(&v)
                };
                let body = self.quantified(universal, rest, body, &inner)?;
                Ok(format!("({q} {v} : List α, {body})"))
            }
        }
    }

    fn sentence(&self, s: &Sentence, sc: &Scope) -> Result<String, Unsupported> {
        match s {
            Sentence::Atom { head, args, .. } => self.app(head, args, true, sc),
            Sentence::Eq { lhs, rhs, .. } => Ok(format!(
                "({} = {})",
                self.term(lhs, sc)?,
                self.term(rhs, sc)?
            )),
            Sentence::And { conjuncts, .. } => self.fold("∧", "True", conjuncts, sc),
            Sentence::Or { disjuncts, .. } => self.fold("∨", "False", disjuncts, sc),
            Sentence::Not { body, .. } => Ok(format!("(¬ {})", wrap(self.sentence(body, sc)?))),
            Sentence::If {
                antecedent,
                consequent,
                ..
            } => Ok(format!(
                "({} → {})",
                wrap(self.sentence(antecedent, sc)?),
                wrap(self.sentence(consequent, sc)?)
            )),
            Sentence::Iff { lhs, rhs, .. } => Ok(format!(
                "({} ↔ {})",
                wrap(self.sentence(lhs, sc)?),
                wrap(self.sentence(rhs, sc)?)
            )),
            Sentence::Forall { bindings, body, .. } => self.quantified(true, bindings, body, sc),
            Sentence::Exists { bindings, body, .. } => self.quantified(false, bindings, body, sc),
            Sentence::Commented { body, .. } => self.sentence(body, sc),
        }
    }
}

/// The Lean name `_x` for an unused binder `x` (`«a b»` → `«_a b»`).
fn underscore(v: &str) -> String {
    match v.strip_prefix('«') {
        Some(inner) => format!("«_{inner}"),
        None => format!("_{v}"),
    }
}

/// Whether the CL name (or sequence marker) `n` occurs free in the later bindings' sorts or in
/// the body of a quantifier.
pub fn free_in(n: &str, rest: &[Binding], body: &Sentence) -> bool {
    fn term(n: &str, t: &Term) -> bool {
        match t {
            Term::App { head, args } => term(n, head) || args_(n, args),
            t => term_name(t) == Some(n),
        }
    }
    fn args_(n: &str, a: &[Arg]) -> bool {
        a.iter().any(|a| match a {
            Arg::Term(t) => term(n, t),
            Arg::SeqMarker(m) => m == n,
        })
    }
    fn sentence(n: &str, s: &Sentence) -> bool {
        match s {
            Sentence::Atom { head, args, .. } => term(n, head) || args_(n, args),
            Sentence::Eq { lhs, rhs, .. } => term(n, lhs) || term(n, rhs),
            Sentence::And { conjuncts: xs, .. } | Sentence::Or { disjuncts: xs, .. } => {
                xs.iter().any(|x| sentence(n, x))
            }
            Sentence::Not { body, .. } | Sentence::Commented { body, .. } => sentence(n, body),
            Sentence::If {
                antecedent: a,
                consequent: b,
                ..
            }
            | Sentence::Iff { lhs: a, rhs: b, .. } => sentence(n, a) || sentence(n, b),
            Sentence::Forall { bindings, body, .. } | Sentence::Exists { bindings, body, .. } => {
                free_in(n, bindings, body)
            }
        }
    }
    for b in rest {
        match b {
            Binding::Name(m) | Binding::SeqMarker(m) if m == n => return false,
            Binding::Restricted { name, sort } => {
                if term(n, sort) {
                    return true;
                }
                if name == n {
                    return false;
                }
            }
            _ => {}
        }
    }
    sentence(n, body)
}

/// Parenthesize an application so it can sit under a connective.
fn wrap(s: String) -> String {
    if s.starts_with('(') && balanced_outer(&s) {
        s
    } else {
        format!("({s})")
    }
}

/// Whether the outer parentheses of `s` enclose all of it.
fn balanced_outer(s: &str) -> bool {
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 && i + 1 != s.len() {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// One axiom of an import closure, kept for inlining under a `cl-module`.
#[derive(Clone, Debug)]
pub struct ClosureAxiom {
    /// Enclosing module names (CL names), outermost first.
    pub guards: Vec<String>,
    pub sentence: Sentence,
    /// Its field in the structure that introduced it.
    pub field: String,
}

/// One axiom field of the structure being emitted, in order.
struct Axiom {
    name: String,
    line: u32,
    clif: String,
    comment: Option<String>,
    lean: String,
}

/// A member of the group being emitted (one file, or an import cycle).
pub struct Member<'a> {
    pub doc: &'a Document,
    pub provenance: &'a Provenance,
}

struct Collector<'a, 'b> {
    ctx: &'b Ctx<'a>,
    tag: String,
    /// Own sentence counter of the current member (deep `ax<n>` numbering).
    n: usize,
    /// Module-internal import counter of the current member.
    inl: usize,
    pending: Option<String>,
    out: Vec<Axiom>,
    closure: Vec<Rc<ClosureAxiom>>,
    notes: Vec<String>,
    /// Interfaces of module-internal imports, in occurrence order.
    inlined: &'b [Option<&'a Interface>],
    inl_seen: usize,
}

impl Collector<'_, '_> {
    fn guard_fields(&self, guards: &[String]) -> Result<Vec<String>, Unsupported> {
        guards
            .iter()
            .map(|g| self.ctx.field(g, Use::Rel(1)))
            .collect()
    }

    fn items(&mut self, its: &[Item], guards: &[String]) -> Result<(), Unsupported> {
        for it in its {
            match it {
                Item::Sentence(s) => {
                    self.n += 1;
                    let name = format!("{}_ax{}", self.tag, self.n);
                    let sc = Scope {
                        guards: self.guard_fields(guards)?,
                        ..Scope::default()
                    };
                    let lean = self.ctx.sentence(s, &sc)?;
                    let comment = match s {
                        Sentence::Commented { comment, .. } => Some(comment.clone()),
                        _ => self.pending.take(),
                    };
                    self.pending = None;
                    self.closure.push(Rc::new(ClosureAxiom {
                        guards: guards.to_vec(),
                        sentence: s.clone(),
                        field: name.clone(),
                    }));
                    self.out.push(Axiom {
                        name,
                        line: sentence_line(s),
                        clif: show_sentence(s),
                        comment,
                        lean,
                    });
                }
                Item::Comment { text, .. } => self.pending = Some(text.clone()),
                Item::Imports { iri, .. } => {
                    if guards.is_empty() {
                        continue; // a top-level import: an `extends` clause
                    }
                    let k = self.inl_seen;
                    self.inl_seen += 1;
                    self.inl += 1;
                    let Some(Some(imp)) = self.inlined.get(k) else {
                        return Err(Unsupported::Other(format!(
                            "cl-imports {iri} inside cl-module points into an import cycle"
                        )));
                    };
                    for a in imp.closure.iter() {
                        let mut gs = guards.to_vec();
                        gs.extend(a.guards.iter().cloned());
                        let name = format!("{}_in{}_{}", self.tag, self.inl, a.field);
                        let sc = Scope {
                            guards: self.guard_fields(&gs)?,
                            ..Scope::default()
                        };
                        let lean = self.ctx.sentence(&a.sentence, &sc)?;
                        self.closure.push(Rc::new(ClosureAxiom {
                            guards: gs,
                            sentence: a.sentence.clone(),
                            field: name.clone(),
                        }));
                        self.out.push(Axiom {
                            name,
                            line: sentence_line(&a.sentence),
                            clif: show_sentence(&a.sentence),
                            comment: Some(format!(
                                "from `{}` ({}), imported inside `cl-module {}`",
                                iri,
                                a.field,
                                guards.join(" ")
                            )),
                            lean,
                        });
                    }
                }
                Item::Module { name, items, .. } => {
                    let mut gs = guards.to_vec();
                    gs.push(name.clone());
                    self.items(items, &gs)?;
                }
                Item::OutDiscourse { names, .. } => {
                    for n in names {
                        if self.ctx.fields.contains_key(&(n.clone(), Use::Const)) {
                            return Err(Unsupported::Other(format!(
                                "cl:outdiscourse of the constant `{n}`"
                            )));
                        }
                        let n = doc_text(n, 200);
                        self.notes.push(format!(
                            "`(cl:outdiscourse {n})` holds by construction: `{n}` is not a constant."
                        ));
                    }
                }
                Item::Text(t) => self.items(&t.items, guards)?,
            }
        }
        Ok(())
    }
}

/// The imports of a document's items: `(iri, inside a module)`, in order.
fn imports_in(its: &[Item], in_module: bool, out: &mut Vec<(String, bool)>) {
    for it in its {
        match it {
            Item::Imports { iri, .. } => out.push((iri.clone(), in_module)),
            Item::Module { items, .. } => imports_in(items, true, out),
            Item::Text(t) => imports_in(&t.items, in_module, out),
            _ => {}
        }
    }
}

/// The imports of a document: `(iri, inside a module)`, in order.
pub fn doc_imports(doc: &Document) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for t in &doc.texts {
        imports_in(&t.items, false, &mut out);
    }
    out
}

/// Emit the shallow Lean module of `group[0]`. The group is one file, or all the files of an
/// import cycle (then every member's structure holds the axioms of all of them). `imports` maps
/// the paths of the group's imports outside the group to their interfaces; `resolve` maps an
/// import IRI to a path.
pub fn emit(
    group: &[Member<'_>],
    imports: &BTreeMap<String, Interface>,
    resolve: &dyn Fn(&str) -> Option<String>,
    module: &str,
) -> Result<(LeanFile, Interface), Unsupported> {
    let primary = group
        .first()
        .ok_or_else(|| Unsupported::Other("empty group".into()))?;
    let doc = primary.doc;
    let module = module.to_string();
    let in_group = |p: &str| group.iter().any(|m| m.doc.path == p);

    // Top-level imports outside the group become `extends` clauses; module-internal ones are
    // inlined, per member, in occurrence order.
    let mut parents_v: Vec<&Interface> = Vec::new();
    let mut inlined: Vec<Vec<Option<&Interface>>> = Vec::new();
    for m in group {
        let mut inl = Vec::new();
        for (iri, in_module) in doc_imports(m.doc) {
            let path =
                resolve(&iri).ok_or_else(|| Unsupported::UnresolvedImport { iri: iri.clone() })?;
            if in_group(&path) {
                if in_module {
                    inl.push(None);
                }
                continue;
            }
            let imp = imports
                .get(&path)
                .ok_or_else(|| Unsupported::Other(format!("import {path} has no interface")))?;
            if in_module {
                inl.push(Some(imp));
            } else if !parents_v.iter().any(|p| p.path == imp.path) {
                parents_v.push(imp);
            }
        }
        inlined.push(inl);
    }
    // Transitive reduction: a parent that another parent already extends adds nothing but
    // elaboration work (and Lean's structure elaboration is slow on wide diamonds).
    let mut ancestors: BTreeSet<String> = BTreeSet::new();
    for p in &parents_v {
        ancestors.extend(p.ancestors.iter().cloned());
        ancestors.insert(p.path.clone());
    }
    let all_parents = parents_v.clone();
    parents_v.retain(|p| !all_parents.iter().any(|q| q.ancestors.contains(&p.path)));

    // Inherited fields, checked for clashes.
    let mut fields: BTreeMap<(String, Use), String> = BTreeMap::new();
    let mut idents: BTreeMap<String, String> = BTreeMap::new();
    let mut keys: BTreeMap<String, (String, Use)> = BTreeMap::new();
    let mut axioms: BTreeSet<String> = BTreeSet::new();
    let mut parents: BTreeSet<String> = BTreeSet::new();
    let mut closure: Vec<Rc<ClosureAxiom>> = Vec::new();
    for imp in &parents_v {
        for (k, f) in &imp.fields {
            if let Some(g) = fields.get(k)
                && g != f
            {
                return Err(Unsupported::Other(format!(
                    "imports give `{}` ({:?}) two fields, `{g}` and `{f}`",
                    k.0, k.1
                )));
            }
            if let Some(owner) = idents.get(f)
                && owner != &k.0
            {
                return Err(Unsupported::Other(format!(
                    "imports share the field name `{f}`"
                )));
            }
            if let Some(k2) = keys.get(f)
                && k2 != k
            {
                return Err(Unsupported::Other(format!(
                    "imports give the field `{f}` two types ({:?} and {:?} of `{}`)",
                    k2.1, k.1, k.0
                )));
            }
            fields.insert(k.clone(), f.clone());
            idents.insert(f.clone(), k.0.clone());
            keys.insert(f.clone(), k.clone());
        }
        for a in imp.closure.iter() {
            if axioms.insert(a.field.clone()) {
                closure.push(a.clone());
            }
        }
        parents.extend(imp.parents.iter().cloned());
        parents.insert(format!("to_{}", mangle::path_tag(&imp.path)));
    }

    // The group's own uses, including the inlined axioms (wrapped in their modules).
    let mut own = SymbolTable::default();
    for (m, inl) in group.iter().zip(&inlined) {
        own.merge(&infer(m.doc));
        let mut synthetic = Vec::new();
        for imp in inl.iter().flatten() {
            for a in imp.closure.iter() {
                let mut item = Item::Sentence(a.sentence.clone());
                for g in a.guards.iter().rev() {
                    item = Item::Module {
                        keyword: crate::ast::ModuleKeyword::ClModule,
                        name: g.clone(),
                        excludes: vec![],
                        items: vec![item],
                        span: Default::default(),
                    };
                }
                synthetic.push(item);
            }
        }
        let text = crate::ast::Text {
            name: None,
            items: synthetic,
            span: Default::default(),
        };
        let syn = Document {
            path: String::new(),
            sha256: String::new(),
            header: None,
            texts: vec![text],
            diagnostics: vec![],
        };
        own.merge(&infer(&syn));
    }
    let mut closure_t = own.clone();
    for (n, u) in fields.keys() {
        closure_t.add(n, u.clone());
    }
    let table = closure_t.clone();
    closure_t.normalize();
    if let Some(n) = closure_t.mixed().first() {
        return Err(Unsupported::MixedKinds {
            name: n.to_string(),
        });
    }
    for (n, us) in &table.uses {
        let fixed_rel = us.iter().any(|u| matches!(u, Use::Rel(_)));
        let fixed_fn = us.iter().any(|u| matches!(u, Use::Fn(_)));
        if (us.contains(&Use::RelVariadic) && fixed_rel)
            || (us.contains(&Use::FnVariadic) && fixed_fn)
        {
            return Err(Unsupported::SequenceMarker {
                marker: format!(
                    "`{n}` is used both on sequences and at a fixed arity across imports"
                ),
            });
        }
    }

    // New fields, in name order.
    let mut new_fields: Vec<(String, Use, String)> = Vec::new();
    for (n, us) in &own.uses {
        let total = closure_t.uses.get(n).map_or(0, Vec::len);
        for u in us {
            if fields.contains_key(&(n.clone(), u.clone())) {
                continue;
            }
            let raw = if total == 1 {
                n.clone()
            } else {
                format!("{n}_{}", u.suffix())
            };
            let mut f = mangle::ident(&raw);
            let mut k = 1;
            while reserved(&f)
                || idents.contains_key(&f)
                || axioms.contains(&f)
                || parents.contains(&f)
            {
                k += 1;
                f = mangle::ident(&format!("{raw}_{k}"));
            }
            fields.insert((n.clone(), u.clone()), f.clone());
            idents.insert(f.clone(), n.clone());
            new_fields.push((n.clone(), u.clone(), f));
        }
    }

    let ctx = Ctx {
        fields: &fields,
        idents: &idents,
        table: &closure_t,
    };
    let mut axs = Vec::new();
    let mut notes = Vec::new();
    for (m, inl) in group.iter().zip(&inlined) {
        let mut c = Collector {
            ctx: &ctx,
            tag: mangle::path_tag(&m.doc.path),
            n: 0,
            inl: 0,
            pending: None,
            out: Vec::new(),
            closure: Vec::new(),
            notes: Vec::new(),
            inlined: inl,
            inl_seen: 0,
        };
        for t in &m.doc.texts {
            c.items(&t.items, &[])?;
        }
        axs.extend(c.out);
        notes.extend(c.notes);
        for a in c.closure {
            closure.push(a);
        }
    }
    for a in &axs {
        if !axioms.insert(a.name.clone()) || idents.contains_key(&a.name) {
            return Err(Unsupported::Other(format!(
                "axiom field `{}` clashes",
                a.name
            )));
        }
    }

    // Render.
    let mut out = header::header(primary.provenance);
    out.push_str("module\n\n");
    for imp in &parents_v {
        out.push_str(&format!("public import {}\n", imp.module));
    }
    if !parents_v.is_empty() {
        out.push('\n');
    }
    out.push_str("@[expose] public section\n\n");
    out.push_str(&format!(
        "/-!\n# COLORE `{}` (shallow embedding)\n\nThe Common Logic module `{}` as a structure \
         over a domain `α`: one field per symbol, one `Prop` field per axiom. Generated by \
         `tools/clif-lean` (shallow emitter); see `tools/clif-lean/EMITTERS.md`.\n",
        doc.path, doc.path
    ));
    out.push_str(&header::docstring_caveat(primary.provenance));
    if group.len() > 1 {
        out.push_str(
            "\nThis file is in an import cycle; its theory is that of the whole cycle, so this \
             structure also holds the axioms of (and is derived from, under the same licence):\n\n",
        );
        for m in &group[1..] {
            let p = m.provenance;
            out.push_str(&format!("* `{}` (sha256 `{}`)", p.path, p.sha256));
            if !p.attribution.contributors.is_empty() {
                let cs: Vec<String> = p
                    .attribution
                    .contributors
                    .iter()
                    .map(|c| doc_text(c, 100))
                    .collect();
                out.push_str(&format!(", contributors: {}", cs.join("; ")));
            }
            if !p.dropped.is_empty() {
                let ls: Vec<String> = p.dropped.iter().map(|d| d.line.to_string()).collect();
                out.push_str(&format!(
                    "; partial: {} malformed item(s) dropped by the parser (lines {})",
                    p.dropped.len(),
                    ls.join(", ")
                ));
            }
            out.push('\n');
        }
    }
    for n in &notes {
        out.push_str(&format!("\n{n}\n"));
    }
    out.push_str("-/\n\n");
    out.push_str(&format!("namespace {module}\n\n"));
    if parents_v.len() >= 3 {
        // Merging many overlapping parents is slow in Lean's structure elaboration.
        out.push_str("set_option maxHeartbeats 1000000 in\n");
    }
    out.push_str(&format!("/-- The theory of `{}`. -/\n", doc.path));
    out.push_str("structure Theory (α : Type)");
    if !parents_v.is_empty() {
        out.push_str(" extends");
        let ps: Vec<String> = parents_v
            .iter()
            .map(|i| {
                format!(
                    "\n    to_{} : {}.Theory α",
                    mangle::path_tag(&i.path),
                    i.module
                )
            })
            .collect();
        out.push_str(&ps.join(","));
    }
    if new_fields.is_empty() && axs.is_empty() {
        out.push('\n');
    } else {
        out.push_str(if parents_v.is_empty() {
            " where\n"
        } else {
            "\n  where\n"
        });
    }
    for (n, u, f) in &new_fields {
        out.push_str(&format!(
            "  /-- `{}`: {}. -/\n  {f} : {}\n",
            doc_text(n, 200),
            describe(u),
            field_type(u)
        ));
    }
    for a in &axs {
        let mut d = format!("line {}: `{}`", a.line, doc_text(&a.clif, 400));
        if let Some(c) = &a.comment {
            d = format!("{} — {d}", doc_text(c, 200));
        }
        out.push_str(&format!("  /-- {d} -/\n  {} : {}\n", a.name, a.lean));
    }
    out.push_str(&format!("\nend {module}\n"));

    let iface = Interface {
        path: doc.path.clone(),
        module: module.clone(),
        fields,
        axioms,
        parents,
        ancestors,
        closure: Rc::new(closure),
    };
    Ok((
        LeanFile {
            path: mangle::module_path(&module),
            module,
            contents: out,
        },
        iface,
    ))
}

/// Resolve an import IRI against the known paths: `iri::iri_to_path`, then (for COLORE's
/// sloppy imports) with `.clif` appended, then a unique case-insensitive match (COLORE imports
/// `gwml2/module1.clif`, the file is `gwml2/Module1.clif`). Recorded in `EMITTERS.md`.
pub fn resolve_iri(iri: &str, known: &BTreeSet<String>) -> Option<String> {
    let p = crate::iri::iri_to_path(iri.trim())?;
    let cands = [p.clone(), format!("{p}.clif")];
    if let Some(c) = cands.iter().find(|c| known.contains(*c)) {
        return Some(c.clone());
    }
    for c in &cands {
        let lc = c.to_lowercase();
        let mut hits = known.iter().filter(|k| k.to_lowercase() == lc);
        if let (Some(h), None) = (hits.next(), hits.next()) {
            return Some(h.clone());
        }
    }
    None
}

/// One module's outcome in a batch emission.
#[derive(Debug)]
pub struct Outcome {
    pub path: String,
    pub module: Option<String>,
    pub result: Result<LeanFile, Unsupported>,
}

/// A short reason for an unsupported module, for the `emission` table.
pub fn reason(u: &Unsupported) -> String {
    match u {
        Unsupported::VariableHead { name } => format!("variable at a head: `{name}`"),
        Unsupported::ComplexHead => "function term at a head".into(),
        Unsupported::MixedKinds { name } => format!("name used as term and at a head: `{name}`"),
        Unsupported::SequenceMarker { marker } => format!("sequence marker: {marker}"),
        Unsupported::UnresolvedImport { iri } => format!("unresolved import {iri}"),
        Unsupported::Other(s) => s.clone(),
    }
}

/// The import graph of a set of documents: resolved edges only (unresolved imports are
/// reported by the emitters).
pub fn import_graph(
    docs: &BTreeMap<String, (Document, Provenance)>,
) -> BTreeMap<String, Vec<String>> {
    let known: BTreeSet<String> = docs.keys().cloned().collect();
    docs.iter()
        .map(|(p, (d, _))| {
            let mut es: Vec<String> = d
                .imports()
                .into_iter()
                .filter_map(|i| resolve_iri(i, &known))
                .filter(|q| q != p)
                .collect();
            es.dedup();
            (p.clone(), es)
        })
        .collect()
}

/// Strongly connected components of a graph, dependencies first (Tarjan).
pub fn sccs(graph: &BTreeMap<String, Vec<String>>) -> Vec<Vec<String>> {
    struct St<'a> {
        g: &'a BTreeMap<String, Vec<String>>,
        index: BTreeMap<&'a str, usize>,
        low: BTreeMap<&'a str, usize>,
        on: BTreeSet<&'a str>,
        stack: Vec<&'a str>,
        next: usize,
        out: Vec<Vec<String>>,
    }
    fn go<'a>(v: &'a str, st: &mut St<'a>) {
        st.index.insert(v, st.next);
        st.low.insert(v, st.next);
        st.next += 1;
        st.stack.push(v);
        st.on.insert(v);
        let g = st.g;
        for w in g.get(v).map(Vec::as_slice).unwrap_or_default() {
            let w = w.as_str();
            if !st.index.contains_key(w) {
                go(w, st);
                let lw = st.low[w];
                let lv = st.low.get_mut(v).expect("visited");
                *lv = (*lv).min(lw);
            } else if st.on.contains(w) {
                let iw = st.index[w];
                let lv = st.low.get_mut(v).expect("visited");
                *lv = (*lv).min(iw);
            }
        }
        if st.low[v] == st.index[v] {
            let mut comp = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on.remove(w);
                comp.push(w.to_string());
                if w == v {
                    break;
                }
            }
            comp.sort();
            st.out.push(comp);
        }
    }
    let mut st = St {
        g: graph,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        on: BTreeSet::new(),
        stack: Vec::new(),
        next: 0,
        out: Vec::new(),
    };
    for v in graph.keys() {
        if !st.index.contains_key(v.as_str()) {
            go(v, &mut st);
        }
    }
    st.out
}

/// The paths reachable from the selected ones (inclusive).
pub fn closure_of(
    graph: &BTreeMap<String, Vec<String>>,
    selected: &dyn Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<&String> = graph.keys().filter(|p| selected(p)).collect();
    while let Some(p) = todo.pop() {
        if seen.insert(p.clone()) {
            todo.extend(graph.get(p).into_iter().flatten());
        }
    }
    seen
}

/// Emit every selected document and its import closure, imports first. Import cycles are
/// emitted as groups (`emit`); module names come from `mangle::module_names`.
pub fn emit_all(
    docs: &BTreeMap<String, (Document, Provenance)>,
    selected: &dyn Fn(&str) -> bool,
) -> Vec<Outcome> {
    emit_all_with_interfaces(docs, selected).0
}

/// `emit_all`, also returning the interface of every emitted module (by path), for the
/// correspondence emitter.
pub fn emit_all_with_interfaces(
    docs: &BTreeMap<String, (Document, Provenance)>,
    selected: &dyn Fn(&str) -> bool,
) -> (Vec<Outcome>, BTreeMap<String, Interface>) {
    let known: BTreeSet<String> = docs.keys().cloned().collect();
    let names = mangle::module_names(docs.keys(), "Shallow");
    let graph = import_graph(docs);
    let wanted = closure_of(&graph, selected);
    let resolve = |i: &str| resolve_iri(i, &known);
    let mut done: BTreeMap<String, Result<Interface, Unsupported>> = BTreeMap::new();
    let mut outcomes = Vec::new();
    for comp in sccs(&graph) {
        if !comp.iter().any(|p| wanted.contains(p)) {
            continue;
        }
        // External imports of the component.
        let mut ext: BTreeMap<String, Interface> = BTreeMap::new();
        let mut failed = None;
        for p in &comp {
            for q in &graph[p] {
                if comp.contains(q) || ext.contains_key(q) {
                    continue;
                }
                match done.get(q) {
                    Some(Ok(i)) => {
                        ext.insert(q.clone(), i.clone());
                    }
                    Some(Err(e)) => {
                        failed.get_or_insert_with(|| {
                            Unsupported::Other(format!("import {q} unsupported ({})", reason(e)))
                        });
                    }
                    None => {
                        failed.get_or_insert_with(|| {
                            Unsupported::Other(format!("import {q} not emitted"))
                        });
                    }
                }
            }
        }
        for p in &comp {
            let r = if let Some(e) = &failed {
                Err(e.clone())
            } else if !names.contains_key(p) {
                Err(Unsupported::Other(format!("no module name for {p}")))
            } else {
                let mut group = vec![Member {
                    doc: &docs[p].0,
                    provenance: &docs[p].1,
                }];
                for q in comp.iter().filter(|q| *q != p) {
                    group.push(Member {
                        doc: &docs[q].0,
                        provenance: &docs[q].1,
                    });
                }
                emit(&group, &ext, &resolve, &names[p])
            };
            let (iface, file) = match r {
                Ok((f, i)) => (Ok(i), Ok(f)),
                Err(e) => (Err(e.clone()), Err(e)),
            };
            done.insert(p.clone(), iface);
            outcomes.push(Outcome {
                path: p.clone(),
                module: names.get(p).cloned(),
                result: file,
            });
        }
    }
    let interfaces = done
        .into_iter()
        .filter_map(|(p, r)| r.ok().map(|i| (p, i)))
        .collect();
    (outcomes, interfaces)
}

/// Per-module build results from a `plean.sh` log (a `lake build` of a list of modules).
///
/// The log's first line names the requested modules (`[prodigy slot n] building in … @ … : M₁
/// M₂ …`); `error: <path>.lean:l:c: message` lines and `✖ … Building M` lines mark failures
/// (the first error is kept as the reason). A requested module that did not fail itself builds
/// unless one of its transitive imports (`imports_of`) failed, in which case it fails with
/// "import M failed". Modules reported as built (`✔`/`⚠ … Built M`) build.
pub fn build_status(
    log: &str,
    imports_of: &dyn Fn(&str) -> Vec<String>,
) -> Vec<(String, Result<(), String>)> {
    let mut requested: BTreeSet<String> = BTreeSet::new();
    if let Some(first) = log.lines().next()
        && first.contains("building in")
        && let Some((_, mods)) = first.rsplit_once(": ")
    {
        requested.extend(
            mods.split_whitespace()
                // Module targets may be spelt `+M:olean`.
                .map(|m| m.trim_start_matches('+'))
                .map(|m| m.split_once(':').map_or(m, |(a, _)| a))
                .filter(|m| m.starts_with("Silmaril."))
                .map(str::to_string),
        );
    }
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    let mut built: BTreeSet<String> = BTreeSet::new();
    for line in log.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("error: ") {
            let rest = rest.trim_start_matches("./");
            if let Some((file, msg)) = rest.split_once(".lean:") {
                let module = file.replace('/', ".");
                let msg = msg
                    .split_once(": ")
                    .map_or(msg, |(_, m)| m)
                    .trim()
                    .to_string();
                failed.entry(module).or_insert(msg);
            }
            continue;
        }
        let words: Vec<&str> = l.split_whitespace().collect();
        if words.len() >= 4 && words[1].starts_with('[') {
            match (words[0], words[2]) {
                ("✔" | "⚠", "Built") => {
                    built.insert(words[3].to_string());
                }
                ("✖", "Building") => {
                    failed
                        .entry(words[3].to_string())
                        .or_insert_with(|| "build failed".into());
                }
                _ => {}
            }
        }
    }
    // Transitive import failures.
    let mut memo: BTreeMap<String, Option<String>> = BTreeMap::new();
    fn bad(
        m: &str,
        failed: &BTreeMap<String, String>,
        imports_of: &dyn Fn(&str) -> Vec<String>,
        memo: &mut BTreeMap<String, Option<String>>,
    ) -> Option<String> {
        if let Some(r) = memo.get(m) {
            return r.clone();
        }
        memo.insert(m.to_string(), None);
        let r = if failed.contains_key(m) {
            Some(m.to_string())
        } else {
            imports_of(m)
                .iter()
                .find_map(|i| bad(i, failed, imports_of, memo))
        };
        memo.insert(m.to_string(), r.clone());
        r
    }
    let mut all: BTreeSet<String> = requested;
    all.extend(built);
    all.extend(failed.keys().cloned());
    all.into_iter()
        .map(|m| {
            let r = match failed.get(&m) {
                Some(e) => Err(e.clone()),
                None => match bad(&m, &failed, imports_of, &mut memo) {
                    Some(i) => Err(format!("import {i} failed")),
                    None => Ok(()),
                },
            };
            (m, r)
        })
        .collect()
}

/// The `public import`s of a generated Lean file.
pub fn lean_imports(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|l| l.strip_prefix("public import "))
        .map(|m| m.trim().to_string())
        .collect()
}
