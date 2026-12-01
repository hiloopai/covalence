# Lean API boundaries and migration

Source construction, source parsing and elaborated proof objects need different
representations. A single representation would either discard Lean extensions
or make simple source generation depend on Lean's runtime and kernel.

## Constructing source

`covalence-proof-ir` owns a small typed module/term vocabulary and a `Backend`
trait. `covalence-lean-emit` implements that trait, validates name components,
escapes literals and bounds rendering. It returns source text; the caller owns
filesystem writes, compilation and caching. No arbitrary raw-source term exists.
The assertion compiler now exposes parsing, a typed domain AST, and lowering to
this IR separately from its CLI and printer. RefinedC consumes the assertion
library instead of including another executable's source.

This is the initial “nice source” subset, not an AST of all Lean. Higher-order
binders, universes, pattern matching, structures, tactics and extensible commands
are not yet represented. Add a Lean-specific typed syntax layer for those
constructs rather than passing source snippets through the shared term type.
Lowering from a language-specific AST should select a logical library profile;
printing should only select syntax. The current assertion profile explicitly
names Silmaril's integer assertion library. A Rocq/HOL backend needs a corresponding
library mapping and correctness arguments; changing punctuation is insufficient.

Migration status:

| Frontend | Structured stages | Remaining source generation |
| --- | --- | --- |
| ACSL/CN assertions | typed arithmetic/formulas → construction module → backend | none in library lowering |
| RefinedC annotations | parser → assertion AST → shared term backend | contract records and whole-file templates; owned-memory profiles |
| WebAssembly | Wasm module → Lean emitter | existing target-specific string printer; shared string escaping and checked namespace emission |
| CLIF | parsed CLIF → deep/shallow emitter | existing target-specific string printers; deep string escaping shared |
| CASL/Haskell Core | upstream skeleton frontends | not implemented end-to-end compilers |

The templates are transitional implementation debt, not a public raw-source
escape hatch in the construction IR. RefinedC still reparses some normalized
annotation expressions and returns string errors. Those are additional migration
boundaries. Parser and lowering recursion are not protected by renderer budgets.

## Reading source and custom syntax

`covalence-lean-source` currently has a handwritten lexer, header reader and
column-zero declaration outline. They are estimates. They cannot reliably handle
all quoted names, arbitrary indentation, commands introduced by macros, custom
syntax categories or generated declarations. They must not establish proof
validity or exact dependencies.

`source::syntax` supplies a separate arena representation for parser output:
original text, UTF-8 byte spans, atoms, identifiers, missing nodes, and nodes
with open-ended syntax-kind labels and ordered child IDs. The arena validates
indices and spans without a recursive tree walk. Unknown syntax kinds retain
their children and exact source, and synthetic nodes can lack spans. Labels and
identifier spellings are data, not source to interpolate. This representation
is deliberately disjoint from construction terms. There is no automatic
opaque-node-to-source-emitter conversion.

The `syntax::Parser` interface is for a backend configured with a Lean version
and imported environment. **No exact Lean parser bridge is implemented yet.**
Such a bridge should run Lean's parser and export its `Syntax` nodes after
loading imported parser extensions. Lean can extend syntax through `syntax`,
notation, macros and elaborators; commands earlier in the same file can change
how later input is parsed. A faithful implementation must therefore process
commands in environment order, not independently split a file into lines.
Parsing does not resolve names or execute elaboration. Macro-expanded syntax,
resolved constants and resulting declarations are separate observations.

Preserve a custom node unless an adapter explicitly recognizes its syntax kind.
An adapter may lower recognized syntax to a typed Lean AST; unsupported syntax
must remain opaque or return an explicit capability error. Macro elaboration can
run user code, so its execution policy belongs to the process adapter. Exact
source edits also need parser diagnostics, trivia ownership and source mappings;
the arena alone is not a complete editing or formatting service.

## Discovery and definition graphs

`covalence-proof-inspect::Provider` separates unit enumeration from inspection.
Unit and symbol identities are provider-owned types, separate from labels and
paths. Dependency endpoints distinguish units from symbols; roles distinguish
imports, type references, proof/body references and syntax support. Reports state
source-estimate versus elaborated evidence and separate declaration/dependency
coverage. Elaborated evidence does not imply independent kernel verification.

The first adapter is `source::discover::Catalog`, an immutable, caller-supplied
source snapshot. Disk and CAS loaders can both supply text. It reports approximate
outlines and unambiguous imports between catalog units. Missing/ambiguous imports,
custom syntax and resolved declaration references are not reported, so coverage
is always partial. This is a concrete common discovery API, not a replacement
for the semantic graph scanner. Snapshot-local IDs must not be reused as global
content identities or carried into a changed catalog.

The existing Silmaril graph path is more specialized:

1. `graph/store::scan::discover` walks `.olean` search roots; first root wins.
   It associates optional source paths and artifact families. This path is still
   tied to disk layout, and scan errors can currently be skipped.
2. The version-specific `.olean` decoder reads elaborated declarations and
   references. Lean-NDJSON has its own dependency extractor. These are not yet
   adapters to the common inspection trait.
3. `graph/model` is independent of `.olean` decoding and SQLite. Its dense IDs,
   declaration classes and type/value edges feed filters, graph algorithms,
   exporters and the viewer. The session layer still opens a SQLite store.

Do not coerce source token mentions into exact type/value edges or classify syntax
extensions as kernel constants. The next adapters should project semantic readers
into inspection reports while preserving Lean-specific kind metadata and artifact
provenance. Then graph ingestion can accept those reports independently of disk
scanning. Existing algorithms should consume graph views; provider adapters own
backend-specific declaration classes. The imported graph model and Python APIs
have not yet been generalized to arbitrary theorem provers.

## Content addressing and reproducibility

A discovery snapshot must eventually pin source/artifact content identities,
Lean version, options, imported environment and adapter version. A name or path
alone is not a cache key. Distinguish input identity from emitted source identity,
compiled-artifact identity, graph identity and checker-policy/result identity.
Syntax extension dependencies affect parsing and elaboration caches even when
they disappear from final kernel expressions. The new inspection keys are opaque
snapshot keys; they do not themselves implement those cache manifests.
