# Lean dependency graphs

The graph stack ports Silmaril's declaration and module graph reader into the
Covalence workspace. It follows Dhruv Makwana's *Exploring the structure of
mathematical theories using graph databases* (Cambridge Part II, 2017): build a
kernel-declaration graph, then query dependency cones and graph structure.

```sh
cargo build -p covalence-lean-graph-cli
./target/debug/lean-graph extract --db g.sqlite --project /path/to/built/project
./target/debug/lean-graph analyze --db g.sqlite
./target/debug/lean-graph serve --db g.sqlite
```

Use `--help` for extraction roots, filters and analysis parameters. Extraction
uses existing compiler artifacts unless a build or revision is explicitly
requested. Semantic decoding currently supports Lean 4.35.0-rc4 only. Treat
semantic artifacts as trusted compiler output until traversal budgets are added.

The path-named crates under `crates/lean/graph/` separate the graph model,
SQLite and fact caches, analyses, sessions, viewer and CLI. Python bindings are
part of the existing `covalence` wheel. Dependencies use the local Covalence
CID, DASL, SQLite and Python facades.

## How `.olean` files refer to their dependencies

Read from the Lean sources at tag `v4.35.0-rc4` (`src/library/module.cpp`,
`src/runtime/compact.cpp`, `src/Lean/Environment.lean`,
`src/Lean/CompactedRegion.lean`, `src/lake/Lake/Build/{Trace,Module}.lean`) and
checked against the files under
`core-comp/.lake/build/lib/lean/Silmaril/Compile/Core/Spec.*`.

- **An `.olean` is a compacted region.** An 88-byte header (`"olean"`, format
  version 2, a flags byte (bit 0: GMP bignums), the Lean version string (33
  bytes), the build githash (40 bytes), `base_addr` (8 bytes)), then a pointer
  to the root object, then Lean objects exactly as in memory (`lean.h`) with
  every pointer an absolute address relative to `base_addr`. The base address is
  derived from the module name's hash, so files are deterministic. Format v3
  (closures, extra sections) is only used by `CompactedRegion.save
  (allowClosures := true)`, never for modules; the reader refuses it.
- **Module-system modules are three chained parts.** For a `module` file,
  `writeModule` saves `X.olean` (exported level), `X.olean.server` (adds
  language-server data) and `X.olean.private` (everything, including private
  declarations and theorem bodies) with *one* compactor. Each part's
  `ModuleData` reuses objects already written to earlier parts, so a pointer in
  `.private` may land in `.server` or `.olean`. The parts' address ranges are
  contiguous: part *i*'s `base_addr` is the first part's plus its offset in the
  compactor's buffer. The reader loads the chain and decodes the last root,
  which is the full `ModuleData`. Non-module files are a single `.olean`.
- **No pointer ever leaves a module's own files.** Modules are saved with no
  dependency regions (`saveModuleDataParts` passes `#[]`), so an `.olean`
  never points into another module's file.
- **Imports are by name only.** `ModuleData.imports : Array Import`, where
  `Import = {module : Name, importAll, isExported, isMeta}` (stored as one
  object field and three `u8` scalars). There is no hash, path or version of
  the imported module in the file; Lean finds `A.B.olean` on the search path
  at load time.
- **References to other modules' declarations are by name.** Expressions
  mention constants by `Name` (`Expr.const n us`, `Expr.proj S i e`), so a
  module's facts are fully determined by its own bytes.
- **Lake's sidecars** (in the same directory):
  - `X.olean.hash`, `X.olean.server.hash`, `X.olean.private.hash`,
    `X.ilean.hash`, `X.ir.hash`, `X.ir.sig.hash`: 16 hex digits, Lake's
    64-bit `Hash.ofByteArray` of the artefact's bytes (a non-cryptographic
    runtime hash mixed with a seed);
  - `X.ilean`: JSON for the language server: every declaration's source ranges
    and the positions of references (`{"decls": {name: [line, col, …]}, …}`);
  - `X.ir` (and `X.ir.sig`, filled by `leanir`): the compiled IR as another
    compacted region (its base address derived from `X.ir`, its root a
    `ModuleData` holding only IR extension entries);
  - `X.trace`: JSON (`schemaVersion` 2025-09-10) with `depHash`, the build
    `log`, the hashes of every output (`o`: the three `.olean` parts, `i`:
    `.ilean`, `r`: `.ir`, `rs`: `.ir.sig`, `c`: the C file), and the tree of
    `inputs` mixed into `depHash`: the source file's hash, the Lean version
    and commit, options (`-DautoImplicit=false`), `isModule`, the module and
    package name, `leanArgs`, libraries, and, per direct import, the trace of
    its transitive imports (`"M transitive imports (public)"`) and of its
    artefacts (`"M:importArts"`).

  So Lake's key is **source-based and transitive**: `depHash` changes when the
  source, the toolchain, the options or anything imported changes, and Lake
  then rebuilds. What lean-graph needs is the converse, an **output-based**
  key: our extraction reads only the module's own files.

### The cache key

