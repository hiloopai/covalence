# Verified block clients

Read, write and cache verified blocks in a content-addressed store
([CAS](https://docs.rs/covalence-cas-trait/)).

A [CID](https://dasl.ing/cid.html) identifies bytes by hash and labels
them with a codec. [DASL](https://dasl.ing/) describes linked values.
[DRISL](https://dasl.ing/drisl.html) is their canonical binary encoding.
[BDASL](https://dasl.ing/bdasl.html) admits BLAKE3 as well as SHA-256 links.

## Store a chunked file

```rust
use covalence_cas_client::{BlockWalk, ChunkedFile, VerifiedCas, get_drisl};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::PutDrisl;
use covalence_lib_cache::MemoryLruCache;
use covalence_lib_cid::Sha256;
use covalence_lib_dasl::DecodeProfile;

let client = VerifiedCas::new(MemoryCas::default())
    .with_cache(MemoryLruCache::new(1024, None));
let mut data = &b"abcabc"[..];
let sha256 = *Sha256::of(data).digest();
let file = ChunkedFile::store(&client, &mut data, 6, sha256, 3)?;
let root = client.put_bdasl(file.to_value().encode()?.into())?.into();
let value = get_drisl(&client, root, DecodeProfile::Bdasl)?.unwrap();
let mut reader = ChunkedFile::from_value(value)?.reader();
assert_eq!(reader.next_block(&client)?.unwrap(), "abc");
assert_eq!(reader.next_block(&client)?.unwrap(), "abc");
assert!(reader.next_block(&client)?.is_none());

// The graph visits the repeated block once.
let mut graph = BlockWalk::new(2, 1024);
graph.add_root(root)?;
assert_eq!(graph.next_block(&client)?.unwrap().0, root);
assert_eq!(graph.next_block(&client)?.unwrap().1, "abc");
assert!(graph.next_block(&client)?.is_none());
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Checks and limits

- [`VerifiedCas`] checks each read and each raw BLAKE3 write receipt.
  Give each upstream authority its own cache. A hit bypasses fresh
  upstream access and availability checks. Use [`StoreCache`] for
  a writable local store such as SQLite.
- [`ChunkedFile`] names an ordered list of separately stored blocks.
  Its DRISL map has `type = "covalence.chunked-file.v1"`, a byte count
  `size`, 32 digest bytes `sha256` and a list of raw BLAKE3 links
  `blocks`. Empty files have no links. Short reads are combined on
  write. An import failure can leave unreferenced blocks.
- Streaming verifies each block before returning it. Read through the
  end to check the complete file's length and SHA-256. Earlier bytes
  can already have been delivered if a later check fails.
- [`BlockWalk`] verifies a linked graph, counting each full CID once.
  It follows the serialized links of DRISL records. Application schemas,
  file-wide checks and access decisions belong to the caller.
- The file reader and graph walker check size limits after each whole
  block is fetched. Bound incoming transfers at the provider if needed.
