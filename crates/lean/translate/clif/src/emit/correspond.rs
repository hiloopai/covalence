//! Correspondence emitter: one Lean module per CLIF module that has both a deep and a shallow
//! translation, instantiating `Silmaril.Logic.CommonLogic.Correspondence` (in
//! `Silmaril/Logic/CommonLogic/Reflect.lean`), so that the generic reflection theorems apply:
//! models of the shallow structure are exactly the CL models of the deep text.
//!
//! ```lean
//! namespace Silmaril.Ontology.Colore.Generated.Correspondence.Orderings.Antichain
//! inductive Sym : Type | s0  deriving DecidableEq          -- the closure's vocabulary
//! def Sym.name : Sym → String | .s0 => "leq"
//! def Sym.ofName (s : String) : Option Sym := if s = "leq" then some .s0 else none
//! def kind : Sym → Kind | .s0 => .symbol
//! def ax0 : FoSentence Sym := …                              -- closure axioms, renamed
//! def axioms : List (FoSentence Sym) := [ax0, ax1, ax2]
//! theorem collect_eq : Deep….text.collect Deep….library 1 =
//!     axioms.map (Formula.map Sym.name) := by decide +kernel
//! noncomputable def toModel … ; def ofModel … ; theorem ofModel_toModel … := rfl
//! noncomputable def correspondence : Correspondence Deep….library Deep….text := …
//! ```
//!
//! * The axioms are listed in `Text.collect` order (import closure unfolded through the deep
//!   library, `fuel` levels deep, diamonds repeated), so `collect_eq` holds by evaluation; the
//!   kernel checks it, and `reach`, `segregated` and `Sym.ofName_name`, with `decide +kernel`.
//! * `toModel` reads the shallow model off the structure's fields (one field per (name, use));
//!   `ofModel` builds the structure from a shallow model, each axiom field being the shallow
//!   denotation of the corresponding deep axiom (by unfolding: the shallow emitter renders the
//!   same sentence the same way); `ofModel (toModel S) = S` by `rfl`.
//! * Supported: modules whose import closure (deep and shallow both emitted) has no
//!   `cl-module`, no `cl:outdiscourse`, no sequence markers and a nonempty vocabulary. Anything
//!   else is `Unsupported` with a reason (recorded in the `emission` table, emitter
//!   `correspond`).

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::deep::{binds_markers, doc_text, flat_items, formula_renamed, lean_string};
use super::shallow::{Interface, Outcome, emit_all_with_interfaces, resolve_iri};
use super::symbols::{Use, infer};
use super::{LeanFile, Provenance, Unsupported, header, mangle};
use crate::ast::{Document, Item, Sentence};

type Docs = BTreeMap<String, (Document, Provenance)>;

/// Largest import depth tried.
const MAX_FUEL: usize = 64;
/// Largest number of closure axioms (with repetitions) emitted.
const MAX_AXIOMS: usize = 1500;

struct Closure<'a> {
    docs: &'a Docs,
    known: BTreeSet<String>,
}