Every key is a [BDASL CID](https://dasl.ing/bdasl.html) (`b…`, base32),
computed with covalence (`crates/lean/graph/store/src/keys.rs`), so it names
exactly what it was computed from and any DASL tool can recompute it:

- **part CID**: the raw BLAKE3 CID of one file (`.olean`, `.olean.server`,
  `.olean.private`). A stat cache (`files`: path, size, mtime, CID) avoids
  re-reading unchanged files.
- **content CID** of a module: the DRISL CID of
  `{"parts": [{"ext", "size", "cid"}, …]}` in chain order. The bytes include
  the header, so the Lean version and githash are covered.
- **facts key**: the DRISL CID of `{"schema": "lean-graph/facts", "reader":
  READER_VERSION, "source": "olean", "content": CID}`: the complete input of
  extraction, since no pointer leaves the module. The cache maps it to the
  `postcard`-encoded `ModuleFacts`.
- **closure key**: the DRISL CID of `{"facts": KEY, "imports": [[name, KEY or
  null], …]}` (imports sorted by name): a Merkle hash over the import DAG, like
  Lake's `depHash` but over outputs. It is stored per module for derived
  results that depend on a module's whole dependency cone (cone hashes, deep
  `lcm1` hashes).
- A rerun re-extracts exactly the modules whose facts key changed, and the
  database rewrites only those modules' rows, keeping the declaration ids of
  the names they still define, so edges into them and stored scores stay
  valid.

**One cache for every project and commit.** The facts cache depends only on
what was read (the bytes, the reader version, the source kind), never on the
project, commit or database. Its default location is per user
(`$LEAN_GRAPH_CACHE`, else `$XDG_CACHE_HOME/lean-graph`, else
`~/.cache/lean-graph`), so an `.olean` that is byte-identical between two
commits, or two projects on the same toolchain and dependencies, is decoded
once. `extract` reports the hit rate (`cache_hits / (cache_hits + decoded)`;
it is also stored in `runs.stats`). Reading a second commit of a small
project after the first took 1 decode for 2,547 modules (the toolchain's
2,546 came from the cache).

Lake's `.olean.hash` could replace our BLAKE3 of the file as the part hash,
since it is a hash of the same bytes. It is not used, because it is 64-bit,
non-cryptographic and written by another tool. The stat cache already makes
warm runs free.

**Covalence CAS.** `cache::Blobs` (get/put by facts key) is the plug-in point
for a covalence store: "`kv`: facts key → blob CID; `cas`: blob CID → facts
blob" (`covalence-cas-trait`, `covalence-kv-trait`) would deduplicate facts
across machines too. The directory store is enough for one machine.

## Projects and commits

`lean-graph extract --project DIR [--rev REV]` reads any Lake project
(`crates/lean/graph/store/src/project.rs`):

1. With `--rev`, it makes (or reuses) a detached `git worktree` of the
   project at that commit, under `CACHE/worktrees/<project>-<commit>`
   (`--worktrees DIR` to choose). Without `--rev`, it reads the checkout as
   it is and records its `HEAD` and whether it is dirty.
2. It reads `lean-toolchain` and refuses, before building anything, a
   toolchain whose `.olean` layout the reader has not been checked against
   (`an explicit future layout profile` overrides; every layout decoder still checks
   tags and field counts). `extract` also checks each root's file headers.
3. It builds the `.olean` files, niced, **only in worktrees it made**
   (`--build` to build a checkout given without `--rev`, `--no-build` never):
   `lake exe cache get` first when the project depends on Mathlib (Mathlib's
   prebuilt `.olean` files), then `lake build`.
4. The search path is the project's `.lake/build/lib/lean`, each package's,
   and the toolchain's `lib/lean` (from elan).

The database records the provenance in `meta`: `project`, `project_path`,
`project_dir`, `commit`, `dirty`, `toolchain`, `lean_versions` (from the file
headers), `roots`, `source` and `extracted_at`; `lean-graph info` prints it,
and the viewer shows the project and commit.

**One graph per database.** A database holds one extraction: extracting
another commit into it updates it to that commit (incrementally). Keep one
database per commit to compare them; the shared facts cache makes each one
cheap. Several versions in one database are future work (see *Future work*).

## The reader (`covalence-lean-olean`)

- `format`: header parsing, version gating (`SUPPORTED_FORMAT_VERSIONS`), the
  chained address space (`Heap`).
- `object`: views of `lean.h` objects. Constructors have object fields, then
  scalars; there are also arrays, scalar arrays, strings and GMP bignums. Every
  accessor checks bounds and tags.
- `layout`: the version-specific part. It checks the Lean version against
  `SUPPORTED_LEAN_VERSIONS` (set `an explicit future layout profile` to try others) and
  decodes the data types:
  - `Name`: `anonymous` = box 0; `str`/`num` are constructors with a cached hash;
  - `Level`: `zero` is sometimes boxed, when built by the C++ kernel;
  - `Expr`: 12 constructors, each with a `u64` `Expr.Data` cache; binders also
    have a `u8` `BinderInfo` after it;
  - `ConstantInfo` and its `*Val`s: `toConstantVal` is the first object field;
    enums such as `DefinitionSafety` and `QuotKind` are `u8` scalars, and
    `ReducibilityHints` is boxed or a constructor with a `u32`;
  - `Import`, `ModuleData`.

  Each decoder checks constructor tags and field counts and reports the
  object's address on a mismatch.
