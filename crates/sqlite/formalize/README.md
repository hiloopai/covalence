# ELF formalization

Build a SQLite database and validation records from a pinned tree of ELF
artifacts. The tree is a Prolly map from UTF-8 paths to ELF content links. The
database records functions, static call edges and validation results. Its
contents and record identifiers are reproducible with the same SQLite build,
analyzer and solver.

A [CID](https://dasl.ing/cid.html) (content identifier) names immutable bytes
in a CAS (content-addressed store). Structured records use
[DRISL](https://dasl.ing/drisl.html), the deterministic encoding of
[DASL](https://dasl.ing/) (Data-Addressed Structures and Links).

The formalizer reads file-backed executable sections and symbol extents.
It decodes direct calls on x86-64 and AArch64 and recognizes their ELF call
relocations. It checks extent bounds, alignment, final-byte availability and
acyclicity of the extracted local call graph. Calls through pointers are
outside the static call graph. The built-in solver evaluates the emitted
ground integer assertions.

To inspect a published database over HTTP, load its pinned manifest with
`load_chunk_manifest` and use it with
`covalence_sqlite_cas::verify::Verification::manifest`. The manifest CID must
come from a trusted source. It binds fixed-size chunk digests to the database
CID and lets SQLite verify each downloaded range before use. C3 whole-block
reads verify identity and accept up to 32 MiB.
