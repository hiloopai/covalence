# Bytes and authenticated list segments

This untrusted library defines `Byte = {n : Nat | n < exp 2 8}` with the closed
predicate `λn. zero?(sub (exp 2 8) n) = false`. `prove_subtype` first checks the
zero witness, then derives the existing conservative subtype's two exact laws.
The descriptor, opaque Byte type, abs/rep declarations, `Bytes = List Byte` and
instantiated list operators have precomputed special CIDs with canonical Value
hash assertion tests. Naming their CIDs is never a nonemptiness proof.
The descriptor's predicate and witness are independently alpha-normalized;
bound display names do not affect identity, and free typed variables remain exact.

`byte_literal(u8)` is the ordinary checked application `abs(nat(value))`.
`try_byte_literal` and `try_bytes_literal` reject every input at least 256.
The logical abs function is total but its behavior outside the subtype is not
modulo conversion; only members have `rep(abs n) = n`.

The packed representation is `tm#bytes {abs, value: DASL Bytes}`. Its explicit
closed interpretation has type `Nat -> Byte`, and the result has type `List
Byte`. Length and indexing keep the payload packed; compatible concatenations
produce another packed payload. `packedExpand` emits a checked equality with
the homogeneous finite list `[abs(nat(b0)), ...]`, subject to the work and output
budgets. This generic packed view introduces no subtype axiom. Length, cat and
other universal list laws apply to Byte with checked type instantiation.
Indexing is zero-based; out-of-bounds logical reduction fails and grants no
theorem. Rust callers receive a checking error. Debug JSON preserves unpadded
`$bytes` encoding.

`storage::leaf` stores typed term Values in one DASL list; `storage::node` stores
ordered links to segment artifacts. Every artifact is tagged. A `SegmentCid`
addresses storage rather than the mathematical list, and its CID generally
differs from the loaded term CID. The explicit `Loader::load` boundary hashes
every fetched byte string, checks strict fields and exact element types, calls
the checked term decoder for each leaf and the final compact list, and computes
lengths itself. A list of ordinary links never becomes a list of their referents.
Nested lists retain their mathematical element types and element order. Tree
shape, balance and repeated sharing affect storage costs, not sequence meaning.

Loading defaults to depth 64, 100,000 segment visits, 1,000,000 output elements,
16 MiB per block and 64 MiB fetched bytes. The decoded cache retains at most
64 MiB of encoded blocks; host container overhead is additional. Output budgets
also apply to repeated cached subtrees. The active-path guard rejects cycles
independently of hashing; a true content-addressed cycle would require a hash
fixed point/collision. Missing or corrupt data, incorrect types, malformed
fields and exhausted budgets return errors without constructing a theorem.
No claimed lengths or ranges are trusted. Fresh loaders and explicit `clear`
support session quotas; a cache-only result still goes through the checked
term decoder before returning.

The inspector pins storage root
`bafyr4idrl365l6572gbmoc4i25anejbjdry4kuz3pib7xgi5hveqxghu6m` and mathematical
term `bafyr4iazzfa7ecdk5ytr2xdwt6dcnwcfzzfl3v7l3dygrvu6anqge4jvsa` for ordered
segments `[1,2]`, `[3]`, `[1,2]`. A differently nested tree loads to the same
mathematical term. Loading materializes a compact flat DASL list in linear
output size; lazy range queries and balanced storage construction remain later
optimizations. Nested mathematical segment lists can then use checked flatten
computation and the universally proved flatten laws.

Offline identity regeneration is explicit:

```sh
cargo run --offline -p covalence-math-bytes --example regenerate_special
cargo run --offline -p covalence-math-bytes --example inspect
```
