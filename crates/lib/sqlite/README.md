# SQLite

A small safe wrapper over [SQLite](https://sqlite.org/), built from source
through `libsqlite3-sys`'s `bundled` feature. This is a native backend; browser
WebAssembly needs a separate SQLite build and virtual file system.

The legacy `fts3_tokenizer` SQL pointer interface is removed on open: it can
interpret arbitrary bound bytes as native pointers. Built-in FTS3/4 tokenizers
and ordinary full-text queries remain available.

`Connection::prepare` returns an owned `Statement` without a connection
lifetime parameter. SQLite defers freeing a closed connection until its last
statement is finalized. Statements can live in ordinary structs alongside
their connection and outlive it.

`Statement::step` returns a borrowed `StepResult`. Its `column::<T>` method
copies only the requested column into the requested Rust type, checking the
index and SQLite storage class. Stepping itself constructs no owned row or
value buffers.

```rust
use covalence_lib_sqlite::Connection;
let mut statement = Connection::open_in_memory()?.prepare("SELECT 7, 'hello'")?;
let text = {
    let mut row = statement.step()?.unwrap();
    assert_eq!(row.column::<i64>(0)?, 7);
    row.column::<String>(1)?
};
drop(statement);
assert_eq!(text, "hello");
# Ok::<(), covalence_lib_sqlite::Error>(())
```

The result handle prevents stepping, reset and finalization while it is used.
Releasing it does not reset or advance its statement. Extracted values own
their contents and can outlive both. SQLite can still allocate internally.

`query_row_with` passes the first result handle to a closure, then resets
execution before returning, including after binding, stepping or reading
errors. It returns `None` without calling the closure when no row is available.
Connections provide the same helper with an SQL argument.

```rust
use covalence_lib_sqlite::Connection;
let mut statement = Connection::open_in_memory()?.prepare("SELECT ?1")?;
let text = statement.query_row_with(("hello",), |row| row.column::<String>(0))?.unwrap();
drop(statement);
assert_eq!(text, "hello");
# Ok::<(), covalence_lib_sqlite::Error>(())
```

`Statement::rows` returns a cursor borrowing the statement. Its fallible `next`
lends one result at a time. `map` turns a result-reading closure into an ordinary
iterator of owned values:

```rust
use covalence_lib_sqlite::{Connection, Result};
let connection = Connection::open_in_memory()?;
let mut statement = connection.prepare("SELECT 1 UNION ALL SELECT 2")?;
let values = statement.rows(())?
    .map(|row| row.column::<i64>(0))
    .collect::<Result<Vec<_>>>()?;
assert_eq!(values, [1, 2]);
# Ok::<(), covalence_lib_sqlite::Error>(())
```

The cursor and mapped iterator stop after completion or their first error and
reset execution. Drop also resets; call `finish()` to check cleanup errors when
stopping early. Resetting retains bindings.

`FromColumn` supports `i64`, `f64`, `bool`, `Option<T>`, `String`, `Vec<u8>`,
`[u8; N]`, `bytes::Bytes` and `Value`. Integers and reals require their matching
storage classes; booleans read integers as false for zero and true otherwise.
Strings require UTF-8 text; byte containers require blobs. `Option<T>` maps
SQL NULL to `None`. Extraction creates the requested type directly, without an
intermediate `Value` unless requested. `Value` preserves text bytes separately
from blobs, including text with invalid UTF-8.

SQL has one NULL state. A column read as `Option<Option<String>>` is `None`
for NULL and `Some(Some(text))` for text; it cannot preserve `Some(None)`.
The outer option returned by `query_row_with` separately represents whether a
row exists, so `Option<Option<String>>` is useful as that method's return type.

`bind`, `execute` and `query_row_with` accept `Params`: `()` for no parameters,
tuples of one to four `ToSql` values, or borrowed `ValueRef` slices and arrays.
Bindings are copied into SQLite. The native bind and column accessors remain
private; the public result API exposes only typed extraction and a column count.
The parameter, query, cursor and result-handle modules forbid unsafe code.

`Connection` and `Statement` each own one pointer, without Rust reference counting.
Dropping a connection calls SQLite's `close_v2`; statements finalize their own
handles. Connections do not implement `Clone`.

Existing result handles remain valid after the connection value is dropped.
Execution that needs SQLite to recompile a statement then fails with
`SQLITE_MISUSE`; some schema changes, PRAGMAs and parameter rebinding require
this. Built-in virtual tables can also need to prepare internal statements.
Keep the `Connection` alive when these operations must remain available.

SQLite's `FULLMUTEX` mode serializes C calls. Statements execute and expose
column buffers through mutable access. Execute methods report success; inserts can use
SQL `RETURNING` to obtain row identifiers. Incremental blobs borrow their
connection and require mutable access to read. Connections, statements and
blobs are `Send` and `Sync`.
Extracted values own their contents, so advancing another statement cannot
invalidate them. Incremental blobs preserve reads of small byte ranges.
A busy database retries for up to five seconds before returning a lock error.
SQLite skips that wait when connections race to set up a new file. Run such a
step with `retry_busy`.

Many threads can share a file with a write-ahead log. `Readers` gives them
read-only connections, which do not wait for commits. `GroupCommit` puts the
changes that arrive during one commit into the next, so that a disk with slow
commits still takes many changes a second.

The linked SQLite must support threads and provide a serialized connection
mutex. Opening rejects compile-time or runtime single-thread mode. One
process-wide Rust mutex serializes Covalence's opens, including initialization
and failed opens under runtime single-thread mode.
It does not guard query execution. Covalence uses the upstream bundled build
without a custom build script; see the [build and platform
contract](../../../docs/sqlite-owned-statements.md#build-and-platform-contract)
for compile options, environment overrides, and validated targets. Extension
loading is never enabled.

SQLite failures retain the exact result code and display its static description.
They omit connection-specific messages such as the name of a missing column.
Wrapper validation errors can carry their own messages.

Transactions are SQL on the whole connection. Applications sharing a connection
or its statements must coordinate transaction scopes and other operations that
depend on several calls. An individual call is serialized; a sequence of calls
is not an isolated transaction.

The API intentionally excludes raw handles, custom virtual file systems,
SQLite callbacks and user-defined SQL functions.
See [the design and Nucleus review](../../../docs/sqlite-owned-statements.md)
for the ownership and safety argument and the deferred features.
