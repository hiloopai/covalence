# History part manifest v1

`load(store, source, adapter, data)` checks the size and SHA-256 of an immutable
part, retains the exact bytes in the [CAS](README.md#terms), and returns a
manifest only after translation succeeds. `verify(store, source, adapter, m)`
checks the retained bytes against the caller's pin, replays in scratch, compares
the entire manifest and follows all derived DRISL links with checked reads.
It never fills in missing blocks in the tested store. Both calls need memory
for the compressed part; verification also needs space for an in-memory copy
of the projection. The manifest is a client document, not a CAS block format.

```python
from dataclasses import asdict
import json
from covalence import Cas
from covalence.history import Source, load, verify
from covalence.history.wikipedia import Wikipedia, restore

# source.json pins upstream, version, size (bytes), sha256 and attribution.
source = Source(**json.loads(source_path.read_text()))
cas = Cas.sqlite(db_path)
m = load(cas, source, Wikipedia(), archive_path.read_bytes())
manifest_path.write_text(json.dumps(asdict(m)))
verify(cas, source, Wikipedia(), m)
old = restore(cas, m, page=1, revision=2)
```

`Manifest.from_dict` reads the JSON envelope. `schema` is `covalence.history/v1`;
`source` carries the five pin fields above. `raw_root` is the compressed part's
raw BLAKE3 CID. Adapters declare `input_schema` and `translation` and return a
`Projection` with named `roots` (CID strings) and an adapter-specific `cursor`.
The envelope, source and projection require exactly their declared fields. The
source size is a nonnegative JSON integer and its SHA-256 is 64 lowercase hex
digits. The other source fields, input schema and translation are strings.
Cursor keys are strings; values are strings or integers. Neither booleans nor
floating-point numbers stand in for integers, even when they compare equal in
Python. `verify` checks these types again on an in-memory manifest before replay.
The caller retains the manifest separately. Re-importing a part reuses identical
blocks. An interruption can leave blocks without a manifest; restart by replaying
the pinned part. The cursor identifies the completed part in conjunction with
`source`; it is not a seek position inside a bzip2 stream.

## `wikipedia.main-slot/v1`

- Input: [MediaWiki Content File Exports](https://dumps.wikimedia.org/other/mediawiki_content_history/readme.html),
  one or more complete bzip2 members forming one UTF-8 export-0.11 XML document.
  A truncated member or trailing non-member bytes fail import even if the raw
  part matches its pin. The projection covers main-slot text. Extra
  content slots fail import. Original XML, including attribution and unprojected
  fields, stays recoverable from `raw_root`.
- The `history` root is a standard Prolly map, keyed by a big-endian 8-byte page
  ID, or the concatenated page and revision IDs (16 bytes). IDs fit a nonnegative
  signed 64-bit integer. Duplicate keys fail import. No parent in the XML maps
  to null; an explicit parent ID of zero stays zero. A parent need not occur in
  the part. The cursor requires `boundary: end-of-part` and the nonnegative
  integers `pages` and `revisions`, with no other fields.
- Page value: `[page_offset, [[timestamp, revision_id], ...]]`, sorted by time
  then ID. `page_at` queries this part only; ties select the greatest revision ID.
  Imported and query timestamps must be real Gregorian dates in years 0001–9999,
  with whole seconds in UTC (`YYYY-MM-DDTHH:MM:SSZ`, seconds 00–59).
- Revision value: `[parent, timestamp, revision_offset, text]`. Each offset is
  zero-based, in the **decompressed XML bytes** of this manifest's raw root, at
  the opening `<page>` or `<revision>` tag. It is not an offset in encoded text.
- `text` is a raw CID for the UTF-8 encoding of XML character data (including a
  CID for the empty byte string), `"suppressed"` for a deletion marker, or
  `"absent"` for a missing element or an empty stub with a location, a positive
  declared length, or an ID without a declared zero length. The index never
  substitutes empty bytes for a missing block. XML entity expansion and newline
  handling can make the byte count differ from the XML `bytes` attribute.

The [small manifest vector](tests/history-v1.json) pins roots and restored
digests. Regenerate with `python3 crates/python/tests/history_fixture.py` using
this checkout's binding. The [Lean model](../../prototypes/cas-provider-laws/HistoryText.lean)
proves text-state round-trip under checked storage and gives the separate
missing-block case. It does not model the XML parser, hashes or SQLite.
[`HistoryInput`](../../prototypes/cas-provider-laws/HistoryInput.lean) models typed
count replay, Gregorian field bounds, and completion across bzip2 members. Its
[vectors](../../prototypes/cas-provider-laws/vectors/history-input.json) exercise
the decoder, importer and query API. JSON tokenization, bzip2 and XML decoding
are library assumptions, not proved parsers.

## Wikipedia release manifest v2

`covalence.history.wikipedia_release.ingest` indexes a pinned export-0.11
part and stores a DRISL release manifest in the CAS. Keep its CID to reopen it
with `Release.open`. Pass that CID as `previous` when importing the next
release into the same store. The manifest links the prior manifest and the
current Prolly index. It records the current source pin, page and revision
counts, and checkpoint interval. The source archive stays with the caller.
Use the v1 loader above when the original compressed part must be stored.

- Revisions with the same page ID, revision ID, parent, timestamp, text state
  and text digest reuse the previous text reference. Current offsets always
  describe the current part. Queries use the selected release's index, so a
  missing or suppressed revision in that release cannot fall back to text
  from an older release. Open the older manifest explicitly to query it.
- Full text blocks use raw CIDs. A delta is a DRISL block containing a link to
  a full or delta base, a byte count to keep from each end of the base, and the
  replacement bytes between them. The index records the reconstructed text
  digest and chain length. The writer prefers an available parent, then the
  preceding available occurrence when it is the immediately preceding
  revision in the XML. It stores full text if the encoded delta would be as
  large as the text or the next hop would reach the checkpoint interval.
- The default checkpoint interval is 16, with a maximum of 15 delta hops.
  The initial interval can be 1–32 and applies to all linked releases.
  Interval 1 stores full text. Readers check every block and the final text
  digest, and reject missing blocks or chains of the wrong length.
- If import stops early, replay the same pinned compressed part with the
  same previous manifest and settings. Import starts again at byte zero,
  reusing committed blocks. It returns a manifest only after the entire
  part and index are complete.

## Common Crawl and OpenStreetMap parts

`history.commoncrawl.CommonCrawl` takes one complete compressed CDXJ block, a
zero-based row, the WARC filename and compressed byte offset. Pass the matching
single gzip WARC member to `load` with its own trusted `Source`. `lookup` takes a
sequence of verified manifests, an exact URL and an inclusive UTC cutoff. It
returns the decompressed WARC record, including its terminator, plus the digest-
checked HTTP entity. This profile accepts SHA-1/base32 digests and HTTP bodies
stored directly after the headers. A revisit with no matching retained response
returns its original record with `state='unresolved-revisit'`, never empty text.

`history.osm.Osm` takes the replication feed URL, sequence, UTC cut and a
baseline flag. A baseline uses Geofabrik's zlib PBF profile and requires
`osmium-tool` on `PATH`. The compressed source and header cut are checked. Change
parts use single-member gzip osmChange 0.6; supply the sequence and time from
the matching pinned regional state file. The source ordinal counts objects in
decoded order from zero. `history` returns observed versions (including a
regional deletion marker), not earlier, redacted or intermediate versions the
source never delivered. `bbox` scans the retained geometry at an exact published
cut, using inclusive integer longitude/latitude in ten-millionths of a degree.
A way matches when it has a live node in the box; a segment crossing alone does
not qualify. Missing way-node references are listed. Relations are searchable
by ID but have no spatial projection. Replay of an identical manifest for an
already seen sequence is idempotent. A missing baseline or an invalid chain
raises `SequenceError` with the expected and received sequence numbers. Queries
outside the exact published cuts raise `ValueError`.

Both readers assume manifests have already passed `verify` against independent
source pins and adapters. Stores and manifests are the same as for Wikipedia.

## OpenStreetMap full-history archives

`OsmHistory` accepts one bounded [OSM history PBF](https://wiki.openstreetmap.org/wiki/PBF_Format)
with the history flag and zlib blobs. It uses `osmium-tool` on `PATH` and
accepts up to 64 MiB of expanded PBF frames. Supply the source's UTC cutoff
as `through`. The cursor records the cutoff, distinct objects and version
count, and the `history` root links the point index and ordered history shards.
Replaying the same checked source and cutoff reuses identical blocks.

```python
from covalence.history import load, verify
from covalence.history.osm import Archive, OsmHistory

adapter = OsmHistory(through="2024-05-31T23:59:59Z")
manifest = load(cas, source, adapter, data)
verify(cas, source, adapter, manifest)
archive = Archive(cas, manifest)
state = archive.object_at("node", 123, "2024-05-01T00:00:00Z")
area = archive.bbox("2024-05-01T00:00:00Z", (74138600, 437328500, 74140500, 437331500))
```

- `object_version` reads an exact version number. `object_at` selects the
  latest eligible version at the inclusive UTC timestamp, breaking ties by
  greatest version number. A query after `through` fails.
- `visible` and `deleted` carry the observed version. `absent` means there is
  no eligible version in the archive. A missing version between observed
  versions, or before the first observed version if it exceeds one, produces
  `version-gap`. A time strictly between the two observations around a gap,
  or before a missing prefix's first observation, produces the same status.
  Gap endpoints carry observed state. The archive gives no exact edit time
  for an omitted version and may omit versions for reasons such as a redaction
  or a regional extraction cut.
- `snapshot` returns all live nodes, ways and relations plus gaps. `bbox` uses
  the same vertex and E7 bounds rule as the regional reader and includes way
  vertices in reference order. Both report unresolved references across the
  full snapshot, including relation members. `Snapshot.require_references()`
  raises `MissingReferenceError` with the referring object, target and target
  state when a complete reference graph is required.
