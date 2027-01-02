# Verified block clients

Read, write and cache verified blocks in a content-addressed store
([CAS](https://docs.rs/covalence-cas-trait/)).

A [CID](https://dasl.ing/cid.html) identifies bytes by hash and labels
them with a codec. [DASL](https://dasl.ing/) describes linked values.
[DRISL](https://dasl.ing/drisl.html) is their canonical binary encoding.
[BDASL](https://dasl.ing/bdasl.html) admits BLAKE3 as well as SHA-256 links.

## Store a chunked file

```rust
use covalence_cas_client::{BlockWalk, ChunkedFile, FactCache, VerifiedCas, get_drisl};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::PutDrisl;
use covalence_lib_cache::MemoryLruCache;
use covalence_lib_cid::Sha256;
use covalence_lib_dasl::DecodeProfile;

let client = VerifiedCas::new(MemoryCas::default())
    .with_cache(FactCache(MemoryLruCache::new(1024, None)));
let mut data = &b"abcabc"[..];
let sha256 = *Sha256::of(data).digest();
let file = ChunkedFile::store(&client, &mut data, 6, sha256, 3)?;
// Opt in only when all readers understand v2.
let file = file.with_block_size(3)?;
let root = client.put_bdasl(file.to_value().encode()?.into())?.into();
let value = get_drisl(&client, root, DecodeProfile::Bdasl)?.unwrap();
let file = ChunkedFile::from_value(value)?;
assert_eq!(file.block_size(), Some(3));
assert_eq!(file.read_range(&client, 2, 5)?, "cab");
let mut reader = file.reader();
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
  It forwards a batch of writes together and verifies the complete list
  of receipts in input order before filling the cache.
  Wrap an in-memory cache in [`FactCache`] to reuse immutable verified
  blocks. Byte-only caches require a fresh digest check on every hit.
  Give each upstream authority its own cache. A hit bypasses fresh
  upstream access and availability checks. Use [`StoreCache`] for
  a writable local store such as SQLite.
- [`BlockRead::verify`] checks bytes supplied by a caller. With the `batch`
  feature, `verify_blocks` checks a whole response in request order.
  Missing and corrupt blocks retain only the requested CID.
- [`Traced`] records a `tracing` span for each operation of a store.
- [`ChunkedFile`] names an ordered list of separately stored blocks.
  Its default DRISL map has `type = "covalence.chunked-file.v1"`, a byte count
  `size`, 32 digest bytes `sha256` and a list of raw BLAKE3 links
  `blocks`. Empty files have no links. Short reads are combined on
  write. An import failure can leave unreferenced blocks.
- [`ChunkedFile::with_block_size`] switches to `covalence.chunked-file.v2`
  and adds the integer `block_size` (1 byte to 4 MiB). All blocks except
  the last must have that length. Use the same size as at upload. Older
  readers reject v2. The block links stay the same; the manifest CID changes.
- [`ChunkedFile::read_range`] and [`ChunkedFile::read_range_async`] take
  a start and exclusive end. They check the CID and length of each fetched
  block, not the whole-file SHA-256. Trust the manifest for the layout.
  For v2 they fetch only intersecting blocks. For v1 they scan from the
  start through the requested end, since block lengths may vary.
- Streaming verifies each block before returning it. Read through the
  end to check the complete file's length and SHA-256. Earlier bytes
  can already have been delivered if a later check fails.
- [`BlockWalk`] verifies a linked graph, counting each full CID once.
  It follows the serialized links of DRISL records. Application schemas,
  file-wide checks and access decisions belong to the caller.
- The file reader and graph walker check size limits after each whole
  block is fetched. Bound incoming transfers at the provider if needed.

## Exchange missing blocks

Use [`exchange::BlockTransfer`] at each endpoint. Keep the same instances
across batches to limit the whole transfer. The graph and the transfer can
have different budgets.

```rust
use covalence_cas_client::exchange::{BlockTransfer, Limits, read_path, verify_closure};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Put, PutDrisl};
use covalence_lib_dasl::Value;

let source = MemoryCas::default().into_dyn();
let target = MemoryCas::default().into_dyn();
let leaf = source.put("hello".into())?;
let record = Value::List(vec![Value::Link(leaf.cast()?)]);
let root = source.put_bdasl(record.encode()?.into())?.into();
target.put("hello".into())?;

let limits = Limits { max_blocks: 16, max_bytes: 4096, max_block_bytes: 512 };
let mut sender = BlockTransfer::new(2, 1024, limits);
let mut receiver = BlockTransfer::new(2, 1024, limits);
let inventory = verify_closure(&source, &[root], limits, 1)?;
for offer in inventory.chunks(sender.max_offer()) {
    let wanted = receiver.missing(&target, offer)?;
    assert_eq!(wanted, [root]);
    let blocks = sender.send(&source, offer, &wanted)?;
    let receipt = receiver.receive(&target, &wanted, blocks)?;
    sender.acknowledge(&receipt)?;
}
assert_eq!(verify_closure(&target, &[root], limits, 1)?, inventory);
assert_eq!(read_path(&target, root, &[root, leaf], limits)?, "hello");
# Ok::<(), Box<dyn std::error::Error>>(())
```

- Establish the expected roots and permission to use each full CID before
  probing shared storage. Give the verifier a store restricted to the
  permitted reads. Probes and reads use full CIDs.
- CIDs within an offer must be distinct. The missing list preserves order.
  When receiving, supply the locally requested CIDs. All digests and DRISL
  encodings must pass before the first write. Store receipts must match the
  raw keys in order, including the hash function. A BLAKE3-only writer
  cannot accept SHA-256 blocks.
- A receipt acknowledges a batch. Verify the destination closure before
  publishing a root. The caller handles retention and any partial writes
  from a failed store operation.
- Limits count payload bytes. Bound messages separately at the transport.
  Verified reads use retained facts or request a range with one extra byte
  to detect overflow. Providers without native ranges can fetch the whole
  block first.

## Typed records

Enable `records` to project Serde structs into checked DRISL blocks.
`record::Record` verifies a block against its link before decoding and
requires the decoded fields to reproduce the original value.
`record::Reference` retains native links in the block and uses CID text
in human-readable Serde formats.
