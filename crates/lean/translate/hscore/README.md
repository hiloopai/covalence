# covalence-lean-translate-hscore

An experimental Haskell Core interchange reader and Lean emitter skeleton.

The implemented pieces are the `silmaril-hscore/0` JSON input model, parsing,
name mangling and their tests. The profile checker and emitters contain upstream
`todo!()` paths that panic. This crate does not yet translate a complete input
to Lean. Golden emitter tests remain explicitly ignored until those paths exist.

```sh
cargo run -p covalence-lean-translate-hscore -- --help
cargo test -p covalence-lean-translate-hscore
```

The input records a module, its namespace, data declarations, top-level binds and
GHC Unique-to-name mappings. Its intended semantics use Silmaril's untyped, lazy
Haskell Core encoding. The future output requires that project's pinned Lean
libraries; those theorem libraries are not part of this port. See [the port
inventory](../../PORT.md) for provenance and the other language front ends.
