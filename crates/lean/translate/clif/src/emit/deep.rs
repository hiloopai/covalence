//! Deep emitter (lane c): CLIF → Lean terms of the CL abstract syntax
//! (`Silmaril.Logic.CommonLogic.Syntax`, `Silmaril.Logic.CommonLogic.Theory`).
//!
//! Translation of the surface syntax:
//! * names → `.name "x"` over `N := String`; bound names → de Bruijn `.var i` (innermost 0);
//! * `(forall (x y) φ)` → `.all (.all φ')`; `(forall ((x T)) φ)` → `.all (.imp (T x) φ')`
//!   (and `(exists ((x T)) φ)` → `.ex (.and (T x) φ')`);
//! * n-ary `and`/`or` fold to the right, `(and)` → `.tt`, `(or)` → `.ff`;
//! * sequence markers: bound ones → `.seq j` (and the text uses `seq := true`); a *free* marker
//!   (COLORE's informal bare `...`) makes the module unsupported for the deep emitter;
//! * texts → `Text`: `cl-imports` → `.imports iri`, `cl-module`/`cl-domain` → `.module`,
//!   `cl:outdiscourse` → `.outDiscourse`, comments dropped (kept in the database), nested
//!   `cl-text`s and multiple top-level texts are concatenated in order;
//! * each generated module defines one `ax<n> : Formula String seq 0 0` per sentence (text order,
//!   1-based, sentences inside modules included, the same numbering as the shallow emitter),
//!   `text : Text String seq` and `library : Library String seq`, which maps every IRI the text
//!   imports (spelt as in the source) to the imported module's `text` and otherwise defers to the
//!   imported modules' libraries, so `Text.Axiom library text` is the import closure.
//!
//! The `seq` flag of a module is `true` exactly when it binds a sequence marker. An import whose
//! flag differs is reported (`Unsupported::Other`): no COLORE family of the first batch mixes them.
//! Long texts are split into `part<k>` definitions of at most `CHUNK` items to keep elaboration
//! shallow.

use super::shallow::Outcome;
use super::{LeanFile, Provenance, Unsupported, header, mangle};
use crate::ast::{Arg, Binding, Document, Item, Sentence, Term};

/// Items per `part<k>` definition.
const CHUNK: usize = 32;

/// A deep module imported by the one being emitted.
#[derive(Clone, Debug)]
pub struct Import {
    /// The IRI as written in `cl-imports`.
    pub iri: String,
    /// The imported Lean module.
    pub module: String,
    /// Its `seq` flag.
    pub seq: bool,
}

