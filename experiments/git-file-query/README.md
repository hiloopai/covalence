# Bounded Git file score

This local pilot scores file occurrences, not distinct blobs. The v1 guest
returns twice the number of LF bytes in the first 64 bytes of the blob, plus
one when the basename starts with ASCII `e`. It receives a raw Git path and
its length and the prefix and its length. The rest of the file, the commit,
and the entry mode are not exposed. Symlink occurrences use the link's Git
blob bytes, not bytes read by following a link.

On a miss, the host instantiates the fixed, import-free module on a fresh
zeroed page with 80,000 Wasmtime instructions of fuel. It writes the two byte
strings at fixed offsets. The cache belongs to this evaluator only: it is
not shared across modules, runtime configurations, fuel limits, invocations,
or repositories. It keys by both exact byte strings and never stores a trap.
Using a blob ID alone would change the result at two paths with the same blob.

[`GitFileFilter.lean`](../../prototypes/cas-provider-laws/GitFileFilter.lean)
proves equality of the observable inputs on a cache hit and uniqueness of
the abstract fuel outcome. Its fuel counts one unit per byte plus return;
it does not model Wasmtime's individual instructions. The Python test runs
the Lean-generated score vectors through the actual guest and checks replay
at the Wasmtime instruction boundary separately.

The checked `linux_pairs` example uses the Git query library for distinct
roots and shallow history, then enumerates leaf occurrences from verified
tree objects.
