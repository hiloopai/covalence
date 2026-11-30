# Scoped block storage

This crate adds checked, access-scoped operations to a content-addressed
store (CAS): a store that names immutable bytes by a content identifier
([CID](https://github.com/multiformats/cid)). It does not issue credentials,
decide how a grant is derived from a root, or turn a miss into a proof of
absence.

- A view consults the caller's live authority before reading or staging a
  key, including on cache hits. Scope construction belongs at the trusted
  credential boundary, not at request decoding. Provider replies carry the
  same scope through a fallback; only misses allow trying a second provider.
- Unchecked bytes, provider-vouched bytes and locally checked facts are
  different types. A fact checks the byte name, not the codec or permission.
- An Iroh [Bao](https://github.com/n0-computer/bao-tree) response opens both
  the requested interval and the right edge before returning a checked
  range with an authenticated whole-object length. A proof stream reports
  a miss at open. A miss after opening leaves the stream incomplete.
  Completion requires ordered coverage and a successful EOF.
- A flat file name identifies the bytes; a manifest name identifies the
  encoded layout. A layout is associated with a flat name only after
  reconstructing and hashing its full byte stream.
- Profiled file reads use the filesystem codec's typed links with checked
  whole-leaf reads in the caller's view. A clipped read checks the extent
  before returning; a missing referenced block is not end-of-file.

The provider API is blocking. Use it off the async runtime thread with
blocking stores. The bounded async spool accepts an async reader but does
not release bytes before EOF and whole-object verification. It expects the
transport to have bounded any encoded input separately. The legacy streaming
adapter requires a source-side stored-byte limit in addition to its decoded
spool limit. Stores without that capability, including the S3 adapter, refuse
the bounded read rather than falling back to an unbounded transfer.

## Checked graph selection

`View::walk_bounded` visits each unique block in depth-first order and
charges each link occurrence. It uses the longest known suffix when it
reaches a shared node again. An edge back to an active node fails as a cycle.

`checked_export` follows native links in [DASL](https://dasl.ing/) values.
`NativeLinkDispatch` preflights the profile before schema validation and
enumerates [DRISL](https://dasl.ing/drisl.html) links in their serialized
order. Raw BLAKE3 payloads are leaves. Limits cover unique blocks, verified
bytes, maximum path depth, aggregate references, links per block, and work. Each logical
read, archive readback, decoder invocation, DRISL link extraction, and
authority or profile callback costs one unit. Pass external failures through
`conceal_external` to give denied and absent lookups the same response.

The archive, receipt, and extraction report appear together at a new path.
The report records the verified selection and budget usage. Keep the
receipt CID in a trusted place and pass it to `offline::Archive::receipt`
when reopening. The receipt describes the isolated copy and its selected
records. A completeness claim requires independently evaluated evidence.
The issuer binds an approved public scope label with `Scope::with_public_id`
and supplies the public selector, policy, and optional cut label.

`descend_hierarchy` can follow profile-defined roles, list positions, map
keys, and entity IDs resolved at a pinned cut. Its report counts every
serialized native link in blocks on the path, including duplicates, and
tracks entity resolutions separately.

```rust
use std::sync::Arc;
use std::time::{Duration, Instant};
use covalence_cas_checked::{
    Error, ExportOptions, GraphLimits, Legacy, NativeLinkDispatch, Operation, Scope, View,
    checked_export, offline::Archive,
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};

let store = MemoryCas::default().into_dyn();
store.put("leaf".into())?;
let root = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"leaf");
let scope = Scope::new("reader".into(), "library".into(), "private-grants".into(), 1,
    Instant::now() + Duration::from_secs(60)).with_public_id("export-scope".into())?;
let authority = Arc::new(move |_: &Scope, op: Operation, cid: &Cid| {
    if op == Operation::Read && *cid == root.into() { Ok(()) } else { Err(Error::Denied) }
});
let view = View::new(scope, authority, Arc::new(Legacy::local(store)));
let limits = GraphLimits {
    max_blocks: 1, max_bytes: 4, max_depth: 0, max_references: 0, max_links_per_block: 0, max_work: 16,
};
let dir = tempfile::tempdir()?;
let path = dir.path().join("projection.db");
let (receipt, report) = checked_export(
    &view, root, limits, &NativeLinkDispatch::new(&|_| false, &|_| false),
    ExportOptions {
        additional_roots: &[], selector: "one leaf", profile_version: "1",
        policy_id: "library-read", policy_version: "1", selection_version: "1",
        safe_cut_id: None,
    },
    &path,
)?;
assert_eq!(report.declared_blocks, vec![root]);
assert_eq!(Archive::open(path)?.receipt(receipt.cid()?)?, receipt);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Optional client controls

- `View::with_disk_cache` bounds the on-disk SQLite file and evicts least
  recently used whole blocks. Install it in a private directory reserved for
  that authority and scope. A reopened cache checks the persisted partition;
  every hit still checks both the CID and the live grant. Treat the file as
  scratch, not a durable store or a way to revoke access to copies already
  returned to a reader. It never prefetches or changes the range proof path.
- `View::prefetch` takes `None`, `Closure`, or `Hinted`. The caller supplies
  the ordered hints or typed roots, limits, and a callback to yield to demand
  between reads. There is no automatic scheduling, range coalescing, or
  bandwidth adaptation. Normal demand reads do not invoke prefetch.
- `offline::copy` can re-encode cold blocks in a standalone private copy of
  a declared root closure. It uses per-block zstd only when smaller and
  compares each decoded row to its source bytes before publishing. With a
  complete, authorized inventory of the same stable source, the report lists
  the out-of-closure objects and payload bytes that were not copied. Without
  an inventory, omissions are unknown, not zero. The copy does
  not reclaim the source, switch a live generation, or alter any CID or
  filesystem format. `offline::Archive` reads the result under the caller's
  live authority. Do not serve an untrusted or concurrently modified file.
