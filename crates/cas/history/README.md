# History indexes

Check an immutable source part against its length and SHA-256, then index it
in a [content-addressed store (CAS)](https://docs.rs/covalence-cas-trait/).
A [content identifier (CID)](https://dasl.ing/cid.html) names bytes by hash
and codec. [DRISL](https://dasl.ing/drisl.html) encodes
[DASL](https://dasl.ing/) values and their links.

Keep the source pin independently of the returned manifest. Verification
replays a trusted adapter in a scratch store and checks that the original
store has the complete derived graph. Readers assume the caller has checked
the manifest. The [format guide](../../python/history.md) describes the
Wikipedia, Common Crawl and OpenStreetMap profiles.

For ordered event logs, the [`events`] module indexes verified records and
the latest link per subject under one immutable root. The caller supplies
the event schema in a callback.

Use [`appview`] to define document indexes, select applicable revisions,
plan a batch of reads and fold events into net row replacements in memory.
Callers supply a consistent snapshot, pure event reducers and any persistence
or synchronization.
