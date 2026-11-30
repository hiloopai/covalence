# Design and audit a minimal safe SQLite VFS boundary

Add SQLite virtual file system (VFS) support as a separate change after the
owned-statement wrapper. Start with immutable read-only database images;
keep writable files, WAL shared memory, and general database/table traits for
later designs with concrete callers.

Use the Nucleus implementation at
https://github.com/imbrem/nucleus/tree/4da27260eab51530c83533598790e49783ce7b55/crates/lib/sqlite/src/vfs
as design input, not an unreviewed transplant.

Required design decisions and acceptance criteria:

- Define registration ownership, default-VFS behavior, duplicate names,
  unregistration, and the lifetime of connections, files, and delegated fallback
  callbacks. Process-global registries must coexist with other SQLite users.
- Allocate arbitrary Rust file state separately from SQLite's file storage;
  `sqlite3_malloc` alignment is insufficient for arbitrarily aligned Rust
  `V::File` values. Test a `repr(align(64))` file type.
- Establish thread requirements, shared-file locking, callback reentrancy,
  lock ordering, and panic containment for every trampoline and destructor.
- Prove partial-open and close paths initialize and destroy each Rust object
  once, including error and panic paths. Check nullability and every buffer
  length before constructing Rust references.
- Define short-read zero filling, offset/length overflow, truncation,
  read-only errors, pathname/URI rules, and immutable-file lifetime. Test these
  through SQLite rather than only calling the Rust trait implementation.
- Keep VFS device capability claims conservative and justify each advertised
  atomic-write or immutable property. Explicitly reject unsupported WAL and
  shared-memory operations.
- Add integration tests for failed opens, close with live statements, multiple
  connections, registration races, callback panics, large offsets, and SQLite
  integrity checking. Run sanitizer-backed FFI tests where available.

Document the safety invariants in the VFS module before exposing any public
registration API. No VFS code is part of the initial owned-statement wrapper.
