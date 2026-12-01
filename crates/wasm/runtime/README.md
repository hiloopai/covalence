# Checked component results

`run_component` preserves the single-certificate `proof.run` ABI.
`run_component_many` uses `proof.run-many`, returning WIT records
`{name: string, proof: string}`. Every name is validated, duplicate names are
rejected, and every CID is authenticated/replayed before a checked result set
is exposed. Empty sets, malformed CIDs, missing dependencies, judgment CIDs,
term CIDs and partial proof failures do not produce a checked index.

`CheckedProofs` holds a sorted name-to-receipt map and an authenticated DASL
`vc.cov.proofs#index` CID. Each entry explicitly identifies its proof and
judgment CIDs. `replay_named_index` replays every certificate and checks the
claimed judgment address; it never treats the stored map as theorem authority.
`named_certificate_bundle` transfers all theorem entries and dependencies in
stable order for fresh-store replay. Opaque nominal type names do not require
content blocks. Opaque operator CIDs in checked type applications are names too;
the ordered type arguments remain part of the traversed syntax. Successfully
authenticated available `vc.cov.def#typedef` operator descriptors are included,
along with the complete inferred judgments' constant declarations and bodies.
Missing, corrupt or unrelated optional operator data does not invalidate an
opaque name. Required proof/constant/body links always authenticate or fail.
Proof, judgment, component and index CIDs are separate domains.

The `typedefs` guest mode proves sixteen full laws: unary and two-parameter copy
types; a third predicate-only parameter with a fourth witness-only type; and
merged, nested and staged type instantiations. Its Rust writer is shared with
native execution. Fresh replay checks all nonemptiness dependencies before
reconstructing the descriptor and abstraction/representation declarations.
Those generated blocks are transferable syntax; importing them alone establishes
no law. In particular, independently decoding an abstraction term still needs
its authenticated scheme declaration.

The `totalized` guest mode shares the native Rust userspace wrapper. Given a
closed `P:S -> Bool`, it writes an ordinary proof of
`T_P (epsilon P)`, where `T_P x = P x or not(exists y. P y)`, then invokes the
same standard typedef rule. Its input includes no caller proof or emptiness
decision. The result set includes the original typedef laws, quantified image
and projection laws, exact empty/inhabited contexts, function composite
identities, and pointwise `P x -> rep(abs x) = x`. Empty, true, proper Bool and
hidden-parameter generic predicates have separate nominal identities. The
library also exports merged, nested and staged type instantiations. A proper
inhabited predicate keeps its guarded representation law; the empty context
gives global representation identity. The stored result index and descriptor
are data until ordinary certificate replay succeeds.

Regenerate the reviewable totalized index with
`cargo run -p covalence-wasm-runtime --example totalized_index`, or give an
explicit WASM fuel argument after `--` to execute the actual guest. Tests compare
every full context and conclusion, proof CID, judgment CID and index between
native and actual `hol.wasm` execution, then replay the complete bundle in a
fresh CAS. Missing witness certificates or authenticated predicate bodies,
foreign replacement bytes, forged success indexes and exhausted execution
budgets fail without supplying theorem authority.

Bundle collection rejects active dependency cycles, shares the session's decode
node/depth budgets across all traversed syntax, and uses its proof depth/node
bounds for linked blocks and optional operator probes. Repeated operator names
are probed once. Total authenticated encoded reads, including optional probes,
are capped at 64 MiB; debug JSON and host container overhead are additional.
An export limit failure
does not change theorem meaning or remove already checked host results.

`ComponentLimits` makes fuel, memory and result-count budgets explicit. Defaults
are 10 million execution fuel, 64 MiB per guest linear memory (at most four),
16 MiB per canonical ABI
transfer, and 256 results; the standard multi-proof
runner uses 100 million fuel for the HOL examples and one billion for the
`lists` induction and `totalized` proof libraries. The smaller profile exhausts
during the List library's Nat basis; the 125-result totalized library exhausts
both 100 million and 500 million profiles while writing its certificates.
Explicit profile variants remain available. These budgets are execution limits,
not mathematical assumptions. Limits/traps preserve prior checked host state
and supply no logical evidence.

Run components from untrusted sources in a process with its own CPU and memory
limits. Wasmtime fuel covers guest execution. The native kernel runs host
calls, including replay, type instantiation and judgment serialization, in
the caller's process. Decode limits count input syntax, and the reduction
and proof budgets cover specific operations. Judgment reporting checks expanded syntax, payload size, and
container depth before allocating the canonical value. The session owner also controls the lifetime
and retained size of the CAS and theorem cache.

The transfer budget is Wasmtime hostcall fuel, separate from WASM execution
fuel. Owned lifting charges list storage and each string slice before copying,
so repeated overlapping guest pointers cannot amplify host allocations without
spending that budget. Copies complete before the component's automatic
post-return cleanup can free or overwrite its returned memory.
