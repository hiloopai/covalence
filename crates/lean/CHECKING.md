# Lean checking, exports and distributed execution

Covalence separates artifact decoding, declaration dependencies and kernel
checking. A successful `.olean` decode establishes a representation; a CID
establishes bytes; neither establishes that a declaration follows from its
axioms. A graph analysis is not a checker.

## What nanoda supplies

The investigation uses nanoda_lib 0.4.30 at commit
`d0a02cc5defadd683f62f9d078f41688314fa31f`:
[repository](https://github.com/ammkrn/nanoda_lib),
[configuration and export loading](https://github.com/ammkrn/nanoda_lib/blob/d0a02cc5defadd683f62f9d078f41688314fa31f/src/util.rs),
[parser](https://github.com/ammkrn/nanoda_lib/blob/d0a02cc5defadd683f62f9d078f41688314fa31f/src/parser.rs),
[type checker](https://github.com/ammkrn/nanoda_lib/blob/d0a02cc5defadd683f62f9d078f41688314fa31f/src/tc.rs).

Nanoda is an independent Lean kernel checker. It reads lean4export's JSON-lines
format, not `.olean` memory images or Lean source. This revision accepts format
versions >=3.1.0 and <3.2.0. Its configuration controls permitted axioms,
natural-number and string extensions, and checker threads. Its executable takes
a configuration JSON path and parses and checks the complete export.
`check_all_declars` returns `()` and uses assertions/panics for some invalid
inputs. Therefore an in-process `Result<bool>` wrapper would misrepresent its
failure contract. Covalence initially invokes a separately pinned executable,
waits with a deadline, and distinguishes successful completion, unsupported
requests, execution failure and timeout. Nonzero exits are not classified as
proof rejections. This also avoids coupling Covalence's internal term types to
nanoda's arenas, hashes or lifetime parameters.

The caller supplies backend identity and must verify/pin the executable itself.
The adapter clears the child's environment, gives it a private working directory,
and kills and reaps the direct child on timeout. The executable reads an
adapter-generated configuration and export file. The pinned NDJSON parser reads
events from that stream and has no import or file resolution step. The child
runs with the caller's filesystem and network permissions. Deploy it under OS
isolation and resource limits when checking hostile inputs. Diagnostics are
discarded to avoid pipe deadlock and uncontrolled log capture.

## The API boundary

`covalence-lean-export::Export` accepts Lean-NDJSON or generated JSON events and
exposes table references by domain. Its checks cover format version, event tag,
table sequence and backwards references. This is not exhaustive semantic or
scalar-field validation: the checker remains responsible for the complete
kernel input. Duplicate JSON keys and configured input budgets are rejected.

`covalence-lean-check::Checker` receives an export, explicit axiom/extension
policy and deadline. Its identity belongs in a receipt. `Outcome` has separate
accepted, rejected, declined, failed and timed-out cases. A future Covalence
kernel can implement this trait without depending on nanoda or its transport.
Nanoda preflight rejects any exported axiom without a matching closure-bound
approval before launching the child. Derive approvals with
`AllowedAxiom::from_trusted_export` using an export whose provenance and axiom
statements the caller trusts. The closure CID binds the axiom event and all
transitively referenced declarations, including opaque values, mutual inductive
bundles and the quotient kernel declarations. Table numbering is immaterial.
Duplicate or ambiguous names, unresolved closure references and unsafe axiom
flags fail closed. Only verified names are forwarded to nanoda. Literal
extensions with a nonempty set of verified axioms are currently declined because
their implicit kernel dependencies are outside this closure format.

The native process adapter is behind the `nanoda` feature; disabling defaults
keeps process and temporary-file dependencies out of an in-process or Wasm
checker. A Wasm accelerator must bind its module bytes, ABI and host-function
policy into backend identity and task keys. Execution speed does not change
which worker receipts the caller trusts.
A future DAG-native backend should get a resolved environment through a new
adapter or capability-specific interface rather than forcing every backend to
consume a file or pretending nanoda supports incremental/distributed checking.

No general theorem-prover expression API is frozen here. Keep Lean-specific
names, universe constraints, reducibility, quotient primitives and inductive
rules explicit. Generalize storage, process supervision and receipts after a
second prover demonstrates which abstractions survive.

## A content-addressed export

The format reference is lean4export at
`df81913eee5519d5a88ae5b0fd701b5298cc29ab`:
[Lean-NDJSON 3.1.0](https://github.com/leanprover/lean4export/blob/df81913eee5519d5a88ae5b0fd701b5298cc29ab/format_ndjson.md).
Names, universes and expressions have separate integer tables. Anonymous name
and zero universe are implicit. All ordinary references point backwards.
Declarations include definitions, theorems, axioms, opaque constants, quotient
primitives and **atomic mutual inductive bundles** with constructors and
recursors. Exported bodies and universe parameters matter, not just names and
types. Metadata includes exporter, Lean version and build identity.

The experimental `covalence.lean.event.v1` DRISL node removes its stream-local ID
and replaces typed references with real CID links. Explicit nodes represent the
implicit name and universe. `covalence.lean.export.v1` records event order and
domains. The portable decoder checks block CIDs and canonical reconstruction;
wrong-domain links, missing dependencies and altered blocks are rejected.
Metadata maps stay maps, including literal `$link` keys. The same term node can
be shared across exports; manifest metadata and event order still affect the
export CID. Re-emission preserves event meaning and JSON values, not whitespace
or original field order. Integer values beyond signed 64-bit are currently
rejected by DAG encoding; natural literals are decimal strings.

Python's `covalence.lean.put_export/get_export` store and retrieve these blocks
through the ordinary CAS, with checked reads and byte/block budgets. The Rust
builder also exposes encoded values for any store. This is storage and transport;
there is no distributed checker or network consensus protocol in this branch.

## Producing events from `.olean`

The semantic reader now supplies constants, expression layouts, dependency facts,
source ranges and extension entries for Lean 4.35.0-rc4. The envelope reader
supports more historical headers; that does not make their payload layouts
compatible. Modern module parts form a single address space and must be read as
an ordered artifact bundle. `.olean` facts describe local declarations; import
names identify the additional modules needed for a complete environment.

A correct producer must preserve structural `Name.str` versus `Name.num`, big
natural literals, universe parameter order, binder information, metadata,
reducibility hints, unsafe/partial flags, opaque bodies and mutual inductive
membership. The graph reader's flattened display names and `lcm1` shape hashes
are deliberately lossy and cannot be used to regenerate checker input.

A complete `.olean`-to-NDJSON producer is **not implemented**. The next adapter
should walk raw runtime values into the same events, assign dependency-ordered
IDs, group mutual inductives, resolve imports by pinned artifact manifests, and
cross-check generated streams against lean4export and nanoda. Unsupported
layouts or constants must fail explicitly. The existing graph-fact decoder is a
useful layout reference, not a substitute for this producer.

## Distributed checking and caching

A portable checking task needs a canonical subject bundle, complete environment
closure, policy, kernel semantic profile, backend identity and requested claims.
Its key should be the CID of that task manifest. A receipt records the exact
inputs and successful invocation; it is trusted only under an explicit worker
attestation policy or after local replay. A signed receipt still does not prove
the underlying checker is correct. Decentralization needs a stated trust model.

Schedule declaration bundles in dependency order. Do not split a mutual
inductive group. Type references alone are insufficient: definitional equality
may unfold reducible bodies, and kernel checking needs universe and inductive
context. Start with complete exported environments for nanoda. Incremental
check tasks require either an environment snapshot the backend can validate or
an implementation whose API explicitly imports checked declarations. Nanoda's
current complete-export API provides neither portable verified snapshots nor a
proof-certificate protocol.

Separate caches for raw artifacts, decoded facts, resolved environments and
checking results. Bind each to reader/schema/semantic versions and policy as
appropriate. Graph caches use derivation keys indexed to content CIDs; the
`CasBlobs` adapter makes that distinction explicit. Its mutable index is an
input-to-result assertion and needs the same trust policy as other derived data.
Lake replacement and build hermeticity are discussed in [the Lake investigation](olean/LEAN.md).

## Project graph analysis

The port retains the Makwana-style stack: typed declaration edges, import graph,
SCCs, degree, PageRank, k-core, centrality, communities, dominators, dependency
cones, trusted bases, duplicate shapes, sizes and incremental SQLite extraction.
`Source` separates extraction from graph storage. `JsonSource` accepts the
existing versioned facts interchange; future formats can implement that seam.

NDJSON's dependency extractor preserves structural names and has an explicit
expression-visit budget. It does not invent module ownership or source ranges
that NDJSON lacks. To unify this with the existing graph database, add an
ownership manifest and an explicit facts profile with unavailable metrics;
zero-filled fake shape hashes would corrupt duplicate detection. `.olean`
extension facts such as instances and module uses have no direct NDJSON analogue.
