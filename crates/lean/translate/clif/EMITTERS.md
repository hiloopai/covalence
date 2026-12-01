# clif-lean emitters

How `tools/clif-lean` turns a parsed CLIF document (`src/ast.rs`) into Lean
(`src/emit/{symbols,mangle,deep,shallow}.rs`). The design and status of the whole COLORE import are
in `docs/CommonLogic.md`; the per-module status table is `docs/CommonLogicCoverage.md`.

Both emitters are untrusted: the Lean kernel checks what they produce, and the correspondence
between the two translations is proved in Lean (`Silmaril.Logic.CommonLogic.Shallow`,
`Formula.sat_toInterp` / `Formula.sat_ofInterp`), not assumed.

## Common to both

* **Batches.** `deep::emit_all` / `shallow::emit_all` take every parsed document with its
  provenance, select some (by family), add their import closure, and emit imports first.
* **Import resolution** (`shallow::resolve_iri`): `iri::iri_to_path`, then the same path with
  `.clif` appended (COLORE writes `…/woig_2d`), then a *unique* case-insensitive match (COLORE
  imports `gwml2/module1.clif`; the file is `gwml2/Module1.clif`). Anything else is
  `Unsupported::UnresolvedImport` and so is every module importing it: COLORE imports files that
  do not exist at the pinned commit, or that carry no licence header and are not vendored. A
  module is never emitted with an import silently dropped. Self-imports are ignored.
* **Import cycles** are the strongly connected components of the import graph (`shallow::sccs`,
  Tarjan, dependencies first). COLORE has several (a theory imports its definitions, which
  import the theory).
* **Module names** (`mangle::module_name`, `mangle::module_names`): `ontologies/<a>/<b>.clif` →
  `Colore.<Deep|Shallow>.<A>.<B>` with each path segment in UpperCamelCase
  (split on `_`, `-`, `.`, space; leading digit → `X`). Two paths whose names agree up to ASCII
  case (`owltime_instants.clif`, `owltime_instant_s.clif`) would clash on case-insensitive file
  systems; the later one in sorted order gets a numeric suffix (`OwltimeInstantS2`).
* **Header.** Every file starts with `emit::header::header` (source path, pinned commit, source
  SHA-256, copyright and contributors, CC BY-SA 4.0) before `module`.
* **Partial translations.** `Provenance::dropped` (the items the parser dropped from the file,
  `ast::Document::dropped_items`) and `Provenance::partial_imports` (files in the import closure
  with dropped items) are filled by `main.rs`. When either is nonempty the header has a
  `PARTIAL TRANSLATION` / `PARTIAL IMPORTS` block (`header::partial_notice`, each dropped item
  with its line and source; `/-` and `-/` in the excerpt are defused) and the module docstring a
  `**Partial translation.**` paragraph (`header::docstring_caveat`); the `emission` row gets
  `dropped` and `partial`. A partial module still builds: it is a translation of the text *as
  parsed*.
* **Library.** Generated modules belong to the main library, under
  `Silmaril.Ontology.Colore.Generated` (`mangle::LIB_ROOT`), covered by its `Silmaril.*` glob.
* **Names.** Quoted strings (`'time interval'`) and numerals are names keyed by their text (CLIF's
  built-in datatypes are not modelled). Comments are dropped from the terms (the shallow emitter
  keeps them in docstrings).

## Symbol inference (`symbols.rs`)

`symbols::infer` classifies every free name of a document by its uses: `Const` (term position),
`Fn(n)` / `Rel(n)` (head of a function term / atom with `n` arguments), `FnVariadic` /
`RelVariadic` (some use passes a sequence marker). Bound names are scoped (a quantifier's
restricted binding `(x T)` is read before `x` is bound and is a `Rel(1)` use of `T`); module
names are `Rel(1)`; `cl:outdiscourse` and `cl-excludes` names are not uses. After normalization
a variadic use subsumes the fixed-arity uses of the same role. A name with both `Const` and head
uses is *mixed* (`SymbolTable::mixed`): the text is not segregated.

## Deep emitter (`deep.rs`)

Each module `M` becomes `Silmaril/Ontology/Colore/Generated/Deep/…/M.lean`:

```lean
namespace Silmaril.Ontology.Colore.Generated.Deep.Orderings.LinearOrdering
open Silmaril.Logic.CommonLogic
/-- line 15: `(forall (x y) (or (leq x y) (leq y x) (= x y)))` -/
def ax1 : Formula String false 0 0 := (.all (.all (.or … )))
def part0 : Text String false := (.imports "http://colore.oor.net/orderings/partial_ordering.clif" (.sentence ax1 .nil))
def text : Text String false := part0
def library : Library String false := fun i =>
  if i = "http://colore.oor.net/orderings/partial_ordering.clif" then some …PartialOrdering.text else
  (…PartialOrdering.library i)
```

* Names are `.name "x"` over `N := String`; bound names are de Bruijn `.var i` (innermost 0);
  bound sequence markers are `.seq j` with their own de Bruijn context.
