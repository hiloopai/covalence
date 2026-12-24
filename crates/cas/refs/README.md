# Named heads

A content-addressed store (CAS) finds immutable bytes by their
[content identifier (CID)](https://dasl.ing/cid.html). A **ref** is the mutable
part: a name for the CID of the current root. This crate has one contract for
refs, [`Refs`], and stores in memory, SQLite and S3 that keep it.

```rust
use covalence_cas_refs::{Error, Head, MemoryRefs, Refs, Root};
use covalence_lib_cid::{Codec, HashFn};

let refs = MemoryRefs::default();
let root = |data: &[u8]| Root::of(Codec::Raw, HashFn::Blake3, data);

let first = refs.create("main", root(b"one"))?;
let second = refs.compare_and_swap("main", first.version, root(b"two"))?;
assert_eq!(refs.get("main")?, Some(second));

// A writer that still holds the first version lost the race.
let lost = refs.compare_and_swap("main", first.version, root(b"three"));
let Err(Error::Conflict { current }) = lost else { panic!("expected a conflict") };
assert_eq!(current, Some(second));

refs.delete("main", second.version)?;
assert_eq!(refs.get("main")?, None);
# Ok::<(), Error>(())
```

## Contract

| Call | Succeeds if | Then |
| --- | --- | --- |
| `get` | always | returns the head, or `None` |
| `create` | the name has no head | the name has the root and a new version |
| `compare_and_swap` | the name is at the expected version | the name has the root and a new version |
| `delete` | the name is at the expected version | the name has no head |
| `list` | always | returns the heads under a prefix, in byte order of their names |

- Each write is one atomic step. A write whose condition does not hold changes
  nothing and returns `Error::Conflict` with the head that it found.
- **A version is never used twice for a name**, even if the name goes back to
  an earlier root or is deleted and created again. A writer that holds an old
  version can therefore never overwrite newer work.
- Compare versions only for equality, and only at the name they were read for.
  They are text for other processes: a [`Version`] parses from what it prints.
- **After `Error::Backend` a write may have been applied.** Read the name again
  before you decide what to do.
- A name has 1 to 256 bytes of UTF-8, and any character is allowed. A prefix is
  plain text, so `a` also finds `ab`. End a prefix with `/` to list a directory.
- A ref does not check that its root is stored. Store and flush every block of
  a root before you publish it, and keep the blocks of a current root when you
  collect garbage.
- Calls block. In async code, run them on a thread for blocking work.

The rules are those of the Lean model
[`RefLaws`](https://github.com/hiloopai/covalence/blob/main/prototypes/cas-provider-laws/RefLaws.lean)
for one name at a time. Its `write_increments` and `old_version_rejected` state
that versions are never reused. The model also has batches that move several
names in one step. This contract leaves them out, since S3 cannot do that.

## Stores

- [`MemoryRefs`] forgets everything when it is dropped.
- `sqlite::SqliteRefs`, with the `sqlite` feature, keeps refs in a SQLite file.
  The file can also hold the blocks of `covalence-cas-sqlite`. A commit of a
  ref then also makes the blocks durable that were stored before it.
- `sqlite::Table`, with the same feature, is a table of refs inside your own
  transaction. Use it to move a ref together with your other rows.
- `s3::S3Refs`, with the `s3` feature, keeps each ref in one S3 object and
  moves it with conditional writes. Give it a prefix of its own.

`tests/conformance.rs` holds every store to the same suite. Copy it to check
your own.
