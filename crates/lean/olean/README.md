# Lean object files

Read Lean object file envelopes and inspect compacted runtime objects without
loading them into Lean.

A content-addressed store (CAS) keeps bytes under a
[content identifier (CID)](https://dasl.ing/cid.html), which describes their
codec and hash. This crate stores original `.olean` bytes without rewriting
them. Verifying a CID establishes byte integrity, not producer trust or proof
correctness.

## Disk and bytes

```no_run
use covalence_lean_olean::{Layout, Olean};

let artifact = Olean::read_path("Example.olean", Layout::Little64, 256 << 20)?;
println!("{:?}", artifact.header());
let root = artifact.object(artifact.root()?)?;
for reference in root.references() {
    println!("{:?}", artifact.object(reference)?);
}
# Ok::<(), covalence_lean_olean::Error>(())
```

`Header::parse` needs only a prefix. `Olean::parse` retains shared owned bytes;
`read`, `read_path`, and `read_blob` accept an explicit byte limit. `write_to`
round-trips the original file. Write to a temporary file and rename it when
materializing files that Lean may already have memory-mapped.

## CAS

```no_run
use covalence_cas_trait::Cas;
use covalence_lean_olean::{Layout, Olean};

fn round_trip(store: &dyn Cas) -> Result<(), covalence_lean_olean::Error> {
    let artifact = Olean::read_path("Example.olean", Layout::Little64, 256 << 20)?;
    let cid = artifact.put(store)?;
    let loaded = Olean::from_cas(store, &cid, Layout::Little64, 256 << 20)?
        .expect("just stored");
    assert_eq!(loaded.bytes(), artifact.bytes());
    loaded.write_to(std::io::sink())?;
    Ok(())
}
```

`afrom_cas` and `aput` provide async equivalents. Fetches use the CAS facade's
checked fact operations, including rejecting a fact for another key. Missing
blocks return `None`; malformed or corrupted blocks return errors. The CAS
limit is checked **after** fetching a complete verified block; it does not
bound allocation inside a store. Blob reads check the declared size before
requesting bytes and reject replies of a different length, but do not hash.

## Compatibility and limits

- Envelopes: legacy `oleanfile!!!!!!!` (observed in 4.0.0), v1 (4.10.0),
  and v2 (4.19.0 and 4.35.0-rc4). These are sampled versions, not a claim
  that every intervening release has been tested. Lean 3 is unsupported.
- Producer endianness and word size must be supplied: they are not encoded
  in the envelope. Header reading supports 32/64-bit, little/big-endian layouts.
- v3 closure snapshots are rejected explicitly; they are not ordinary v2
  module files. Unknown future headers are rejected as well.
- `same_build` compares recorded identity, not semantic compatibility.
  Legacy files have no revision and never pass this comparison.
- Object inspection supports little-endian 64-bit constructor pointer fields,
  arrays, immediate scalars and strings; other runtime tags are opaque.
  It does not infer Lean types, decode bignums, type-check declarations,
  deserialize extension payloads, or validate the entire graph.
- References remain logical addresses, never native pointers. Cross-part
  addresses must be looked up in earlier parts by the caller. Each inspected
  object is bounded by the retained bytes. No recursive traversal is performed.
- A parsed envelope or object is not a certificate that Lean can safely load
  the file. Even experimental snapshots share the same magic prefix.

See [Lean compilation and Lake caching](LEAN.md) for source references,
artifact families, practical workflow advice and a distributed CAS design.

## Semantic graph reader

`schema::Module` is the ported semantic decoder for Lean 4.35.0-rc4, including
ordered `.olean`, `.olean.server` and `.olean.private` parts. It supplies local
constant, expression and extension facts for graph extraction. It rejects other
producer versions; the historical envelope support above does not extend this
payload profile. The decoder is intended for trusted compiler artifacts and
currently has no general traversal budget for hostile cyclic runtime objects.
Its flattened names and shape hashes are not a lossless export representation
or kernel certificates. See [the checking investigation](../CHECKING.md).