/// A Lean string literal.
pub fn lean_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A one-line CLIF rendering of a sentence, for docstrings (not the canonical printer).
pub fn show_sentence(s: &Sentence) -> String {
    fn args(a: &[Arg]) -> String {
        a.iter()
            .map(|a| match a {
                Arg::Term(t) => format!(" {}", show_term(t)),
                Arg::SeqMarker(m) => format!(" {m}"),
            })
            .collect()
    }
    fn bindings(bs: &[Binding]) -> String {
        bs.iter()
            .map(|b| match b {
                Binding::Name(n) | Binding::SeqMarker(n) => n.clone(),
                Binding::Restricted { name, sort } => format!("({name} {})", show_term(sort)),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn many(kw: &str, xs: &[Sentence]) -> String {
        let mut out = format!("({kw}");
        for x in xs {
            out.push(' ');
            out.push_str(&show_sentence(x));
        }
        out.push(')');
        out
    }
    match s {
        Sentence::Atom { head, args: a, .. } => format!("({}{})", show_term(head), args(a)),
        Sentence::Eq { lhs, rhs, .. } => format!("(= {} {})", show_term(lhs), show_term(rhs)),
        Sentence::And { conjuncts, .. } => many("and", conjuncts),
        Sentence::Or { disjuncts, .. } => many("or", disjuncts),
        Sentence::Not { body, .. } => format!("(not {})", show_sentence(body)),
        Sentence::If {
            antecedent,
            consequent,
            ..
        } => {
            format!(
                "(if {} {})",
                show_sentence(antecedent),
                show_sentence(consequent)
            )
        }
        Sentence::Iff { lhs, rhs, .. } => {
            format!("(iff {} {})", show_sentence(lhs), show_sentence(rhs))
        }
        Sentence::Forall {
            bindings: b, body, ..
        } => {
            format!("(forall ({}) {})", bindings(b), show_sentence(body))
        }
        Sentence::Exists {
            bindings: b, body, ..
        } => {
            format!("(exists ({}) {})", bindings(b), show_sentence(body))
        }
        Sentence::Commented { body, .. } => show_sentence(body),
    }
}

/// A one-line CLIF rendering of a term.
pub fn show_term(t: &Term) -> String {
    match t {
        Term::Name(n) | Term::Numeral(n) => n.clone(),
        Term::Quoted(q) => format!("'{q}'"),
        Term::App { head, args } => {
            let mut out = format!("({}", show_term(head));
            for a in args {
                out.push(' ');
                match a {
                    Arg::Term(t) => out.push_str(&show_term(t)),
                    Arg::SeqMarker(m) => out.push_str(m),
                }
            }
            out.push(')');
            out
        }
    }
}

/// A docstring body: no `-/`, at most `max` characters.
pub fn doc_text(s: &str, max: usize) -> String {
    let mut t: String = s
        .replace("-/", "- /")
        .replace("/-", "/ -")
        .replace('`', "'");
    if t.chars().count() > max {
        t = t.chars().take(max).collect::<String>() + " …";
    }
    t
}

/// The line of a sentence.
pub fn sentence_line(s: &Sentence) -> u32 {
    match s {
        Sentence::Atom { span, .. }
        | Sentence::Eq { span, .. }
        | Sentence::And { span, .. }
        | Sentence::Or { span, .. }
        | Sentence::Not { span, .. }
        | Sentence::If { span, .. }
        | Sentence::Iff { span, .. }
        | Sentence::Forall { span, .. }
        | Sentence::Exists { span, .. }
        | Sentence::Commented { span, .. } => span.line,
    }
}

/// Renders a free name as a Lean term of the vocabulary.
pub type Renamer = std::rc::Rc<dyn Fn(&str) -> String>;

/// The scope of bound names and sequence markers (innermost last).
#[derive(Default, Clone)]
struct Scope {
    names: Vec<Option<String>>,
    markers: Vec<String>,
    /// How free names are rendered (default: a string literal, `N := String`).
    rename: Option<Renamer>,
}

impl Scope {
    fn var(&self, n: &str) -> Option<usize> {
        self.names
            .iter()
            .rev()
            .position(|b| b.as_deref() == Some(n))
    }

    fn marker(&self, m: &str) -> Option<usize> {
        self.markers.iter().rev().position(|b| b == m)
    }
}

fn term(t: &Term, sc: &Scope) -> Result<String, Unsupported> {
    Ok(match t {
        Term::App { head, args: a } => format!("(.app {} {})", term(head, sc)?, args(a, sc)?),
        t => {
            let n = super::symbols::term_name(t).unwrap_or_default();
            match sc.var(n) {
                Some(i) => format!("(.var {i})"),
                None => match &sc.rename {
                    Some(r) => format!("(.name {})", r(n)),
                    None => format!("(.name {})", lean_string(n)),
                },
            }
        }
    })
}

fn args(a: &[Arg], sc: &Scope) -> Result<String, Unsupported> {
    let mut out = String::from(".nil");
    for x in a.iter().rev() {
        out = match x {
            Arg::Term(t) => format!("(.cons {} {out})", term(t, sc)?),
            Arg::SeqMarker(m) => match sc.marker(m) {
                Some(j) => format!("(.seq {j} {out})"),
                None => return Err(Unsupported::SequenceMarker { marker: m.clone() }),
            },
        };
    }
    Ok(out)
}

fn fold(op: &str, unit: &str, xs: &[Sentence], sc: &Scope) -> Result<String, Unsupported> {
    let mut it = xs.iter().rev();
    let Some(last) = it.next() else {
        return Ok(unit.into());
    };
    let mut out = formula(last, sc)?;
    for x in it {
        out = format!("(.{op} {} {out})", formula(x, sc)?);
    }
    Ok(out)
}

fn quantified(
    universal: bool,
    bs: &[Binding],
    body: &Sentence,
    sc: &Scope,
) -> Result<String, Unsupported> {
    let Some((b, rest)) = bs.split_first() else {
        return formula(body, sc);
    };
    let mut inner = sc.clone();
    match b {
        Binding::Name(n) => {
            inner.names.push(Some(n.clone()));
            let body = quantified(universal, rest, body, &inner)?;
            Ok(format!(
                "(.{} {body})",
                if universal { "all" } else { "ex" }
            ))
        }
        Binding::SeqMarker(m) => {
            inner.markers.push(m.clone());
            let body = quantified(universal, rest, body, &inner)?;
            Ok(format!(
                "(.{} rfl {body})",
                if universal { "allSeq" } else { "exSeq" }
            ))
        }
        Binding::Restricted { name, sort } => {
            // The sort is read outside the binder: render it under an anonymous binder.
            let mut anon = sc.clone();
            anon.names.push(None);
            let guard = format!("(.atom {} (.cons (.var 0) .nil))", term(sort, &anon)?);
            inner.names.push(Some(name.clone()));
            let body = quantified(universal, rest, body, &inner)?;
            Ok(if universal {
                format!("(.all (.imp {guard} {body}))")
            } else {
                format!("(.ex (.and {guard} {body}))")
            })
        }
    }
}

fn formula(s: &Sentence, sc: &Scope) -> Result<String, Unsupported> {
    Ok(match s {
        Sentence::Atom { head, args: a, .. } => {
            format!("(.atom {} {})", term(head, sc)?, args(a, sc)?)
        }
        Sentence::Eq { lhs, rhs, .. } => format!("(.eq {} {})", term(lhs, sc)?, term(rhs, sc)?),
        Sentence::And { conjuncts, .. } => fold("and", ".tt", conjuncts, sc)?,
        Sentence::Or { disjuncts, .. } => fold("or", ".ff", disjuncts, sc)?,
        Sentence::Not { body, .. } => format!("(.not {})", formula(body, sc)?),
        Sentence::If {
            antecedent,
            consequent,
            ..
        } => {
            format!(
                "(.imp {} {})",
                formula(antecedent, sc)?,
                formula(consequent, sc)?
            )
        }
        Sentence::Iff { lhs, rhs, .. } => {
            format!("(.iff {} {})", formula(lhs, sc)?, formula(rhs, sc)?)
        }
        Sentence::Forall { bindings, body, .. } => quantified(true, bindings, body, sc)?,
        Sentence::Exists { bindings, body, .. } => quantified(false, bindings, body, sc)?,
        Sentence::Commented { body, .. } => formula(body, sc)?,
    })
}

/// A sentence as a deep `Formula` term whose free names are rendered by `rename` (the
/// correspondence emitter renders them as constructors of a finite vocabulary).
pub fn formula_renamed(s: &Sentence, rename: Renamer) -> Result<String, Unsupported> {
    let sc = Scope {
        rename: Some(rename),
        ..Scope::default()
    };
    formula(s, &sc)
}

/// Whether the document binds a sequence marker.
pub fn binds_markers(doc: &Document) -> bool {
    fn s(x: &Sentence) -> bool {
        match x {
            Sentence::Atom { .. } | Sentence::Eq { .. } => false,
            Sentence::And { conjuncts: xs, .. } | Sentence::Or { disjuncts: xs, .. } => {
                xs.iter().any(s)
            }
            Sentence::Not { body, .. } | Sentence::Commented { body, .. } => s(body),
            Sentence::If {
                antecedent: a,
                consequent: b,
                ..
            }
            | Sentence::Iff { lhs: a, rhs: b, .. } => s(a) || s(b),
            Sentence::Forall { bindings, body, .. } | Sentence::Exists { bindings, body, .. } => {
                bindings.iter().any(|b| matches!(b, Binding::SeqMarker(_))) || s(body)
            }
        }
    }
    fn items(its: &[Item]) -> bool {
        its.iter().any(|i| match i {
            Item::Sentence(x) => s(x),
            Item::Module { items: b, .. } => items(b),
            Item::Text(t) => items(&t.items),
            _ => false,
        })
    }
    doc.texts.iter().any(|t| items(&t.items))
}

/// The items of a document with nested texts flattened.
pub fn flat_items(doc: &Document) -> Vec<&Item> {
    fn go<'a>(its: &'a [Item], out: &mut Vec<&'a Item>) {
        for i in its {
            match i {
                Item::Text(t) => go(&t.items, out),
                i => out.push(i),
            }
        }
    }
    let mut out = Vec::new();
    for t in &doc.texts {
        go(&t.items, &mut out);
    }
    out
}

struct Emitter {
    seq: String,
    axioms: Vec<String>,
}

impl Emitter {
    /// The Lean `Text` expression for items, ending in `rest`. Sentences become `ax<n>`.
    fn items(&mut self, its: &[&Item], rest: String) -> Result<String, Unsupported> {
        let mut parts = Vec::new();
        for it in its {
            match it {
                Item::Sentence(s) => {
                    let n = self.axiom(s)?;
                    parts.push(format!(".sentence ax{n}"));
                }
                Item::Imports { iri, .. } => parts.push(format!(".imports {}", lean_string(iri))),
                Item::Comment { .. } => {}
                Item::Module {
                    name,
                    excludes,
                    items,
                    ..
                } => {
                    let body_items: Vec<&Item> = flatten(items);
                    let body = self.items(&body_items, ".nil".into())?;
                    let ex: Vec<String> = excludes.iter().map(|e| lean_string(e)).collect();
                    parts.push(format!(
                        ".module {} [{}] ({body})",
                        lean_string(name),
                        ex.join(", ")
                    ));
                }
                Item::OutDiscourse { names, .. } => {
                    let ns: Vec<String> = names.iter().map(|e| lean_string(e)).collect();
                    parts.push(format!(".outDiscourse [{}]", ns.join(", ")));
                }
                Item::Text(_) => unreachable!("flattened"),
            }
        }
        let mut out = rest;
        for p in parts.into_iter().rev() {
            out = format!("({p} {out})");
        }
        Ok(out)
    }

    fn axiom(&mut self, s: &Sentence) -> Result<usize, Unsupported> {
        let body = formula(s, &Scope::default())?;
        let n = self.axioms.len() + 1;
        self.axioms.push(format!(
            "/-- line {}: `{}` -/\ndef ax{n} : Formula String {} 0 0 :=\n  {body}\n",
            sentence_line(s),
            doc_text(&show_sentence(s), 400),
            self.seq
        ));
        Ok(n)
    }
}

fn flatten(its: &[Item]) -> Vec<&Item> {
    let mut out = Vec::new();
    fn go<'a>(its: &'a [Item], out: &mut Vec<&'a Item>) {
        for i in its {
            match i {
                Item::Text(t) => go(&t.items, out),
                i => out.push(i),
            }
        }
    }
    go(its, &mut out);
    out
}

/// Emit the deep Lean module of one document. `imports` are its resolved imports (in source
/// order, one per `cl-imports`, including those inside modules). Returns the file and the
/// module's `seq` flag.
pub fn emit(
    doc: &Document,
    imports: &[Import],
    provenance: &Provenance,
    module: &str,
) -> Result<(LeanFile, bool), Unsupported> {
    let module = module.to_string();
    let seq = binds_markers(doc);
    for i in imports {
        if i.seq != seq {
            return Err(Unsupported::Other(format!(
                "sequence-marker flag differs from the import {}",
                i.iri
            )));
        }
    }
    let seq_s = if seq { "true" } else { "false" };
    let mut em = Emitter {
        seq: seq_s.into(),
        axioms: Vec::new(),
    };
    let items = flat_items(doc);

    // Chunk the top-level items into `part<k>` definitions, built back to front.
    let chunks: Vec<&[&Item]> = items.chunks(CHUNK).collect();
    let mut parts = Vec::new();
    for (k, c) in chunks.iter().enumerate() {
        let rest = if k + 1 < chunks.len() {
            format!("part{}", k + 1)
        } else {
            ".nil".into()
        };
        let e = em.items(c, rest)?;
        parts.push(format!("def part{k} : Text String {seq_s} :=\n  {e}\n"));
    }

    let mut out = header::header(provenance);
    out.push_str("module\n\npublic import Silmaril.Logic.CommonLogic.Theory\n");
    let mut seen = std::collections::BTreeSet::new();
    for i in imports {
        if seen.insert(i.module.clone()) {
            out.push_str(&format!("public import {}\n", i.module));
        }
    }
    out.push_str("\n@[expose] public section\n\n");
    out.push_str(&format!(
        "/-!\n# COLORE `{}` (deep embedding)\n\nThe Common Logic text of `{}` as a term of \
         `Silmaril.Logic.CommonLogic.Text`, with its import library. Generated by \
         `tools/clif-lean` (deep emitter); see `tools/clif-lean/EMITTERS.md`.\n{}-/\n\n",
        doc.path,
        doc.path,
        header::docstring_caveat(provenance)
    ));
    // `Deep.Magma.Magma` repeats a component: Mathlib's `dupNamespace` linter (loaded through
    // `Silmaril.Logic.CommonLogic`) would flag every declaration of the file.
    let comps: Vec<&str> = module.split('.').collect();
    if comps.windows(2).any(|w| w[0] == w[1]) {
        out.push_str("set_option linter.dupNamespace false\n\n");
    }
    out.push_str(&format!(
        "namespace {module}\n\nopen Silmaril.Logic.CommonLogic\n\n"
    ));
    for a in &em.axioms {
        out.push_str(a);
        out.push('\n');
    }
    for p in parts.iter().rev() {
        out.push_str(p);
        out.push('\n');
    }
    if parts.is_empty() {
        out.push_str(&format!(
            "/-- The text. -/\ndef text : Text String {seq_s} := .nil\n\n"
        ));
    } else {
        out.push_str(&format!(
            "/-- The text. -/\ndef text : Text String {seq_s} := part0\n\n"
        ));
    }
    out.push_str(&format!(
        "/-- The texts this text imports, transitively, by IRI. -/\ndef library : Library String {seq_s} := fun i =>\n"
    ));
    if imports.is_empty() {
        out.push_str("  let _ := i\n  none\n");
    } else {
        let mut seen = std::collections::BTreeSet::new();
        for imp in imports {
            if seen.insert(imp.iri.clone()) {
                out.push_str(&format!(
                    "  if i = {} then some {}.text else\n",
                    lean_string(&imp.iri),
                    imp.module
                ));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        let libs: Vec<String> = imports
            .iter()
            .filter(|i| seen.insert(i.module.clone()))
            .map(|i| format!("({}.library i)", i.module))
            .collect();
        let mut e = libs.last().cloned().unwrap_or_default();
        for l in libs.iter().rev().skip(1) {
            e = format!("{l}.or ({e})");
        }
        out.push_str(&format!("  {e}\n"));
    }
    out.push_str(&format!("\nend {module}\n"));
    Ok((
        LeanFile {
            path: mangle::module_path(&module),
            module,
            contents: out,
        },
        seq,
    ))
}

type Docs = std::collections::BTreeMap<String, (Document, Provenance)>;

/// Emit the deep modules of every selected document and of its import closure, imports first.
/// Import cycles are reported (a Lean module cannot import itself back).
pub fn emit_all(docs: &Docs, selected: &dyn Fn(&str) -> bool) -> Vec<Outcome> {
    use super::shallow::{closure_of, import_graph, reason, resolve_iri, sccs};
    use std::collections::{BTreeMap, BTreeSet};
    let known: BTreeSet<String> = docs.keys().cloned().collect();
    let names = mangle::module_names(docs.keys(), "Deep");
    let graph = import_graph(docs);
    let wanted = closure_of(&graph, selected);
    let mut done: BTreeMap<String, Result<(String, bool), Unsupported>> = BTreeMap::new();
    let mut out = Vec::new();
    for comp in sccs(&graph) {
        if !comp.iter().any(|p| wanted.contains(p)) {
            continue;
        }
        for p in &comp {
            let (doc, prov) = &docs[p];
            let r = (|| {
                if comp.len() > 1 {
                    return Err(Unsupported::Other(format!(
                        "import cycle: {}",
                        comp.join(", ")
                    )));
                }
                let module = names
                    .get(p)
                    .ok_or_else(|| Unsupported::Other(format!("no module name for {p}")))?;
                let mut imports = Vec::new();
                for iri in doc.imports() {
                    let q =
                        resolve_iri(iri, &known).ok_or_else(|| Unsupported::UnresolvedImport {
                            iri: iri.to_string(),
                        })?;
                    if &q == p {
                        continue;
                    }
                    let (module, seq) = match done.get(&q) {
                        Some(Ok(x)) => x.clone(),
                        Some(Err(e)) => {
                            return Err(Unsupported::Other(format!(
                                "import {q} unsupported ({})",
                                reason(e)
                            )));
                        }
                        None => return Err(Unsupported::Other(format!("import {q} not emitted"))),
                    };
                    imports.push(Import {
                        iri: iri.to_string(),
                        module,
                        seq,
                    });
                }
                emit(doc, &imports, prov, module)
            })();
            let (short, file) = match r {
                Ok((f, seq)) => (Ok((f.module.clone(), seq)), Ok(f)),
                Err(e) => (Err(e.clone()), Err(e)),
            };
            done.insert(p.clone(), short);
            out.push(Outcome {
                path: p.clone(),
                module: names.get(p).cloned(),
                result: file,
            });
        }
    }
    out
}