impl Closure<'_> {
    /// The deep library entries of `p`: `(iri, path)` for every import (self-imports skipped),
    /// in source order.
    fn imports(&self, p: &str) -> Vec<(String, String)> {
        let doc = &self.docs[p].0;
        doc.imports()
            .into_iter()
            .filter_map(|iri| {
                let q = resolve_iri(iri, &self.known)?;
                (q != p).then(|| (iri.to_string(), q))
            })
            .collect()
    }

    /// `library` of the deep module of `p` at `iri` (`deep::emit`: the module's own imports
    /// first, then the imported modules' libraries in order).
    fn lib(&self, p: &str, iri: &str) -> Option<String> {
        let imps = self.imports(p);
        if let Some((_, q)) = imps.iter().find(|(i, _)| i == iri) {
            return Some(q.clone());
        }
        let mut seen = BTreeSet::new();
        for (_, q) in &imps {
            if seen.insert(q.clone())
                && let Some(r) = self.lib(q, iri)
            {
                return Some(r);
            }
        }
        None
    }

    /// The top-level items of `p` (sentences numbered as the deep emitter numbers them).
    fn items(&self, p: &str) -> Result<Vec<DeepItem>, Unsupported> {
        let mut out = Vec::new();
        let mut k = 0;
        for it in flat_items(&self.docs[p].0) {
            match it {
                Item::Sentence(s) => {
                    k += 1;
                    out.push(DeepItem::Sentence(k, s.clone()));
                }
                Item::Imports { iri, .. } => out.push(DeepItem::Imports(iri.clone())),
                Item::Comment { .. } => {}
                Item::Module { .. } => {
                    return Err(Unsupported::Other(format!("{p}: cl-module in the closure")));
                }
                Item::OutDiscourse { .. } => {
                    return Err(Unsupported::Other(format!(
                        "{p}: cl:outdiscourse in the closure"
                    )));
                }
                Item::Text(_) => unreachable!("flattened"),
            }
        }
        Ok(out)
    }

    /// `Text.reach (library of m) n (text of p)`.
    fn reach(&self, m: &str, n: usize, p: &str) -> Result<bool, Unsupported> {
        for it in self.items(p)? {
            if let DeepItem::Imports(iri) = it {
                let ok = match (n, self.lib(m, &iri)) {
                    (0, r) => r.is_none(),
                    (_, None) => true,
                    (n, Some(q)) => self.reach(m, n - 1, &q)?,
                };
                if !ok {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// `Text.collect (library of m) n (text of p)`: `(path, axiom number, sentence)`.
    fn collect(
        &self,
        m: &str,
        n: usize,
        p: &str,
        out: &mut Vec<(String, usize, Sentence)>,
    ) -> Result<(), Unsupported> {
        for it in self.items(p)? {
            match it {
                DeepItem::Sentence(k, s) => {
                    out.push((p.to_string(), k, s));
                    if out.len() > MAX_AXIOMS {
                        return Err(Unsupported::Other(format!(
                            "more than {MAX_AXIOMS} closure axioms"
                        )));
                    }
                }
                DeepItem::Imports(iri) => {
                    if n > 0
                        && let Some(q) = self.lib(m, &iri)
                    {
                        self.collect(m, n - 1, &q, out)?;
                    }
                }
            }
        }
        Ok(())
    }
}

enum DeepItem {
    Sentence(usize, Sentence),
    Imports(String),
}

/// The Lean expression projecting the `i`-th conjunct of `h : AllHold …`.
fn proj(i: usize) -> String {
    let mut e = "h".to_string();
    for _ in 0..i {
        e = format!("(And.right {e})");
    }
    format!("And.left {e}")
}

/// `x0 x1 … x(n-1)`.
fn vars(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("a{i}")).collect()
}

/// Emit the correspondence module of `p`.
fn emit(
    cl: &Closure<'_>,
    p: &str,
    iface: &Interface,
    names: &Names,
) -> Result<LeanFile, Unsupported> {
    let (doc, prov) = &cl.docs[p];
    let module = names
        .corr
        .get(p)
        .ok_or_else(|| Unsupported::Other(format!("no module name for {p}")))?
        .clone();
    let deep = names
        .deep
        .get(p)
        .ok_or_else(|| Unsupported::Other(format!("no deep module for {p}")))?;
    let shallow = &iface.module;

    // Import depth and the closure axioms.
    let fuel = (0..=MAX_FUEL)
        .find(|&n| cl.reach(p, n, p).unwrap_or(false))
        .ok_or_else(|| {
            cl.reach(p, 0, p)
                .err()
                .unwrap_or_else(|| Unsupported::Other("no import depth suffices".into()))
        })?;
    let mut axs = Vec::new();
    cl.collect(p, fuel, p, &mut axs)?;

    // The vocabulary: every (name, use) of the closure has a shallow field.
    let paths: BTreeSet<&str> = axs.iter().map(|(q, _, _)| q.as_str()).collect();
    let mut uses: BTreeMap<String, BTreeSet<Use>> = BTreeMap::new();
    for q in paths.iter().copied().chain(std::iter::once(p)) {
        let d = &cl.docs[q].0;
        if binds_markers(d) {
            return Err(Unsupported::SequenceMarker {
                marker: format!("{q} binds sequence markers"),
            });
        }
        for (n, us) in infer(d).uses {
            uses.entry(n).or_default().extend(us);
        }
    }
    for (n, u) in iface.fields.keys() {
        uses.entry(n.clone()).or_default().insert(u.clone());
    }
    for (n, us) in &uses {
        for u in us {
            if matches!(u, Use::FnVariadic | Use::RelVariadic) {
                return Err(Unsupported::SequenceMarker {
                    marker: format!("`{n}` is used on sequences"),
                });
            }
            if !iface.fields.contains_key(&(n.clone(), u.clone())) {
                return Err(Unsupported::Other(format!(
                    "no shallow field for `{n}` at {u:?}"
                )));
            }
        }
        if us.contains(&Use::Const) && us.len() > 1 {
            return Err(Unsupported::MixedKinds { name: n.clone() });
        }
    }
    if uses.is_empty() {
        return Err(Unsupported::Other("empty vocabulary".into()));
    }
    let syms: Vec<&String> = uses.keys().collect();
    let sym_of: BTreeMap<String, String> = syms
        .iter()
        .enumerate()
        .map(|(i, n)| ((*n).clone(), format!(".s{i}")))
        .collect();

    // Axiom fields: the closure's axioms are exactly the structure's.
    let field_of = |q: &str, k: usize| format!("{}_ax{k}", mangle::path_tag(q));
    let listed: BTreeSet<String> = axs.iter().map(|(q, k, _)| field_of(q, *k)).collect();
    if listed != iface.axioms {
        return Err(Unsupported::Other(
            "closure axioms differ from the structure's axiom fields".into(),
        ));
    }

    let rename: Rc<dyn Fn(&str) -> String> = {
        let m = sym_of.clone();
        Rc::new(move |n: &str| m.get(n).cloned().unwrap_or_else(|| "(sorry)".into()))
    };
    let mut ax_defs = Vec::new();
    for (i, (q, k, s)) in axs.iter().enumerate() {
        let body = formula_renamed(s, rename.clone())?;
        ax_defs.push(format!(
            "/-- `{q}`, axiom {k} (`{}.ax{k}`). -/\ndef ax{i} : FoSentence Sym :=\n  {body}\n",
            names.deep.get(q).cloned().unwrap_or_default()
        ));
    }
    if ax_defs.iter().any(|d| d.contains("(sorry)")) {
        return Err(Unsupported::Other("a name outside the vocabulary".into()));
    }

    // Render.
    let mut out = header::header(prov);
    out.push_str("module\n\npublic import Silmaril.Logic.CommonLogic.Reflect\n");
    out.push_str(&format!(
        "public import {deep}\npublic import {shallow}\n\n"
    ));
    out.push_str("@[expose] public section\n\n");
    out.push_str(&format!(
        "/-!\n# COLORE `{}`: the deep text and the shallow structure correspond\n\n\
         Instantiates `Silmaril.Logic.CommonLogic.Correspondence` for `{deep}` (the CL text, with \
         its import library) and `{shallow}` (the structure): every structure is a CL model of \
         the text (`sat_toModel`), and every CL model of the text whose constants denote in the \
         universe of discourse is a structure on it (`ofInterp`). Generated by `tools/clif-lean` \
         (correspondence emitter); see `tools/clif-lean/EMITTERS.md`.\n{}-/\n\n",
        doc.path,
        header::docstring_caveat(prov)
    ));
    let comps: Vec<&str> = module.split('.').collect();
    if comps.windows(2).any(|w| w[0] == w[1]) || comps.last() == Some(&"Sym") {
        out.push_str("set_option linter.dupNamespace false\n\n");
    }
    out.push_str(&format!(
        "namespace {module}\n\nopen Silmaril.Logic.CommonLogic\n\n"
    ));

    // Vocabulary.
    out.push_str("/-- The vocabulary of the import closure. -/\ninductive Sym : Type\n");
    for (i, n) in syms.iter().enumerate() {
        out.push_str(&format!("  /-- `{}` -/\n  | s{i}\n", doc_text(n, 200)));
    }
    out.push_str("  deriving DecidableEq\n\n");
    out.push_str("/-- The CL name of each symbol. -/\ndef Sym.name : Sym → String\n");
    for (i, n) in syms.iter().enumerate() {
        out.push_str(&format!("  | .s{i} => {}\n", lean_string(n)));
    }
    out.push_str(
        "\n/-- The symbol a CL name names. -/\ndef Sym.ofName (s : String) : Option Sym :=\n",
    );
    for (i, n) in syms.iter().enumerate() {
        out.push_str(&format!(
            "  if s = {} then some .s{i} else\n",
            lean_string(n)
        ));
    }
    out.push_str("  none\n\n");
    out.push_str(&format!(
        "theorem Sym.ofName_name (x : Sym) : Sym.ofName (Sym.name x) = some x := by\n  \
         cases x{}decide +kernel\n\n",
        if syms.len() == 1 { "\n  " } else { " <;> " }
    ));
    out.push_str("/-- The kind of each symbol. -/\ndef kind : Sym → Kind\n");
    for (i, n) in syms.iter().enumerate() {
        let k = if uses[*n].contains(&Use::Const) {
            "const"
        } else {
            "symbol"
        };
        out.push_str(&format!("  | .s{i} => .{k}\n"));
    }
    out.push('\n');

    // Axioms.
    for d in &ax_defs {
        out.push_str(d);
        out.push('\n');
    }
    let list: Vec<String> = (0..axs.len()).map(|i| format!("ax{i}")).collect();
    out.push_str(&format!(
        "/-- The axioms of the import closure, in `Text.collect` order. -/\n\
         def axioms : List (FoSentence Sym) :=\n  [{}]\n\n",
        list.join(", ")
    ));
    out.push_str(&format!(
        "theorem reach : {deep}.text.reach {deep}.library {fuel} = true := by\n  decide +kernel\n\n\
         theorem collect_eq :\n    {deep}.text.collect {deep}.library {fuel} =\n      \
         axioms.map (Formula.map Sym.name) := by\n  decide +kernel\n\n\
         theorem segregated : axioms.all (Formula.segB kind) = true := by\n  decide +kernel\n\n"
    ));

    // The fields of the structure, by kind.
    let mut consts = Vec::new();
    let mut fns = Vec::new();
    let mut rels = Vec::new();
    for ((n, u), f) in &iface.fields {
        let s = &sym_of[n];
        match u {
            Use::Const => consts.push((s.clone(), f.clone())),
            Use::Fn(k) => fns.push((s.clone(), *k, f.clone())),
            Use::Rel(k) => rels.push((s.clone(), *k, f.clone())),
            _ => unreachable!("variadic uses rejected above"),
        }
    }
    let field_app = |f: &str, k: usize| {
        let mut e = format!("S.{f}");
        for j in 0..k {
            e.push_str(&format!(" (v {j})"));
        }
        e
    };
    let big = axs.len() > 60;
    let s_name = if iface.fields.is_empty() && axs.is_empty() {
        "_S"
    } else {
        "S"
    };
    out.push_str("/-- The shallow model of a structure. -/\n");
    out.push_str(&format!(
        "noncomputable def toModel {{α : Type}} [Nonempty α] ({s_name} : {shallow}.Theory α) :\n    \
         ShallowModel Sym α where\n"
    ));
    if consts.is_empty() {
        out.push_str("  const _ := Classical.ofNonempty\n");
    } else {
        out.push_str("  const x := match x with\n");
        for (s, f) in &consts {
            out.push_str(&format!("    | {s} => S.{f}\n"));
        }
        if consts.len() < syms.len() {
            out.push_str("    | _ => Classical.ofNonempty\n");
        }
    }
    if fns.is_empty() {
        out.push_str("  fn _ _ _ := Classical.ofNonempty\n");
    } else {
        out.push_str("  fn x n v := match x, n, v with\n");
        for (s, k, f) in &fns {
            let v = if *k == 0 { "_" } else { "v" };
            out.push_str(&format!("    | {s}, {k}, {v} => {}\n", field_app(f, *k)));
        }
        out.push_str("    | _, _, _ => Classical.ofNonempty\n");
    }
    if rels.is_empty() {
        out.push_str("  rel _ _ _ := False\n");
    } else {
        out.push_str("  rel x n v := match x, n, v with\n");
        for (s, k, f) in &rels {
            let v = if *k == 0 { "_" } else { "v" };
            out.push_str(&format!("    | {s}, {k}, {v} => {}\n", field_app(f, *k)));
        }
        out.push_str("    | _, _, _ => False\n");
    }
    out.push('\n');

    // ofModel.
    let m_name = if iface.fields.is_empty() { "_M" } else { "M" };
    let h_name = if axs.is_empty() { "_h" } else { "h" };
    if big {
        out.push_str("set_option maxRecDepth 20000 in\n");
    }
    out.push_str(&format!(
        "/-- The structure of a shallow model satisfying the axioms. -/\n\
         def ofModel {{α : Type}} ({m_name} : ShallowModel Sym α)\n    \
         ({h_name} : AllHold (axioms.map fun φ => φ.Den {m_name} Fin.elim0)) : {shallow}.Theory α"
    ));
    if iface.fields.is_empty() && iface.axioms.is_empty() {
        out.push_str(" := {}\n\n");
    } else {
        out.push_str(" where\n");
        let tuple = |k: usize| {
            let vs = vars(k);
            (vs.join(" "), format!("(tup [{}])", vs.join(", ")))
        };
        for (s, f) in &consts {
            out.push_str(&format!("  {f} := M.const {s}\n"));
        }
        for (s, k, f) in &fns {
            let (bs, t) = tuple(*k);
            let bs = if bs.is_empty() {
                String::new()
            } else {
                format!(" {bs}")
            };
            out.push_str(&format!("  {f}{bs} := M.fn {s} {k} {t}\n"));
        }
        for (s, k, f) in &rels {
            let (bs, t) = tuple(*k);
            let bs = if bs.is_empty() {
                String::new()
            } else {
                format!(" {bs}")
            };
            out.push_str(&format!("  {f}{bs} := M.rel {s} {k} {t}\n"));
        }
        let mut done = BTreeSet::new();
        for (i, (q, k, _)) in axs.iter().enumerate() {
            let f = field_of(q, *k);
            if done.insert(f.clone()) {
                out.push_str(&format!("  {f} := {}\n", proj(i)));
            }
        }
        out.push('\n');
    }

    // denote_toModel, ofModel_toModel.
    let mut e = "trivial".to_string();
    for (q, k, _) in axs.iter().rev() {
        e = format!("And.intro (S.{}) ({e})", field_of(q, *k));
    }
    if big {
        out.push_str("set_option maxRecDepth 20000 in\n");
    }
    let s2 = if axs.is_empty() { "_S" } else { "S" };
    out.push_str(&format!(
        "theorem denote_toModel {{α : Type}} [Nonempty α] ({s2} : {shallow}.Theory α) :\n    \
         AllHold (axioms.map fun φ => φ.Den (toModel {s2}) Fin.elim0) :=\n  {e}\n\n"
    ));
    out.push_str(&format!(
        "theorem ofModel_toModel {{α : Type}} [Nonempty α] (S : {shallow}.Theory α) :\n    \
         ofModel (toModel S) (denote_toModel S) = S := rfl\n\n"
    ));

    // The correspondence and its two directions.
    out.push_str(&format!(
        "/-- The correspondence between `{deep}` and `{shallow}`. -/\n\
         noncomputable def correspondence : Correspondence {deep}.library {deep}.text where\n  \
         Sym := Sym\n  name := Sym.name\n  ofName := Sym.ofName\n  ofName_name := Sym.ofName_name\n  \
         kind := kind\n  fuel := {fuel}\n  axioms := axioms\n  reach := reach\n  \
         collect_eq := collect_eq\n  segregated := segregated\n  Model := {shallow}.Theory\n  \
         toModel := toModel\n  ofModel := ofModel\n  denote_toModel := denote_toModel\n  \
         ofModel_toModel := ofModel_toModel\n\n"
    ));
    out.push_str(&format!(
        "/-- Every structure is a CL model of the deep text. -/\n\
         theorem sat_toModel {{α : Type}} [Nonempty α] (S : {shallow}.Theory α) :\n    \
         {deep}.text.Sat {deep}.library\n      \
         (((toModel S).extend Sym.ofName).toInterp correspondence.kindStr) :=\n  \
         correspondence.sat_toModel S\n\n\
         /-- Every CL model of the deep text whose constants denote in the universe of discourse is \
         a structure on its universe of discourse. -/\n\
         noncomputable def ofInterp (I : Interp String)\n    \
         (hc : I.ConstsInDiscourse correspondence.kindStr)\n    \
         (h : {deep}.text.Sat {deep}.library I) : {shallow}.Theory I.UD :=\n  \
         correspondence.ofInterp I hc h\n\n"
    ));
    out.push_str(&format!("end {module}\n"));
    Ok(LeanFile {
        path: mangle::module_path(&module),
        module,
        contents: out,
    })
}

struct Names {
    deep: BTreeMap<String, String>,
    corr: BTreeMap<String, String>,
}

/// Emit the correspondence module of every selected document (and its import closure) whose
/// deep and shallow modules are both emitted.
pub fn emit_all(docs: &Docs, selected: &dyn Fn(&str) -> bool) -> Vec<Outcome> {
    let deep = super::deep::emit_all(docs, selected);
    let deep_ok: BTreeSet<String> = deep
        .iter()
        .filter(|o| o.result.is_ok())
        .map(|o| o.path.clone())
        .collect();
    let (shallow, ifaces) = emit_all_with_interfaces(docs, selected);
    let names = Names {
        deep: mangle::module_names(docs.keys(), "Deep"),
        corr: mangle::module_names(docs.keys(), "Correspondence"),
    };
    let cl = Closure {
        docs,
        known: docs.keys().cloned().collect(),
    };
    let mut out = Vec::new();
    for o in &shallow {
        if !deep_ok.contains(&o.path) {
            continue;
        }
        let r = match ifaces.get(&o.path) {
            Some(iface) => emit(&cl, &o.path, iface, &names),
            None => Err(Unsupported::Other("no shallow module".into())),
        };
        out.push(Outcome {
            path: o.path.clone(),
            module: names.corr.get(&o.path).cloned(),
            result: r,
        });
    }
    out
}

/// The umbrella `Silmaril.Ontology.Colore.Generated.Correspondence` over the emitted modules.
pub fn umbrella(modules: &[&str]) -> String {
    let mut out = String::from(
        "module\n\n\
         -- Generated by tools/clif-lean (`clif-lean lean <db> correspond`); do not edit.\n\
         -- The correspondence modules are derived from COLORE, CC BY-SA 4.0 (see\n\
         -- `Silmaril/Ontology/Colore/Generated/LICENSE.md`). Part of the main library; see\n\
         -- docs/CommonLogic.md.\n",
    );
    for m in modules {
        out.push_str(&format!("public import {m}\n"));
    }
    out.push_str(
        "\n/-!\n# COLORE: deep/shallow correspondences\n\n\
         One module per COLORE module with both a deep and a shallow translation, instantiating \
         `Silmaril.Logic.CommonLogic.Correspondence`: models of the shallow structure are exactly \
         the CL models of the deep text. See `docs/CommonLogic.md`.\n-/\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projections_follow_allhold_nesting() {
        assert_eq!(proj(0), "And.left h");
        assert_eq!(proj(2), "And.left (And.right (And.right h))");
    }

    #[test]
    fn umbrella_lists_modules() {
        let u = umbrella(&["A.B", "A.C"]);
        assert!(u.starts_with("module\n"));
        assert!(u.contains("public import A.B\npublic import A.C\n"));
    }
}