* `(forall (x y) φ)` is `.all (.all φ)`; `(forall ((x T)) φ)` is `.all (.imp (T x) φ)` and
  `(exists ((x T)) φ)` is `.ex (.and (T x) φ)` (the sort is rendered outside the binder);
  `(forall (...s) φ)` is `.allSeq rfl φ`.
* `and`/`or` fold to the right; `(and)` is `.tt`, `(or)` is `.ff`.
* Texts: `cl-imports` → `.imports iri` (the IRI as written), `cl-module`/`cl-domain` →
  `.module p excludes body`, `cl:outdiscourse` → `.outDiscourse names`; nested `cl-text`s and
  several top-level texts are concatenated; comments are dropped. Sentences are numbered `ax<n>`
  in text order, module bodies included (the shallow emitter uses the same numbering).
  Texts longer than 32 items are split into `part<k>` definitions to keep elaboration shallow.
* `seq` is `true` exactly when the document binds a sequence marker. An import with a different
  flag is unsupported (the text types differ), as is a free sequence marker (COLORE's informal
  bare `...`), and an import cycle (Lean modules cannot import each other).
* `library` maps every IRI the text imports to the imported module's `text`, and otherwise
  defers to the imported modules' libraries (`Option.or`), so `Text.Axiom library text` is the
  CL import closure.

## Shallow emitter (`shallow.rs`)

Each module `M` becomes `Silmaril/Ontology/Colore/Generated/Shallow/…/M.lean` with one structure:

```lean
namespace Silmaril.Ontology.Colore.Generated.Shallow.Orderings.LinearOrdering
structure Theory (α : Type) extends
    to_orderings_partial_ordering : Silmaril.Ontology.Colore.Generated.Shallow.Orderings.PartialOrdering.Theory α
  where
  /-- line 15: `(forall (x y) (or (leq x y) (leq y x) (= x y)))` -/
  orderings_linear_ordering_ax1 : (∀ x : α, (∀ y : α, (leq x y ∨ leq y x ∨ (x = y))))
```

* **Domain.** One type `α`; quantifiers range over all of `α` (the universe of discourse).
  Constants are elements of `α`, so CL models correspond to models of the structure exactly
  when constants denote in the universe of discourse (`Interp.ConstsInDiscourse`).
* **Symbols** become fields: `Const` → `α`, `Fn n` → `α → … → α`, `Rel n` → `α → … → Prop`,
  `FnVariadic` → `List α → α`, `RelVariadic` → `List α → Prop`. A (name, use) pair keeps the
  field of the first structure in the import closure that introduced it. A new field is the
  name itself (`mangle::ident`: as is when a plain ASCII identifier that is not a keyword,
  otherwise in «guillemets») when the name has a single use across the import closure, and
  otherwise `<name>_<suffix>` with suffix `<n>` for `Rel n` (`leq_2`, `leq_3`), `fn<n>`, `c`,
  `list`, `fnlist`. A clash with an inherited field, axiom or parent projection adds `_2`, `_3`, ….
* **Arguments.** Fixed arities apply the field to the arguments; a variadic field gets one list:
  `(path x y ...s)` → `path ([x, y] ++ seq_s)`. A bound sequence marker `...s` becomes a
  variable `seq_s : List α` (bare `...` → `seq`), quantified over `List α`.
* **Axioms** are `<tag>_ax<n>`, with `<tag> = mangle::path_tag(path)` (`orderings_linear_ordering`)
  and `n` the deep emitter's numbering: plain `ax<n>` would clash between a structure and the
  structures it extends. Each docstring has the source line and the CLIF text (and the attached
  or preceding `cl-comment`).
* **Imports.** Top-level imports become `extends` clauses with named parent projections
  `to_<tag>`, so two imports may share fields (diamonds of the import graph, and independent
  modules that introduce the same symbol with the same type, are merged by Lean's structure
  elaboration). Imports that give one (name, use) two different fields, or one field two
  different (name, use) pairs (hence types), are reported. A parent that another parent already
  extends is dropped (transitive reduction); with three or more parents left the structure gets
  `set_option maxHeartbeats 1000000 in`, since merging wide diamonds is slow.
* **Modules.** `(cl-module p body…)` relativizes its body to the field `p : α → Prop`, as
  `Formula.relativize` does: `∀ x : α, (p x → φ)` and `∃ x : α, (p x ∧ φ)`, for every name
  quantifier (not sequence-marker quantifiers), outer modules first. An import *inside* a module
  cannot be an `extends` clause (its axioms must be relativized): the imported module's whole
  axiom closure (`Interface::closure`) is inlined, relativized, as fields
  `<tag>_in<k>_<original field>` (`k` counts the module-internal imports of the file); its
  symbols become fields of this structure. `cl:outdiscourse` of a name that is not a constant
  holds by construction (symbols are not elements of `α`) and is noted in the module docstring;
  of a constant, it is unsupported.
