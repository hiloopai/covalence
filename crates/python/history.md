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
  one or more complete bzip2 members forming a single export-0.11 XML document.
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
by ID but have no spatial projection. Adjacent identical manifests are
idempotent; a conflicting sequence, gap, mixed feed or non-cut time is an error.

Both readers assume manifests have already passed `verify` against independent
source pins and adapters. Stores and manifests are the same as for Wikipedia.
