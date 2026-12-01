# Owned SQLite statements

Covalence's SQLite wrapper owns its prepared statements and exposes the small
API used by `SqliteCas`. A content-addressed store (CAS) finds bytes by a hash
of those bytes; see the [CAS trait](../crates/cas/trait/src/lib.rs).

The wrapper replaces the rusqlite facade. `SqliteCas` keeps its existing public
name, API, database schema, and policy values. Statements live as ordinary
fields beside their connection. Hash indexing and verification run in Rust,
without user-defined SQL functions.

Owning this boundary gives Covalence direct control of its SQLite API and
build dependency, and a place for separately reviewed VFS support. The Fossil
backend uses this boundary directly, after the standalone wrapper and simple
store port. This ordering follows API and build-control goals, without a
performance claim.

## Nucleus source review

Reviewed revision:
[`imbrem/nucleus@4da27260eab51530c83533598790e49783ce7b55`](https://github.com/imbrem/nucleus/tree/4da27260eab51530c83533598790e49783ce7b55/crates/lib/sqlite).
The review covered `connection.rs`, `statement.rs`, `value.rs`, `bytes.rs`,
`error.rs`, `build.rs`, and the VFS adapter and registry. Nucleus is published
under CC0. The result-code and error implementation here is adapted from it.

The wrapper follows Nucleus's statement ownership model: SQLite's
[`sqlite3_close_v2`](https://sqlite.org/c3ref/close.html) leaves a connection
allocated while its statements remain alive. Finalizing the last statement
can then free the connection. Nucleus reads the connection error message before
finalizing, avoiding a use after free in that path. Bindings use
`SQLITE_TRANSIENT`, and mutable statement methods prevent a safe caller from
stepping or resetting a statement while its borrowed values are in use.

I would not copy the implementation unchanged:

- `Connection` is `Sync`, but `ConnectionRef::message` obtains
  `sqlite3_errmsg` and copies its pointer without holding the connection mutex
  across both operations. Another thread can change the connection error state
  in between. SQLite's internal mutex around the individual function call does
  not protect a returned pointer while Rust copies it. See the
  [error-message threading rule](https://sqlite.org/c3ref/errcode.html).
- `build.rs` recognizes only the `-DSQLITE_THREADSAFE=...` spelling of the
  environment override. `libsqlite3-sys` also accepts the bare
  `SQLITE_THREADSAFE=0` spelling and `-U` flags. Its build-time prediction can
  disagree with the linked library. The upstream runtime test detects some
  disagreements after the unsafe implementations have already been compiled.
- `sqlite3_threadsafe` reports the compile-time option, not runtime
  `sqlite3_config` settings. `SQLITE_OPEN_FULLMUTEX` cannot restore mutexes after
  global single-thread mode has disabled them. See
  [SQLite threading modes](https://sqlite.org/threadsafe.html).
- Borrowing column bytes through shared references relies on every accessor preserving earlier pointers.
  Text storage class does not guarantee an existing UTF-8 representation: a
  UTF-16 database can require conversion. This is a larger proof obligation
  than the comments suggest, especially for allocation errors and future
  accessors. This review did not establish a concrete invalidation exploit;
  the replacement instead requires mutable access for each private native
  column accessor. A borrowed slice prevents competing conversions, stepping,
  reset and finalization while it is copied into the requested Rust value.
- Preparing a trailing second statement to check for extra SQL can itself
  change prepare-time PRAGMAs, even when the method then returns an error.
  The replacement checks trailing comments and whitespace without compiling
  the tail.
- The low-level column API does not represent whether a row is active. SQLite
  documents column access only after `SQLITE_ROW` and before reset or the next
  step. The replacement checks `sqlite3_data_count` before every column access,
  proving both an active row and an in-range index without storing row state.

The VFS work is useful design input, but it has separate safety obligations.
For example, its generic `FileState<V>` is stored directly in memory allocated
by SQLite, even though a Rust `V::File` can require alignment greater than
SQLite's allocator provides. A future adapter should keep the Rust file in a
separate correctly aligned allocation. The process-global registry also keeps
a default-VFS pointer as a callback fallback; its lifetime must be established
if other native code can unregister that VFS. These paths are excluded from
this implementation.

## Minimum API

The public surface is deliberately small:

- `Connection`: open a file, open read-only, open memory,
  compile one statement, execute a batch, execute a parameterized statement,
  read a first result through `query_row_with` and open an incremental blob.
  Execute reports success.
- `Statement`: bind parameters, step to a borrowed result, execute,
  read a first result through `query_row_with`, open a `Rows` cursor, reset and finalize. It has no
  connection lifetime parameter, and its execute reports success.
- `StepResult`: a borrowed result of one successful step, exposing typed
  `column<T>` extraction and `column_count` while preventing the statement
  from advancing or resetting.
- `Rows` and `MappedRows`: a cursor borrowing its statement, and an ordinary
  iterator over owned results decoded by a caller-provided closure.
- `FromColumn`: direct extraction of owned Rust values from selected columns.
- `ToSql` and `Params`: copied input bindings from borrowed `ValueRef` slices
  and arrays, tuples of one to four values, or `()` for no parameters.
- `Value` and `ValueRef`: tagged owned output and borrowed input. Output text
  bytes remain distinguishable from blobs even when their UTF-8 is invalid.
- `Blob`: incremental read-only blob access, byte length, and checked ranges.
- `Error` and `ResultCode`: static descriptions and preserved extended codes.

No raw SQLite handle, arbitrary open flags, extension loader, callback or SQL
function API, serialization, VFS or wasm-specific backend is exposed. Indexing
and checking hashes run in Rust instead of through a user-defined SQL hash
function.

## Internal native access and public typed results

The native binders, column accessors and storage-class enum are private.
`Statement::step` lends a `StepResult` with no owned row allocation or stored
statement state. Its public `column<T>` method reads selected values directly
through `FromColumn`; it does not first construct an intermediate `Value`.
SQLite can still allocate internally, and owned text and byte outputs require
a copy.

Built-in extraction supports `i64`, `f64`, `bool`, `Option<T>`, `String`,
`Vec<u8>`, `[u8; N]`, `bytes::Bytes` and `Value`. Integers require INTEGER;
`f64` requires REAL, without widening integers. Booleans read INTEGER as false
for zero and true otherwise. Strings require TEXT and valid UTF-8; byte
containers require BLOB. `Option<T>` maps NULL to `None`. `Value` constructs
its requested tagged variant directly and preserves invalid UTF-8 text bytes.
Custom implementations can delegate to these conversions without raw access.

Dropping a result handle releases its borrow without resetting or advancing the
cursor. The handle has no escape to step or reset its statement. Extracted
values own their contents and can outlive the statement. Owned statements and
their result handles can outlive the connection value because SQLite retains
the underlying allocation. Existing result handles remain valid, but execution
that requires recompilation fails with `SQLITE_MISUSE` after the connection is
closed. Some schema changes, PRAGMAs and parameter rebinding require this.
Built-in virtual tables can also need to prepare internal statements. Callers
keep the `Connection` alive when these operations must remain available.

`query_row_with` passes a mutable `StepResult` to its closure and resets the
cursor before returning, including after binding, stepping or reading errors.
The CAS uses typed callbacks and step handles, including direct `Bytes`
extraction for returned payloads and ignored alias result columns. This API
change makes no new performance claim.

`Rows` owns an `&mut Statement`; its fallible `next` lends a result without
self-reference or a per-row allocation. Its `map` accepts a closure using
`FromColumn` or a custom decoder and returns `Iterator<Item = Result<T>>`.
The output cannot borrow SQLite row memory. Both cursor forms reset and stop
after completion or their first error. Drop resets unfinished execution,
discarding cleanup errors; consuming `finish` reports them. This matters for
`INSERT ... RETURNING`, where resetting after a successful row can still fail
to commit. Bindings remain available after reset.

The `fallible-streaming-iterator` interface has fallible advancement but only
shared item access. `streaming-iterator` also has mutable item access, but its
advancement cannot return SQLite errors. Neither directly expresses this
mutable, fallible lending cursor more simply. The wrapper adds no iterator
dependency; mapped owned results use Rust's ordinary iterator adapters.

`params.rs`, `query.rs`, `rows.rs` and `step.rs` forbid unsafe code. They build parameter
lists, strict typed extraction and resetting query closures from the private
safe native methods. Binding first resets the statement, then clears its old
bindings through `reset_and_clear_bindings`. SQLite's `bind_*` functions require
reset before rebinding a stepped statement; `sqlite3_clear_bindings` itself does not.
The unconditional reset releases active result registers before their bound
bytes are freed, without a separate busy-state guard.

## Build and platform contract

The manifest enables `libsqlite3-sys`'s `bundled` feature directly; `Cargo.lock`
currently selects version 0.38.2. Its
[upstream build script](https://docs.rs/crate/libsqlite3-sys/0.38.2/source/build.rs)
compiles the SQLite amalgamation and provides the bindings. The bundled defaults
include `SQLITE_THREADSAFE=1` and `SQLITE_ENABLE_API_ARMOR`. Covalence adds no
build script or compiler-option prediction of its own. Cargo's
`links = "sqlite3"` dependency rule keeps the workspace on one SQLite library.

Upstream environment overrides, including `LIBSQLITE3_FLAGS` and
`LIBSQLITE3_SYS_USE_PKG_CONFIG`, still affect that build. The safety checks below
inspect the linked library at runtime rather than trusting default flags.
The linked library must supply real native mutexes; these checks cannot validate
arbitrary replacement mutex implementations.
Extension-loading support is compiled by upstream, but this API never enables
or exposes it. On every open it also deletes both arities of the legacy
`fts3_tokenizer` SQL function. That function interprets a bound blob as a C
tokenizer-module pointer; disabling `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER`
only blocks calls without bound parameters. Arbitrary safe byte bindings must
not become native pointers. Removing these two functions leaves the built-in
FTS3/4 tokenizer registry and full-text queries available. No callback framework
or SQL filter is needed.

Current project CI builds Linux x86_64, Linux aarch64, and macOS
arm64 packages. Windows is not a validated target of this change.

Browser WebAssembly is not implemented by this native backend. It needs a
browser-capable SQLite build, libc shims and a virtual file system (VFS).
Nucleus uses `sqlite-wasm-rs` for this target, with a single-threaded SQLite
build and a memory VFS. Supporting that backend here would require a deliberate
local-thread contract instead of the native `Send`/`Sync` contract; persistent
browser files need a further VFS implementation. WASI is a distinct target:
`libsqlite3-sys` defaults it to `SQLITE_THREADSAFE=0`, which this wrapper refuses.
No WebAssembly build or browser execution has been validated here.

## Ownership and synchronization

`Connection` owns one SQLite pointer and does not implement `Clone`. Its
destructor calls `sqlite3_close_v2`, declared locally because the generated
bindings omit it. SQLite marks the connection closed but retains its allocation
while statements remain. Finalizing the last statement can free that allocation.
There is no Rust reference count, auxiliary Rust connection state or Rust
connection mutex.

Retaining the allocation does not keep the connection open. SQLite refuses to
prepare or reprepare statements on its closed handle. For example, executing
`PRAGMA foreign_keys=OFF` expires existing statements; an expired statement
can recompile while its connection is open, but stepping it after dropping the
connection returns `SQLITE_MISUSE`. The wrapper forwards that native error.

`Statement` also owns only its pointer. It binds, steps and copies results
through statement APIs without accessing the connection after its owner closes.
Finalizing the last statement can free the connection, so finalization does not
access it afterward.

`Blob` owns its pointer and a lifetime marker borrowing `Connection`. SQLite
can abort a blob and discard its internal statement, so the blob does not rely
on that statement to retain a closed connection. The borrow keeps the connection
open until the blob is dropped. Blob reads require mutable access.

SQLite locks blob reads and writes internally, but `sqlite3_blob_bytes` reads
the handle's statement pointer without locking. An aborted read can clear that
pointer. Requiring mutable reads prevents this C data race while keeping
`len(&self)` sound. Shared reads or writes would require coordinating the length
getter too; this is deferred. A future reopen operation can require mutable
access without adding synchronization.

One process-wide Rust mutex serializes Covalence's opens, including initialization
and failed opens under runtime single-thread mode. It does not guard query
execution. A connection requires nonzero
`sqlite3_threadsafe()` and a non-null `sqlite3_db_mutex()` after opening with
`SQLITE_OPEN_FULLMUTEX`. The second check detects runtime single-thread mode.
No build script tries to infer C compiler options. Builds with `THREADSAFE=0`
and runtime single-thread mode fail at opening.

`Connection`, `Statement` and `Blob` are `Send` and `Sync`. Mutating statement
operations and blob reads require `&mut self`, so sharing these objects does not
permit concurrent execution on the same object. SQLite's `FULLMUTEX` mode
serializes C calls.

Extracted values own their contents. Private text/blob slices retain an exclusive
statement borrow; raw SQLite pointers never reach callers. Copying
uses the accessor matching each column's storage class. Text reads obtain the
UTF-8 pointer before its byte length. Blob reads inspect the logical length
first, avoid pointer access for empty blobs and treat a null pointer for a
nonempty blob as allocation failure. This covers allocation when SQLite expands
a zero-filled blob without consulting the connection's mutable error state.
`SQLITE_TRANSIENT` copies bindings before their Rust input can be dropped. Empty
input blobs keep a non-null pointer and remain distinct from SQL NULL.

SQLite errors keep the exact returned code and use `sqlite3_errstr`'s static
description. They never read `sqlite3_errmsg`, so another statement cannot
replace or free a message being copied. The tradeoff is losing details such as
the name of a missing column or violated constraint. Wrapper validation errors
can still supply their own messages. Queries use SQLite's own `FULLMUTEX`
serialization without wrapper mutex scopes. Methods are synchronous.

Callbacks, including authorizers, are deferred. This API invokes no Rust
callbacks during SQLite execution, so this boundary needs no callback state,
reentry tracking or deferred destructor queue. The CAS metadata-only
regression uses an SQL view whose payload expression raises an error, while
its metadata columns remain readable. `has` and `missing` must succeed, and a
payload read must fail, without adding a production test hook.

Unsafe code is confined to `covalence-lib-sqlite`; its manifest replaces the
workspace's `forbid(unsafe_code)` lint only for this crate. Each unsafe operation
has a local safety argument. Other workspace crates retain the prohibition.
The higher-level query and result-handle modules also forbid unsafe code.

## Transactions and process behavior

SQLite transactions belong to the connection, including every owned statement
prepared from it. A mutable Rust borrow of `Connection` would not isolate a
transaction from an already-owned statement on another thread. This API does
not claim that it can: callers coordinate multi-call transactions explicitly.
Each CAS keeps its connection and prepared statements private behind one outer
mutex. Native store writes use `BEGIN IMMEDIATE`, `COMMIT`, and a
rollback-on-drop guard.

`Connection::execute` and `Statement::execute` report success. SQL `RETURNING`
produces row identifiers as statement output; the CAS obtains its inserted
`blobid` this way. The wrapper has no connection-global counter accessors.
`query_row_with` resets its cursor before returning.

The simple store keeps its existing database schema and policy values. Files
written by the previous backend remain readable. It retains incremental range
reads and checked CAS reads. Prepared hot statements live as ordinary fields in
the CAS's `Database` beside its `Connection`.

## Fossil stores and read-only access

`SimpleSqliteCas` and `FossilCas` use the same owned-statement wrapper.
`SqliteCas` remains an alias for the original simple store, and its databases
retain their schema and policy values. The compressed store has a separate
constructor and schema. Fossil's format validation, qualified TEMP aliases,
snapshot reads and immediate write transactions remain at the CAS boundary.
The Fossil database struct owns its UUID lookup, alias lookup, metadata,
payload, size, insert and indexing statements as ordinary fields. The simple
store retains incremental ranges; Fossil ranges reconstruct the full artifact.

Native stores also offer `open_read_only` constructors. They open with SQLite's
read-only flag, validate existing schemas and metadata in a read transaction,
and prepare no insert statements. Puts, persistent hash indexing, and Simple's
id setter return `Unsupported`. The recorded Simple policy is preserved; an
`OnDemand` SHA-256 read still only looks for an existing alias. Fossil repository
handles remain separate: their main database is read-only while their explicit
TEMP alias index remains writable in memory. `query_only` is therefore not
enabled for those handles. SQLite may still need WAL coordination sidecars.
Repository aliases retain stable UUIDs rather than reusable integer row IDs;
lookups join each UUID to the current artifact row. Reindexing can refresh an
alias after that UUID disappears without redirecting still-live aliases when
identical bytes have both SHA-1 and SHA3-256 native names.

Read-only opening retains `FULLMUTEX`. Independently owned statements are
`Send`, and two statements can share one connection while running on different
threads. The read-only flag does not make that safe with SQLite's `NOMUTEX`
mode. This change adds no public connection or statement pool; each CAS still
coordinates its own statements and transactions through its outer mutex.

## Validation and scope

Boundary tests exercise statement lifetime after dropping the original
connection, transfer to another thread, concurrent output copies and exact error
codes, extracted-value survival after reset, invalid UTF-8, empty versus NULL
bindings, parameter and SQL-tail rejection, blob lifetime and bounds,
transaction rollback and reuse after constraint failure. Concurrent writes are
checked by reading their stored
values and counts after the workers join. A process-isolated test configures
SQLite single-threaded before
initialization and verifies that opening is refused.
Additional regressions check native recompilation errors after connection drop,
isolated lazy-blob allocation failure, removal of the legacy FTS3 pointer
interface while normal full-text queries work, and cursor cleanup on completion,
errors and early exit. A locked-reader test checks that cursor `finish` forwards
commit errors after a successful `RETURNING` row.

Stored statements make query ownership explicit. Typed extraction copies only
selected values directly into their final Rust types. Owning the API and build
boundary motivates the new unsafe boundary. SQLite callbacks, scalar SQL
functions, general transaction isolation and VFS belong in separately reviewed
changes with demonstrated callers.

## Historical Fossil implementation comparisons

The earlier comparison branch at `2493de69` ported both `SimpleSqliteCas` and
`FossilCas`, based on the rusqlite implementation at `a2fd865d`. These figures
describe those snapshots rather than the reorganized merge stack.
The two ports kept their schemas and public CAS behavior, including Fossil's
format validation, read-only opening, TEMP alias qualification, snapshot reads,
and immediate write transactions.
The Fossil database struct owns its UUID lookup, alias lookup, metadata,
payload, size, insert, and indexing statements as ordinary fields.

The later CAS/statement campaign used those snapshots, the hardened wrapper
at `e0a28682`, the original simple store at `6cb90533`, and harness `518ab482`.
The read-only campaign used rusqlite at `ff33facd`, owned SQLite at `461f3ad8`,
and harness `1bbfa703`. Raw campaign manifests retain full commit IDs,
executable and lockfile digests, inputs and individual trials. Preserve these
snapshots when reproducing the results; rewriting the review stack does not
turn historical timings into measurements of the new commits.

That ownership shape is useful, but this first port did not shorten either CAS.
The following historical counts compare rusqlite at `a2fd865d` with the first
owned-statement port at `2493de69`, including documentation and inline tests.
They precede the ownership and static-error changes described above:

| File | rusqlite branch | owned-statement branch |
| --- | ---: | ---: |
| `simple.rs` | 753 | 778 |
| `fossil.rs` | 534 | 603 |
| SQLite wrapper and error module | 11 | 911 |

Stored fields remove repeated cache lookups and allow explicit statement
ownership, while initialization, transaction guards, and copied-row extraction
add plumbing. The wrapper is deliberately less general than rusqlite, and its
additional unsafe boundary needs continued independent review. These counts
are an implementation comparison, not a measure of maintenance cost or speed.

The wrapper now lands before Fossil so the later backend can use the owned
statement API directly. This ordering follows the API and build-control goals;
the historical measurements below do not show a performance reason to replace
rusqlite.

### Manual baseline measurements

Measured revisions were `a2fd865d` (rusqlite) and `2493de69` (owned), before
the ownership and static-error changes described above. These are medians of
three release runs on one machine using the pinned Nix environment, 10,000
deterministic blobs of 4,096 bytes each, and identical
benchmark source on both branches. Reads are checked and follow writes with
warm caches. There was no other intentional build/test load during the timed
runs. This is a small baseline, not an autoresearch campaign or a claim about
other workloads.

| Pattern | CAS | SQLite API | Puts/s | Checked gets/s | Disk bytes |
| --- | --- | --- | ---: | ---: | ---: |
| Related | Simple | rusqlite | 36,925 | 265,360 | 46,596,096 |
| Related | Simple | Owned | 36,753 | 256,501 | 46,596,096 |
| Related | Fossil | rusqlite | 41,100 | 128,515 | 2,125,824 |
| Related | Fossil | Owned | 41,686 | 128,964 | 2,125,824 |
| Pseudorandom | Simple | rusqlite | 37,441 | 264,734 | 46,596,096 |
| Pseudorandom | Simple | Owned | 37,594 | 256,356 | 46,596,096 |
| Pseudorandom | Fossil | rusqlite | 20,072 | 146,882 | 47,079,424 |
| Pseudorandom | Fossil | Owned | 19,977 | 144,799 | 47,079,424 |

Disk size is unchanged by the SQLite API. Throughput is close in this sample;
the owned wrapper's simple-store checked reads were about 3% slower. These
measurements do not motivate wrapper adoption or its order relative to the
Fossil feature. Fossil's compression benefit depends on the bytes: related
blobs shrink substantially, while pseudorandom blobs grow slightly and take
longer to write. Compression/decompression and delta storage research should
continue separately from changing the Rust SQLite API.

The deferred VFS work is tracked in
[issue 11](https://github.com/hiloopai/covalence/issues/11).
Follow-up designs cover [SQLite-owned byte buffers](https://github.com/hiloopai/covalence/issues/20)
and [writable incremental blobs](https://github.com/hiloopai/covalence/issues/21).