* **Import cycles.** Every member of a cycle gets a structure holding the axioms and symbols of
  the whole cycle (the CL theories of the members are equal), extending the cycle's imports from
  outside it; the module docstring lists the other members with their hashes and contributors.
  An import inside a module that points into its own cycle is unsupported.
* **Unsupported** (`emit::Unsupported`, recorded in the `emission` table): a bound name at a
  head (`VariableHead`, higher-order use), a function term at a head (`ComplexHead`), a name used
  both as a term and at a head (`MixedKinds`), a free sequence marker or a name used both on
  sequences and at a fixed arity across imports (`SequenceMarker`), an unresolved import, and any
  module importing an unsupported one.
* **Linter hygiene.** A binder whose name does not occur in its scope (and carries no module
  guard or sort) is written `_x`; deep files whose module name repeats a component
  (`Deep.Magma.Magma`) set `linter.dupNamespace false`.
* Shallow files import only other shallow files (no Mathlib).

## Correspondence emitter (`correspond.rs`)

For each module with both a deep and a shallow translation, `Silmaril/Ontology/Colore/Generated/Correspondence/…/M.lean`
instantiates `Silmaril.Logic.CommonLogic.Correspondence` (`Silmaril/Logic/CommonLogic/Reflect.lean`):

* **Closure.** The emitter replays `Text.collect`/`Text.reach` on the source documents
  (`Closure::collect`, `Closure::reach`, with the deep `library`'s lookup order: the module's own
  importations, then the imported libraries in order), takes the least sufficient `fuel`, and
  lists the closure's axioms in that order (diamonds repeated, at most 1500).
* **Vocabulary.** `inductive Sym` has one constructor `s<i>` per name of the closure (sorted),
  with `Sym.name`, `Sym.ofName` (an `if` chain) and `kind` (`const` for names used as terms). The
  axioms are re-rendered over `Sym` by the deep printer with a renamer (`deep::formula_renamed`).
* **Kernel checks.** `Sym.ofName_name`, `reach`, `collect_eq` and `segregated` are proved by
  `decide +kernel` (decidable equality of syntax is derived in `Reflect.lean`).
* **Structure maps.** `toModel` dispatches on `(symbol, arity)` to the shallow fields; `ofModel`
  sets each symbol field from the shallow model (`M.rel s n (tup [a0, …])`) and each axiom field
  to the corresponding conjunct of `AllHold` (first occurrence); `denote_toModel` is the
  conjunction of the structure's axiom fields; `ofModel_toModel` is `rfl`. These typecheck by
  definitional unfolding of `Formula.Den` because the shallow emitter renders each sentence in
  the shape `Den` unfolds to (right-nested `∧`/`∨`, `∀ x : α, T x → …` for restricted
  quantifiers, `(f a b)` for applications).
* **Unsupported** (emitter `correspond` in the `emission` table): a closure with a `cl-module`,
  a `cl:outdiscourse`, sequence markers, a mixed name, a (name, use) without a shallow field, an
  axiom field set that differs from the closure, or an empty vocabulary.
* The umbrella `Silmaril/Ontology/Colore/Generated/Correspondence.lean` is rewritten on every run: the
  generated modules plus the handwritten `Correspondence/Relations/*.lean`.

## Running

The committed tree is generated from the database built from `vendor/colore/`:

```text
clif-lean db colore.db
clif-lean lean colore.db shallow                 # every vendored module
clif-lean lean colore.db deep --family orderings --family algebra --family between --family interval_meeting
clif-lean lean colore.db correspond --family orderings --family algebra --family between --family interval_meeting
ssh prodigy bash silmaril-work/bin/plean.sh <branch> <≤800 modules…>   # see docs/CommonLogic.md, part C
clif-lean status colore.db build.log             # builds / fails (with the first error)
clif-lean coverage colore.db
sqlite3 colore.db < tools/clif-lean/scripts/emission-tsv.sql > tools/clif-lean/colore-emission.tsv
```

`build.log` is the `[prodigy slot N] building in …: <modules>` line printed by `plean.sh`
followed by the full lake log it names; `status` marks a requested module `builds` unless it or
a transitive import failed. `colore-emission.tsv` has one row per vendored `.clif` file and
emitter (path, emitter, module, status, reason) and one `skipped` row per file without a licence
header.

The ignored tests `emit_colore` and `status_colore` in `tests/emit.rs` predate the database:
they run the emitters over a COLORE checkout with a small stand-in reader
(`tests/emit_support/shim.rs`). They are kept as an independent cross-check of the emitters;
the committed tree and table come from the commands above.

Status at the pinned commit (all generated modules built on prodigy, 2026-10-15): shallow 2373
of 2651 vendored modules emitted and all 2373 build; 278 unsupported (most through imports of
files that do not exist at the pinned commit or are not vendored, e.g.
`most/definitions/most_shape.clif`; the rest are a bound variable or function term at a head, a
name used both as a term and at a head, sequence-marker uses at a fixed arity, and import field
type clashes). Deep: 277 modules (the `orderings`, `algebra`, `between`, `interval_meeting`
families with their import closures) emitted and built, 16 unsupported. No build failures.
