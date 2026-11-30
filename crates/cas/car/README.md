# CAR archives

Read [IPLD Content Addressable aRchives][car] (CAR) and write CARv2 archives.
A content identifier ([CID][cid]) names a block by its codec and digest.
Archive roots are entry-point CIDs. A content-addressed store (CAS) retrieves
blocks by CID.

Use `CarStreamReader` for a forward-only source or `CarV2Reader` for a
seekable source. Both bound parsing and verify block contents. For HTTP,
`CarV2Builder` prepares a body with media type
`application/vnd.ipld.car; version=2`. `CarV2Writer` writes directly to a
seekable destination, buffering at most one framed block plus index metadata.

Archive CIDs must fit the workspace's CIDv1 representation, and read blocks
must use a digest that the workspace can verify. Archives require at least
one root, as does the underlying CARv1 header decoder. Closure export follows
links in the [DRISL][drisl] encoding of [DASL][dasl] values. Other codecs are
leaves. Import writes verified blocks as it goes. A later error can leave
earlier verified blocks in the store.

The writer sets the fully-indexed characteristic when it writes an index.
This is bit 0 in MSB-first wire order, encoded as `0x80` in the first
characteristics byte. Readers also accept the legacy low-bit encoding
(`0x01` in that byte). Other characteristics are reserved. The index bucket
layout follows [go-car][go-car], with bucket counts and bucket byte lengths.

```
use std::io::Cursor;
use covalence_cas_car::{CarV2Builder, CarV2Reader, CarV2WriteOptions};
use covalence_lib_cid::{Blake3, Fact, Packed32};

let block = Fact::<Blake3>::of("hello".into()).widen::<Packed32>();
let options = CarV2WriteOptions::default();
let mut builder = CarV2Builder::new(&[*block.claim()], &options)?;
builder.write_fact(&block)?;
let archive = builder.finish()?;
let mut reader = CarV2Reader::open(Cursor::new(archive), &options.limits)?;
assert_eq!(reader.get_fact(block.claim())?, Some(block));
# Ok::<(), covalence_cas_car::Error>(())
```

[car]: https://ipld.io/specs/transport/car/
[cid]: https://github.com/multiformats/cid
[dasl]: https://dasl.ing/
[drisl]: https://dasl.ing/drisl.html
[go-car]: https://github.com/ipld/go-car/tree/master/v2
