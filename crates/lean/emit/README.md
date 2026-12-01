# covalence-lean-emit

Render a `covalence-proof-ir` source module as Lean text. Implement the IR's
`Backend` trait to replace this printer without changing a frontend's parsing or
lowering. The renderer owns identifiers, string escaping, constructor syntax,
declaration layout and traversal/output budgets. It never writes files or runs
Lean. Rendering is not kernel checking.

The supported IR is deliberately small. There are no raw-source or tactic escape
hatches. External symbols and imports currently name the Lean library profile
selected by the frontend; using another prover requires a matching library
translation, not just a different printer. Full constructor names are emitted
by default. Inferred `.ctor` syntax is an opt-in compatibility style.

`string_literal` is also available to older emitters during incremental migration.
It uses Lean's fixed-width `\uXXXX` escapes, not Rust's `\u{...}` syntax. Module
and term budgets bound emitted bytes and traversal, not caller-owned IR memory.
