# covalence-proof-ir

A small, experimental **source-construction** intermediate representation (IR)
and replaceable backend interface. Modules hold imports, namespaces, definitions
and explicit proof terms; terms hold structured names, literals, applications,
algebraic constructors and simple function types. They contain no raw source or
tactics. Backends own target syntax, escaping, capability errors and output.

This is not a kernel term format, a type checker or a claim that Lean, Rocq and
HOL share the same logic. Logical library names still require an explicit target
mapping, and proofs may require new semantic translations. A backend must reject
unsupported constructs rather than invent a translation. Keep richer frontend
IRs (for example assertions or WebAssembly) separate from this construction IR.
This subset can be evaluated for Rocq/HOL before expanding its public vocabulary.

Names preserve components. Natural literals preserve arbitrary-precision decimal
values. Backend-specific name restrictions are checked at rendering time.
File output and build execution belong to callers, not this representation.
