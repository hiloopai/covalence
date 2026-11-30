# redb content-addressed cache

Store BLAKE3 blocks in a local [redb](https://docs.rs/redb/) database or in memory.

A content-addressed store (CAS) names each block by its bytes. A
[content identifier (CID)](https://dasl.ing/cid.html) also names the hash
function and a codec. [DASL](https://dasl.ing/) defines linked values and
[DRISL](https://dasl.ing/drisl.html) is their deterministic encoding.
Raw and DRISL CIDs with the same BLAKE3 digest refer to one stored block.
Writes return raw BLAKE3 CIDs. Reads by other hash functions miss.
Whole-block reads through `Get::get` and `GetExt::get_fact` check the digest.
Size and range reads use the stored value without hashing the whole block.

```
use covalence_cas_redb::RedbCas;
use covalence_cas_trait::{Get, Put};

let cache = RedbCas::in_memory()?;
let key = cache.put("cached bytes".into())?;
assert_eq!(cache.get(&key)?.unwrap().as_ref(), b"cached bytes");
# Ok::<(), covalence_cas_trait::Error>(())
```

The file cache commits durably by default. Deferred writes become durable
at the next successful immediate commit, including an explicit
`RedbCas::sync`. A crash before that point can discard deferred writes.
Use one open handle per file and clone it to share the cache between threads.
The async trait methods perform local I/O synchronously, like the SQLite
store. Run them on a blocking worker when using an async executor.

The application controls eviction through `RedbCas::remove`. It should
retain authoritative copies elsewhere and handle misses. Removing a block
frees space for reuse. Compaction can also reclaim file space. Compaction
and integrity checks run exclusively across clones.