- `expr`: one memoised post-order walk per constant over the expression DAG,
  memoised by object address, so each distinct node is visited once per walk.
  It returns the constants used (exactly `Expr.getUsedConstants`: `const` names
  and `proj` structure names), the `lcm1` hash, the DAG size (distinct
  objects), the tree size (memoised counting: `1 + Σ children`, so a shared
  subterm counts at every occurrence, saturating at 2⁶⁴ − 1) and the depth.
  Tree sizes and depths are memoised by address for the whole module, since
  they do not depend on the constant.
- `entries`: a generic printer for extension entries, and decoders for
  `instanceExtension`, `classExtension`, `structureExt` (with parents),
  `projectionFnInfoExt`, the matcher extension, `noncomputableExt`, `auxRecExt`,
  `noConfusionExt`, `extraModUses` and `declRangeExt`.
- `facts`: `ModuleFacts`/`DeclFacts`, the version-independent product.

**`lcm1`, the canonical hash.** This is the shape hash of the inspection design
(§3.2), so statement hashing and freezing can reuse it. It is a BLAKE3 Merkle
hash of an expression up to `≡lcm1`:

- binder names, `mdata` and the `nondep` flag of `let` are dropped;
- binder info is kept;
- universe parameters are replaced by their index in `levelParams`;
- constants are hashed by a structural name hash;
- every node starts with a one-byte tag, and strings and sequences are
  length-prefixed.

The per-constant digest is `BLAKE3("lcm1" ++ u64 #levelParams ++ e)`. The node
table is in `crates/olean/src/expr.rs`. The deep hash, where each constant is
replaced by its own hash over the cone, is not implemented yet; the closure key
is its module-level analogue.

**Validation.** `cargo test -p olean --test crosscheck` runs
`tests/lean/Dump.lean`, which imports modules with
`importModules (loadExts := false)` and prints each constant's name, kind, type
constants and value constants (the recursor rules' right-hand sides, for
recursors) in Lean's own decoding. The reader must print the same lines.

- The default set is 7 modules: `Init.Prelude`, `Init.Core`, two Silmaril
  compiler modules, two Mathlib modules and one Batteries module.
- `LEAN_GRAPH_CROSSCHECK_MODULES=prefix:Mathlib` checks a whole prefix in one
  Lean run, skipping modules with unbuilt imports.

On the core-comp build, every constant of these prefixes agreed exactly
(925,027 constants in total):

| Prefix | Modules | Constants |
|---|---:|---:|
| Mathlib | 8,599 | 585,227 |
| Silmaril | 1,445 | 172,511 |
| Lean | 1,226 | 91,017 |
| Init | 652 | 66,100 |
| Batteries | 192 | 10,172 |

A second test, `sizes_match_lean`, runs `Dump.lean --sizes` and compares
every constant's type and value DAG size (Lean's `Expr.numObjs`), tree size
(`Expr.sizeWithoutSharing`, memoised by pointer) and depth: on the 7 default
modules (4,814 constants) they agree exactly. A third checks the
extension-derived flags on `Init.Prelude`.

## The graph

**Nodes.**

- **Declarations**:
  - `kind`: theorem, def, axiom, opaque, quot, inductive, ctor, recursor, or
    `external` (referenced but defined in no scanned module);
  - `subkind`: instance, class, structure or projection;
  - flags: unsafe, partial, noncomputable, instance, class, structure,
    aux-recursor, matcher, projection;
  - module, source range (lines and columns) and source bytes, `lcm1` type
    and value hashes;
  - sizes of the elaborated type and value (see *Sizes*);
  - `aux` and `parent`, for helpers (see below).
- **Modules**: package, path, keys, size and declaration counts.

**Edges.**

