# Record repositories

A **record** is a small typed document. A **repository** is one author's set of
records, each at a collection and a key. This crate keeps repositories in a
content-addressed store (CAS), which finds immutable bytes by their
[content identifier (CID)](https://dasl.ing/cid.html). It uses the names and
the write rules of the [AT Protocol](https://atproto.com/specs/atp).

```rust
use std::{collections::BTreeMap, sync::Arc};
use covalence_cas_memory::MemoryCas;
use covalence_cas_refs::MemoryRefs;
use covalence_cas_repo::{Error, LtHash, Repo, Swap, Write};
use covalence_cas_trait::Cas;
use covalence_lib_dasl::Value;

let note = |text: &str| Value::Map(BTreeMap::from([
    ("$type".into(), Value::String("com.example.note".into())),
    ("text".into(), Value::String(text.into())),
]));
let cas = MemoryCas::default().into_dyn();
let space = "at:space/did:plc:org/com.example.group/default".parse()?;
let refs = Arc::new(MemoryRefs::default());
let repo = Repo::new(cas.clone(), refs, "group/amy", space, "did:plc:amy".parse()?);

let path: covalence_cas_repo::RecordPath = "com.example.note/1".parse()?;
let first = repo.apply([Write::create(path.clone(), note("draft"))], None)?.snapshot;
let draft = first.get(&path)?.unwrap();

// Replace the record only if it is still the draft.
let edit = Write::put(path.clone(), note("final")).swap(Swap::Is(draft));
let second = repo.apply([edit.clone()], None)?.snapshot;
assert_eq!(second.read(&path)?, Some(note("final")));
assert!(matches!(repo.apply([edit], None), Err(Error::Conflict { .. })));

// A reader that has the first state catches up from the operations.
let mut state: LtHash = first.commit().state.clone();
for op in second.ops_since(&first)? {
    assert_eq!((&op.path, op.prev), (&path, Some(draft)));
    op.apply_to(&mut state);
}
assert_eq!(state.digest(), second.commit().state.digest());
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Model

- **Names.** `Did`, `Nsid`, `RecordKey`, `Tid`, `AtUri` and `Datetime` are those of
  [`proto-blue-syntax`](https://docs.rs/proto-blue-syntax), a community
  library. The tests hold them to the protocol's own
  [interop vectors](https://github.com/bluesky-social/atproto-interop-tests).
  [`SpaceRef`] and [`SpaceUri`] add the `at:space/` names of permissioned data.
- **Records.** A record is a map in [DRISL](https://dasl.ing/drisl.html), a
  form of CBOR with one encoding for each value. Its `$type` is its
  collection. This crate checks nothing else about it: validate a record
  against its [Lexicon](https://atproto.com/specs/lexicon) before you write it.
- **Commits.** Each [`Repo::apply`] makes one [`Commit`] of all its writes. A
  [ref](https://docs.rs/covalence-cas-refs) names the current one. A
  [`Snapshot`] reads the records at any commit.
- **Set digest.** A commit has the [`LtHash`] of its records, which readers can
  update from the [`RepoOp`]s alone. Two repositories with the same records
  have the same digest.
- **Record map.** A commit also links a Prolly map (a search tree whose shape
  depends only on its entries) of the records. It serves lookups, ordered
  lists, and the differences between any two states, without a log.

## Deleting

Deleting a record removes it from the current state. Its block stays in the
store, and earlier commits still link it. To remove the content too, erase its
block:

```rust
# use std::{collections::BTreeMap, sync::Arc};
# use covalence_cas_memory::MemoryCas;
# use covalence_cas_refs::MemoryRefs;
# use covalence_cas_repo::{RecordPath, Repo, Write};
# use covalence_cas_trait::Cas;
# use covalence_lib_dasl::Value;
# let note = Value::Map(BTreeMap::from([("$type".into(), Value::String("com.example.note".into()))]));
# let cas = MemoryCas::default().into_dyn();
# let space = "at:space/did:plc:org/com.example.group/default".parse()?;
# let refs = Arc::new(MemoryRefs::default());
# let repo = Repo::new(cas.clone(), refs, "amy", space, "did:plc:amy".parse()?);
# let path: RecordPath = "com.example.note/1".parse()?;
# repo.apply([Write::create(path.clone(), note)], None)?;
let applied = repo.apply([Write::delete(path)], None)?;
for cid in applied.ops.iter().filter_map(|op| op.prev) {
    // Equal records share a block, so check that no other path has it.
    let mut records = applied.snapshot.list(None)?;
    if !records.any(|record| record.is_ok_and(|(_, other)| other == cid)) {
        cas.erase(&[cid.raw_blake3().expect("records use BLAKE3")])?;
        assert!(!cas.has(&cid.into())?);
    }
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

- Other repositories, and blocks of other kinds, can hold the same bytes too.
  Only the application knows them all. A random or unique field, such as a
  time, makes a record's block its own.
- `Cas::erase` says which stores support it, and what it cannot reach.
- The erased CID stays in earlier commits. A CID confirms a guess of the
  content, so give short or guessable private records a random field.

## Limits

- Content uses BLAKE3 CIDs. AT Protocol networks use SHA-256 ones, so
  publishing there takes new CIDs and a new digest, which [`LtHash`] can
  compute. A commit here is not signed, has no MAC and is not a wire format of
  that protocol.
- Each commit is one move of one ref. Many writers of one repository take
  turns: batch their writes, or give each writer a repository of its own.
- Calls block. In async code, run them on a thread for blocking work.
