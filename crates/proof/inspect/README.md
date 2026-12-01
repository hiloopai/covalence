# covalence-proof-inspect

Experimental discovery and dependency observations shared by prover adapters.
A provider enumerates logical units and inspects one unit at a time. Unit and
symbol keys belong to the provider: they may refer to disk files, database rows,
or content-addressed artifacts. Human-readable labels are never identity keys.

Observations distinguish source estimates from elaborated facts. Dependency
roles distinguish module imports, type references, body references and syntax
extensions. Absence of an edge is not evidence of independence when coverage
is partial. Syntax extensions are not kernel declarations.

This API does not prescribe a prover's expression language or equate Lean's
logical primitives with those of another prover. Existing Lean graph analyses
still use their specialized model; conversion and cache provenance are separate
adapter work. Keys are scoped to a provider snapshot, not globally stable IDs.