- Declaration to declaration:
  - `type` and `value` uses (separately);
  - `ctor` (inductive → constructor) and `induct` (constructor or recursor →
    inductive);
  - `extends` (structure parents);
  - `instance_of` (instance → class, the head of its type's conclusion);
  - `aux_of` (helper → parent).
- Module level: `imports` (with the public/meta/all flags) and
  `extra_mod_uses` (Lean's record of modules used through notation, tactics or
  attributes).
- `decl-in-module` is the `module` column.

**Homonyms.** Declarations are keyed by (module, name). Two modules that do
not import each other can define the same name: Lean generates equation
lemmas (`f.eq_1`, `f.eq_def`), `congr_simp` lemmas and the like lazily, in
whichever module first needs them, and every executable has a `main` (2,008
names, with 3,614 extra definitions, on the core-comp build; 133 names in
the toolchain alone). Each is its own
declaration, shown as `name@Module` wherever a key is needed (CLI arguments,
exports, the viewer, Python). Since `.olean` files refer to constants by name,
an edge is stored to a name and resolved when the graph is loaded to the
declaration of that name in the source's own module, else in a module it
imports (transitively), else the first. Before this, the store merged
homonyms, which created spurious cycles between unrelated modules.

**Sizes.** For every declaration:

- **source**: lines and bytes of its source range (`declRangeExt`; bytes
  are counted in the `.lean` file, found next to the search-path root:
  `<pkg>/.lake/build/lib/lean` → `<pkg>`, a toolchain's `lib/lean` →
  `src/lean`; unknown when the source is absent);
- **elaborated**: type and value, each as a DAG size (`type_size`,
  `value_size`: distinct expression objects as stored), a tree size
  (`type_tree`, `value_tree`) and a depth (`type_depth`, `value_depth`); a
  recursor's value is its rules (sizes summed, depth maximised);
- **constants**: the distinct constants used by the type and by the value
  (`type_consts`, `value_consts`).

The `blowup` analysis relates them (below).

**Helpers** (`aux.rs`). Matchers, abstracted proofs (`_proof_N`, `_simp_N`,
`_auxLemma`), equation lemmas (`eq_N`, `eq_def`, `_unfold`), constructions
(recursors, `casesOn`, `below`, `brecOn`, `noConfusion`, `injEq`,
`sizeOf_spec`, …), definition and compiler helpers (`_f`, `_unary`,
`_sparseCasesOn`, `_cstage`, deriving helpers such as `instReprX.repr_3`, any
final component starting with `_`), and hygienic names.

- Classification uses extension flags where present, then name patterns.
- A helper's parent is the longest proper prefix of its name that is a
  declaration of the same module.
- 46% of the 1.02M constants scanned are helpers.
- Views fold helpers into their parents by default (`fold = "aux"`); constructors
  can be folded into their inductive too (`"aux+ctors"`). `AUX_VERSION` marks
  rule changes, and `extract` re-derives the stored classification when it
  changes.

**Cones** (`view.rs`).

- The **proof cone** of a root is everything it depends on through any edge.
- The **statement cone** (the reading surface) follows:
  - the root's type only;
  - then, for each declaration reached, its type and (unless it is a
    *subject*) its value and constructors.

  It never enters theorems: by proof irrelevance, which proof a term mentions
  does not change its meaning. *Subjects* are what the statement is about, such
  as the compiler in `compile_sound`: their bodies are not part of the
  specification.
- Both can be cut at a **trusted base** (below): trusted declarations are
  reached but not entered.

## Trusted bases

A trusted base is a set of declarations whose meaning is taken for granted:
"`Real` and Mathlib's analysis mean what we think". Cutting a cone at it
(`view::Cut`, first-class in the model, filters, CLI, viewer and Python)
includes the trusted declarations it reaches, the **frontier**, but does not
enter them, so what remains is what one still has to read and believe.

- **Patterns** (`trust.rs`): `A.B` is a name (or module); `A.*` one more
  component; `A.**` `A` and everything below it (component-wise); `name:`,
  `module:` and `package:` prefixes restrict what is matched. Bare patterns
  match a declaration's name or its module, so `Mathlib.**` trusts every
  declaration of a Mathlib module, and `Real` the declaration `Real`.
- **On the command line**: `--trust PATTERN` (repeatable) and
  `--trust-profile FILE` on `analyze`, `metrics`, `export` and `cone`; in a
  filter, `trust = [...]` cuts the filter's cone.
- **Profiles** (TOML): `trust = [...]`, an optional `name`, and `[libraries]`
  mapping library names to patterns (by default a declaration's library is
  its package). `examples/trust-mathlib-core.toml` trusts Mathlib and the
  toolchain; `examples/trust-core.toml` only the toolchain.

The `trust` analysis computes, for each root and on the raw graph (helpers
counted into their parents), the reading surface **per library**: how much
of the statement is in Silmaril, Mathlib, Batteries or core; each library's
**interface** (its declarations that the cone enters from another library:
what one library's definitions expose to the others, so a library's share is
factored out at the declarations where the surface crosses into it), the
edge counts between libraries, and the same cone cut at the base: what
**remains outside the trusted base**, by library, and the frontier it stops
at. The lists go to `analysis_groups` (`trust_frontier`, `untrusted`).

**Subjects and trusted bases.** Both cut a cone, for opposite reasons. A
*subject* (`--param cones.subjects=[...]`, `--subject`) is what a theorem is
about: in `compile_sound`, the compiler `compile`. Its type is part of the
statement but its body is not, since the theorem is what tells us what the
body does; so the statement cone reads `compile`'s type and stops. A
*trusted* declaration is one whose meaning we assume: neither its type nor
its body is read, and the cone records it on the frontier. For
`compile_sound`, cutting the subject removes the compiler's implementation
from the reading surface (that is the "subjects cut" of the earlier
reports); trusting Mathlib and core then removes the mathematical and
library background, leaving the Silmaril definitions one has to check to
believe the statement. The two compose: `--param trust.subjects=[...]` with
`--trust-profile`.

## Filters

A `Filter` sees the graph and the mask left by the filters before it
(`prepare`), then answers `keep_node` and `keep_edge`. `Selection` applies a
list of filters and builds the folded `View` that analyses run on. The
declarative form, TOML or JSON, has these keys (unknown keys are rejected):

```toml
fold = "aux"                # none | aux | aux+ctors
hide_aux = false            # drop helpers instead of folding them
drop_core = true            # drop Init/Std/Lean/Lake and unscanned (external) declarations
namespaces = ["Silmaril.Compile"]   # user-facing name prefixes (component-wise)
modules = ["Silmaril.Compile"]      # module prefixes
exclude_modules = []
packages = ["silmaril"]
kinds = []                  # theorem, def, inductive, …
roots = ["Silmaril.Compile.Core.Verified.compile_sound"]
cone = "proof"              # proof | statement
reverse = false             # the users of the roots instead
subjects = []               # statement cones do not enter these bodies
trust = []                  # cones reach but do not enter these (see Trusted bases)
edge_kinds = ["type", "value", "ctor"]
```

On the command line: `--filter FILE`, plus `--set 'KEY=VALUE'` overrides in
TOML syntax. **To add a filter:** implement `lean_graph_model::filter::Filter`,
add a field to `Config` if it should be configurable, and push it in
`Config::filters`.

## Analyses

| Name | What | Makwana (2017) |
|---|---|---|
| `size` | counts of declarations by kind and subkind, edges by kind, folded helpers, lines, expression sizes | kinds table |
| `meta` | edge counts between kind pairs | `CALL apoc.meta.graph` |
| `degree` | in/out degree, Gini; the most used | — |
| `pagerank` | PageRank along use edges (load-bearing declarations) | APOC PageRank |
| `betweenness` | Brandes betweenness from sampled sources (`samples`, `seed`) | betweenness (node size) |
| `cones` | statement vs proof cone per root, by kind, lines and modules (`subjects`) | "does it lead to the main theorem" |
| `dominators` | dominator trees of both cones; gateways (`subjects`) | — |
| `chains` | longest dependency chain, height distribution (SCC condensation) | Sugiyama layering |
| `kcore` | core numbers, degeneracy, the innermost core | — |
| `leaves` | leaves, and dead mass outside every root's proof cone, per module | proofs not leading to Feit–Thompson |
| `scc` | declaration SCCs (mutual blocks), module SCCs by import and by use | — |
| `imports` | direct imports that no declaration edge or `extraModUse` needs; imports implied by others | `DEPENDS_ON` vs imports |
| `communities` | Louvain (or `algorithm = "lpa"`) vs modules, folders and namespaces: modularity, NMI, split modules, folder-spanning communities | label propagation, modularity clustering vs modules |
| `duplicates` | equal `lcm1` statements (theorems) and definitions (`min_size`) | — |
| `trust` | reading surface per library relative to a trusted base: interfaces between libraries, what remains outside the base, the frontier (`subjects`, `mode`) | — |
| `blowup` | elaborated vs source size (helpers folded in): tree and DAG nodes per source byte, sharing, depth, the top offenders (`min_bytes`) | — |

Makwana's `DEPENDS_ON` derivation (module edges weighted by declaration edges)
is `export --format modules`, and his Dijkstra query is `lean-graph path A B`.
Closeness centrality, spanning trees, A* and the force-directed layouts are not
reproduced. The viewer draws with Graphviz's `dot`, which is a Sugiyama layout.

Every analysis implements `lean_graph_analyze::Analysis`: a stable `name`, a
`describe` line, `needs_roots`, and `run(&Ctx) -> Output`. `Ctx` holds the
graph, the view, the roots, the trust profile, the analysis's JSON parameters
(`--param analysis.key=VALUE`) and the top-N size. `Output` holds the metrics,
per-declaration and per-module scores, groups and report notes.

**Adding an analysis in Rust: one file, one line.**

1. Write `crates/lean/graph/analyze/src/analyses/my_analysis.rs`:

   ```rust
   use super::*;

   /// What it measures.
   pub struct MyAnalysis;

   impl Analysis for MyAnalysis {
       fn name(&self) -> &'static str { "my_analysis" }
       fn describe(&self) -> &'static str { "one line for `lean-graph analyses`" }
       fn run(&self, ctx: &Ctx) -> Output {
           let v = ctx.view;
           let mut o = Output::default();
           let score: Vec<f64> = (0..v.len() as u32).map(|i| v.succ(i).len() as f64).collect();
           o.metric(self.name(), "max", score.iter().copied().fold(0.0, f64::max));
           o.decl_scores.push(("fanout".into(), (0..v.len()).map(|i| (v.nodes[i], score[i])).collect()));
           o
       }
   }
   ```
2. Add `my_analysis::MyAnalysis,` to the `analyses!` list in
   `analyses/mod.rs`.

`lean-graph analyze --analyses my_analysis` runs it, prints
`METRIC my_analysis.max=…`, stores the scores under `--scope`, and the
viewer's "Top" tab offers `scope:my_analysis.fanout` without changes.

**Adding an analysis in Python: one function.** A function over the
NetworkX graph of a view returns scores and metrics, and
`lean_graph.run_networkx_analysis` stores them in the same tables
(`analysis_results`, `analysis_decl`), so the viewer shows them too
(`examples/python/closeness.py`):

```python
from covalence import lean_graph as lg, networkx as nx
db = lg.open("g.sqlite")
lg.run_networkx_analysis(db, db.view("examples/compiler.toml"), "closeness",
    lambda G: {"scores": {"closeness": nx.closeness_centrality(G.reverse())}}, scope="python")
```

## The metrics contract

- `lean-graph metrics [--filter F] [--analyses a,b] [--roots R] [--param …]`
  prints one `METRIC <analysis>.<metric>=<value>` line per metric on standard
  output, and writes nothing to the database. Integers print without a
  fraction; other values print with at most 6 decimals.
- Metric names are stable: `<analysis>` is the analysis name and `<metric>` is
  fixed by the analysis. For root-specific metrics the root is in the name
  (`cones.<Root_name>.statement_decls`, with `.` replaced by `_`); with a single
  root the unkeyed form (`cones.statement_decls`) is printed too.
- `--summary FILE` writes
  `{"schema": "lean-graph.metrics.v1", "filter": {…}, "analyses": […], "metrics": {name: value}}`.
- `lean-graph analyze` prints the same lines inside its report, appends the
  metrics to `analysis_results` (with the run, scope, parameters and filter),
  and stores per-node scores under `--scope`.

Candidates for piloop metrics (cheap, deterministic, and they move when the
code changes in a meaningful way):

- `cones.statement_decls` / `statement_lines`: the reading surface of a
  milestone; lower is better;
- `cones.proof_decls`: proof mass;
- `leaves.dead_fraction`: the share of code outside every root's cone;
- `duplicates.*_extra`: redundant declarations;
- `imports.implied_fraction`: redundant import edges;
- `communities.nmi_folder` or `modularity_folders`: agreement of folders with
  dependency structure;
- `kcore.degeneracy`: tangle density;
- `chains.longest`: the critical path.

All of these run in under 2 s on Silmaril's 77k-node view once the graph is
loaded (8 s from SQLite for the full 1M-declaration database).

## Storage

**Cache directory** (`--cache`, default per user, see *The cache key*):
`facts/xy/<facts key>.facts` (`xy`: the key's last two characters), one
`postcard` `ModuleFacts` per facts key, written atomically; `worktrees/` for
`--project --rev`.

**SQLite** (`--db`, schema version 3; `meta.schema_version`; an older
database is refused with a message to delete it, and the cache makes the
rebuild cheap):

| Table | Columns |
|---|---|
| `meta` | `key`, `value`: `schema_version`, `aux_version`, and the provenance (`project`, `commit`, `toolchain`, …, see *Projects and commits*) |
| `files` | the stat cache: `path`, `size`, `mtime_ns`, `cid` |
| `names` | `id`, `name`: every name ever seen; ids are stable |
| `modules` | `id`, `name`, `package`, `scanned`, `path`, `source`, `content_cid`, `facts_key`, `closure_key`, `lean_version`, `is_module`, `bytes`, `decls`, `expr_nodes`, `lines`, `src_bytes` |
| `imports` | `src`, `dst` (module ids), `exported`, `meta`, `import_all` |
| `extra_mod_uses` | `module`, `used` |
| `module_ext` | `module`, `ext`, `entries`: environment-extension entry counts |
| `decls` | `id` (declaration id), `name` (name id), `module`; unique (`module`, `name`); `kind`, `subkind`, `flags`, `aux`, `parent` (declaration id), `level_params`, `type_size`, `value_size`, `type_tree`, `value_tree`, `type_depth`, `value_depth`, `type_consts`, `value_consts`, `line`, `col`, `end_line`, `end_col`, `src_bytes`, `hints` (−2 opaque, −1 abbrev, else height), `type_hash`, `value_hash` (`lcm1`, hex) |
| `edges` | `src` (declaration id), `dst` (name id, resolved on load), `kind` (codes in `edge_kinds`) |
| `edge_kinds` | `code`, `name` |
| `runs` | `id`, `started`, `command`, `stats` (JSON: timings, counts, cache hit rate, peak RSS) |
| `analysis_results` | `run`, `scope`, `analysis`, `params`, `filter`, `metric`, `value` |
| `analysis_decl` / `analysis_module` | `scope`, `analysis`, `metric`, `decl` (declaration id) / `module`, `value` |
| `analysis_groups` | `scope`, `analysis`, `kind`, `grp`, `member`, `value` (communities, SCCs, duplicate groups, cone members, trust frontiers, unused imports, meta-graph) |

The views `decl_view` (declarations with names, module, package, parent and
sizes) and `edge_view` (edges by name, with the source's module) are for
ad-hoc SQL.

**Exports** of a filtered, folded view. Node ids are declaration keys
(`name`, or `name@Module` for homonyms); node attributes are `name`, `kind`,
`subkind`, `module`, `package`, `aux`, `members` (folded declarations),
`type_size`/`value_size`, `type_tree`/`value_tree`,
`type_depth`/`value_depth`, `type_consts`/`value_consts`, `lines` and
`src_bytes`:

- `json`: `lean-graph.subgraph.v1`, i.e.
  `{schema, title, nodes: [{id, name, kind, …}], edges: [[from, to, [kinds], weight]]}`,
  where `from`/`to` index `nodes`;
- `node-link`: NetworkX's node-link format
  (`nx.node_link_graph(json.load(f), edges="edges")`), edges with `kinds`,
  `kind` and `weight`;
- `graphml`: the same attributes (`nx.read_graphml` reads it; the Python
  tests check both against `to_networkx`);
- `csv`: Neo4j import headers as in Makwana, `objectId:ID,name,kind:LABEL,module,aux`
  and `:START_ID,:END_ID,weight:int,:TYPE`;
- `sil-graph`: `sil.graph.v1`, with declarations grouped by module;
- `modules`: `DEPENDS_ON` as `sil.graph.v1`;
- `html`: `sil graph`'s static page.

**Other sources.** The pipeline reads facts through
`lean_graph_store::source::Source` (`kind`, `discover`, `facts`). Besides
`.olean` files there is a JSON source (`lean-graph facts --only PREFIX -o
F.json` writes `lean-graph.facts.v1`; `extract --facts F.json` reads it),
which the tests use as a fixture. This is the seam for the `lean4export`
cross-check: a `lean4export` source producing the same `ModuleFacts`, with
its own `kind` (so it never shares cache entries), and
`source::compare_facts` listing per declaration where two sources disagree
(kinds, constants used, sizes).

## Python

The existing Covalence wheel provides `covalence.lean_graph`:

```python
from covalence from covalence import lean_graph as lg
lg.extract("g.sqlite", roots=["project=/path/to/build/lib/lean"])
db = lg.open("g.sqlite")
view = db.view()
results = db.analyze(view, ["pagerank"])
```

Run `./bin/glu build` to build the wheel. NetworkX, NumPy and Arrow are optional
runtime packages for the corresponding conversions.

| Call | What |
|---|---|
| `lg.open(path)` → `Database` | opens a database and loads its graph once |
| `lg.extract(db, facts=…, roots=[…], cache=…)` | as `lean-graph extract` (returns the statistics) |
| `db.view(filter_file, toml=…, **keys)` → `View` | the filter configuration of the CLI: a file, TOML text, keyword overrides (`roots=[…]`, `cone="statement"`, `trust=[…]`, …) |
| `v.nodes()`, `v.edges()` | columns: keys, names, kinds, modules, packages (lists) and sizes (NumPy arrays, or `array.array` without NumPy); edges as row indices, kind bit masks, weights |
| `v.to_networkx(multigraph=False)` / `lg.to_networkx(v)` | an `nx.DiGraph` (edges carry `kinds`, `kind`, `weight`) or `nx.MultiDiGraph` (one edge per kind), node ids = keys, the node columns as attributes |
| `v.to_arrow()` | two `pyarrow.Table`s |
| `v.export("node-link" \| "graphml" \| "json" \| "sil-graph")` | the CLI's exports, as text |
| `db.analyze(v, ["pagerank", …], roots=…, params=…, trust=…, trust_profile=…)` | Rust analyses: `{name: {metrics, decl_scores, module_scores, groups, notes}}`, scores keyed by declaration key |
| `db.cone(*roots, mode=, subjects=, trust=, reverse=)` | cone keys on the raw graph |
| `db.path_between(a, b, view)` | a shortest dependency path |
| `db.decl(key)`, `db.meta()`, `db.counts()` | one declaration; provenance; counts |
| `db.store(scope, analysis, scores=, metrics=, module_scores=, groups=)` | writes results where Rust analyses write theirs; the viewer shows them |
| `lg.run_networkx_analysis(db, v, name, fn, scope=)` | `fn(G)` over the NetworkX graph, stored as above |

The tests (the Covalence Python graph tests) load the fixture into NetworkX
and check the views, exports and analyses against each other: degrees
exactly, PageRank within 10⁻⁷ of `nx.pagerank` (weighted, uniform dangling
mass, as in Rust), node-link and GraphML round trips, cones, paths, trust,
and write-back.

## The viewer

`lean-graph serve --db g.sqlite` loads the graph and serves one page plus a
JSON API (`crates/lean/graph/web/src/api.rs`, listed in `lib.rs`). The page
offers:

- search a declaration; see its details, sizes, homonyms, stored scores,
  uses and users;
- draw its statement or proof cone, or its reverse cone, with toggles for
  folding helpers, core declarations, type and value edges, subjects whose
  bodies are cut, and a trusted base (drawn dashed, not entered);
- top-N tables of any stored score (`scope:analysis.metric`), including
  those written from Python;
- a module map at any prefix and depth, coloured by majority community, with
  import edges;
- the latest stored metrics, and the project and commit.

Drawing uses `sil graph`'s `GraphView`, which loads Graphviz-WASM from
jsDelivr, as `sil graph`'s pages do. Cones larger than `max` nodes are drawn
breadth-first from the root, and their size per module is listed. `--assets
DIR` serves edited `app*` files without rebuilding. The page's logic is in
`app-core.js` (pure functions) and `app.js` (DOM).

**Headless tests** (no browser): `node --test crates/lean/graph/web/tests/viewer.test.js`
checks `app-core.js`; with `LEAN_GRAPH_BIN=target/debug/lean-graph` it also
builds a database from the fixture, starts `lean-graph serve`, checks the
API, converts a cone to DOT with `sil graph`'s `dot.js`, and runs the real
`app.js` against the server under a DOM stub (with `GraphView` replaced by a
recorder), checking that it draws the requested cone. Layout, styling and
interaction still need a look in a browser.

**Validation.** `./bin/glu ci` builds and tests the Rust workspace and the
Covalence Python wheel. Viewer JavaScript tests can be run separately with
`node --test crates/lean/graph/web/tests/viewer.test.js`.

## Performance

Measured on the core-comp build: 13,147 modules, 10.5 GB of `.olean` parts
(Mathlib, Silmaril, Lean core, Batteries, Aesop, CSLib, …), 12 cores, all
threads, `nice`d, while other jobs ran.

| Run | Wall | Peak RSS |
|---|---:|---:|
| cold (empty cache and database) | 129 s: discover and hash 2 s, decode and measure sources 31 s, SQLite 95 s | 4.1 GB |
| warm cache, new database | 72 s (from the cache 0.5 s, SQLite 69 s) | 3.6 GB |
| warm, nothing changed | 0.6 s | 79 MB |
| a second commit of a small project (2,547 modules, 1 changed) | decode 0.5 s, SQLite 34 s (a new database) | 0.9 GB |
| load graph (1.02M declarations, 39.2M edges) | 10 s | 1.7 GB |
| all 16 analyses, Silmaril view (80k nodes, 1.6M edges) | 3 s (+10 s load) | 1.9 GB |
| all analyses, Mathlib view (343k nodes, 8.8M edges) | 45–65 s (Louvain 40–60 s, single-threaded) | 2.0 GB |

The output is 1.02M declarations (12,722 modules with sources found) and
39.2M edges, a 2.3 GB database and a 410 MB cache. Makwana's Coq standard
library (31k nodes, 850k edges) took 98 s to translate.

## Limitations

- **Not implemented yet:**
  - the `lean4export` source and cross-check (the `Source` seam and
    `compare_facts` are in place);
  - deep (cone) `lcm1` hashes;
  - `implemented_by` and `extern` edges;
  - closeness centrality (in Rust; see `examples/python/closeness.py`),
    exact betweenness on large views, Leiden;
  - embeddings (the `tools/lean-graph-reports` branch experiments with them);
  - Neo4j and Parquet exports;
  - streaming the bulk load (it holds all facts in memory).
- **Reader support.** Only Lean `4.35.0-rc4` layouts have been checked.
  Header format v3 is refused, and `--project` refuses other toolchains up
  front.
- **Viewer.** Checked headlessly (see *The viewer*); no browser was available
  to look at the layout.

## Future work: several versions in one database

Today a database holds one graph (one project at one commit). Showing how
dependency graphs change over time, with diffs between commits, needs
several. Two representations fit the current design:

- **Version-stamped rows**: `decls`, `edges`, `imports` gain a validity
  interval (`from_commit`, `to_commit` as indices into a `commits` table); an
  extraction closes the rows of changed modules and opens new ones, so a diff
  is the rows opened or closed between two commits. Cheap when little
  changes, but every query needs the stamp.
- **Per-commit graphs over shared facts**: a `commits` table and a
  `commit_modules(commit, module, facts_key)` table; declaration and edge
  rows are stored once per *facts key* (content-addressed, as the cache
  already is), and a commit's graph is the union of its modules' rows. A diff
  is the modules whose facts key changed, then declarations by `lcm1` hash.
  This deduplicates naturally across commits and projects, and matches the
  closure keys (unchanged closure key ⇒ unchanged cone).

The second is the better fit: the facts cache is already keyed this way, and
loading a commit stays one pass. Diffs would then be an analysis over two
graphs (added, removed and changed declarations; reading-surface deltas per
root).

### Randomness in sampled analyses

Analysis contexts borrow a caller-owned `RngCore` through Covalence's randomness
facade. Analyses consume this stream; they do not choose a generator or seed.
Betweenness samples sources uniformly with replacement using bounded sampling.

The session API used by the CLI and Python creates an independent `StdRng` for
each analysis from its unsigned 64-bit `seed` parameter (default 1). Zero is a
valid seed. This keeps a sampled analysis independent of other selected analyses.
These samples differ from the imported xorshift implementation. Reproduction
requires the same graph/view ordering, parameters and generator implementation;
`StdRng` does not promise identical output across dependency versions.

Rust callers can instead use `Session::analyze_view_with_rng`, or construct a
`Ctx` directly, to select another generator or replay saved RNG state. An injected
session stream is shared in analysis order and overrides per-analysis seed
parameters. Choose and version a stable generator explicitly when cache replay
must survive dependency upgrades; a seed alone is not a sufficient cache key.
