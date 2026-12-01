# covalence-lean-export

Experimental Lean-NDJSON 3.1.0 event ingestion and linked export construction.
This crate validates table order and references, not kernel correctness. A
checker must still validate every declaration and its environment and policy.
The schema follows [lean4export](https://github.com/leanprover/lean4export).

DASL is the [data model](https://dasl.ing/) used by Covalence; DRISL is its
canonical binary encoding, and a CID is a content identifier for encoded bytes.
A CAS is a content-addressed store. DAG blocks replace name, level and expression
IDs with CID links. The manifest preserves event order and atomic mutual groups.
Metadata is preserved as data: `$link` JSON objects are never interpreted as links.

The builder and portable manifest decoder support NDJSON re-emission. The
decoder verifies supplied block CIDs and byte budgets. CAS fetch scheduling and
distributed checking remain separate adapter work; this schema is experimental. Shape hashes in graph
analysis are not proof certificates. Unsupported numeric ranges are rejected.
