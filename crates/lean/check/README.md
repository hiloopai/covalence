# covalence-lean-check

A small checker interface with explicit input, axiom policy, backend identity,
wall-clock budget and outcome. The initial backend runs a pinned nanoda binary
in a child process using its JSON configuration protocol. Build nanoda separately
and supply its executable path and digest.

`Accepted` means that the chosen executable exited successfully for this input
and policy. The caller must establish the executable identity; the adapter does
not verify the supplied digest. It is not an independently verifiable certificate.
Nonzero exits are execution failures because nanoda 0.4.30 does not expose a
structured rejection protocol. Timeouts kill and reap the direct child process.
The caller establishes trust in the executable and the reference export used
with `AllowedAxiom::from_trusted_export`. Before launch, the adapter rejects
unapproved axioms and changes to their declarations or transitive dependencies.
The child starts with a cleared environment and a private working directory.
It retains the process account’s filesystem and network access. Use deployment
isolation and resource limits for hostile inputs.

The current input is a complete Lean-NDJSON 3.1.0 export. A future checker can
consume a resolved DAG through an adapter while implementing the same interface.
See [the design investigation](../CHECKING.md) for distributed trust boundaries.

Disable default features to use only the checker interface and policy types. The
`nanoda` feature adds native process supervision and temporary files. A future
Wasm checker can implement the interface without those process dependencies.
