# Storage boundary tests

The curated [CID fixtures](../../../lib/dasl/tests/vectors/storage-cids.json)
contain only payloads, CID text and wire bytes. Rust's existing DASL vector test
and the installed Python binding check those same identities. Storage semantics
stay in the owning Rust tests; Python tests cover conversions, errors, callbacks
and ownership. This is not a second storage implementation or test language.

See the [pytest setup](../README.md) for installed-wheel commands.
Run `./bin/glu ci` in the [development environment](../../../../README.md#getting-started).
It also builds a native SQLite peer once and runs `crates/python/interop` against
the isolated wheel install. The integration test invokes the prebuilt peer with
explicit arguments and checks its exit codes; it never builds Rust. A requested
integration run fails if `COVALENCE_STORAGE_PEER` is missing. Ordinary installed
wheel smoke tests remain independent of Cargo.

The peer's interface is `write DATABASE INPUT` (prints the stored CID) or
`read DATABASE CID OUTPUT`. Exit codes are 0 for success, 2 for a missing block,
3 for failed integrity, and 1 for other errors. Temporary databases are owned by
pytest fixtures; they remain subject to pytest's temporary-directory retention policy. Two real processes exchange bytes in both
directions and both reject corrupted data; JSON equality alone is not interop.

See the [package transfer contract](../../README.md#content-addressed-stores)
for buffering and ownership semantics. Memory/SQLite can buffer complete blocks:
accepted-byte and callback limits do not establish an aggregate RAM ceiling.
Reopen tests qualify the filesystem used in the run receipt, not physical-disk
durability, disk pressure, crash recovery or concurrent writers. Python exposes
no backend close/context-manager, native async I/O, cancellation token or disk factory;
releasing caller references does not prove deterministic resource closure.

Local SQLite evidence does not qualify S3 wire/SDK/IAM. Controlled HTTP and native
provider qualification, bounded-memory local streaming and compatibility of any
other artifact combination require their own explicit tests and receipts.
