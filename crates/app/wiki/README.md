# Pinned wiki catalogues

Build a small searchable library from a generalized [ObjectIndex commit](../../cas/object-index/README.md). A content-addressed store (CAS) holds the records. A [CID](https://dasl.ing/cid.html) identifies immutable bytes; [DASL](https://dasl.ing/) describes values and links, and [DRISL](https://dasl.ing/drisl.html) encodes them.

## `vc.cov.wiki.catalogue.v1`

`Catalogue::scan` admits the caller's pinned history under its block, byte and row limits. It then walks the selected commit's **primary object map** in ascending 32-byte ID order. That map's root is the extraction source. Commits differing only in metadata or domain numbers can reuse all three blocks. Pass an already authorized store with stable reads.

| `kind` of object | Fields observed by the extractor |
| --- | --- |
| `paper` | Nonempty `title` and `doi` strings, a raw BLAKE3 `pdf` link and a `note` byte string naming a note in this state. |
| `article` | Nonempty `title`. |
| `note` | Its ID makes it a valid relation target. |

Other fields are application data. Unknown kinds, missing required fields, duplicate DOI keys or dangling note IDs fail the entire scan. Comparisons are exact, with no case or Unicode normalization. A PDF link identifies bytes; the extractor does not parse the PDF format.

Each output is a canonical DRISL/BLAKE3 map with exactly `{source: <primary map link>, extractor: "vc.cov.wiki.catalogue.v1", kind, rows}`. For `doi`, rows map strings to paper IDs. For `name`, rows map titles to ascending lists of all matching IDs; empty buckets are omitted. For `relation`, rows are `[paperId, noteId]` pairs in ascending paper order. IDs are byte strings, not content links. Any change to these rules requires a new extractor version.

`Catalogue::verify` checks a supplied CID against the requested kind and a fresh local replay and reads the exact named bytes. Supplying plausible rows or copying another snapshot's provenance is insufficient. This is a full-scan local pilot; it does not issue signatures, accept remote code, or implement an incremental index.

## Reading a version

The `library` example writes two commits to SQLite, importing the supplied paper PDF and a revision result with its source manifest, query and independent XML-reader output. `examples/views.py` opens one commit per invocation. Import `notebook(cas, commit, paper_id)` for a notebook cell or run `python views.py {notebook,files,wiki} DATABASE COMMIT PAPER_ID_HEX OUTPUT`. The file view writes Typst source, JSON and the original PDF; the wiki view writes HTML. A note targets a stable article ID and revision in the same state. Old commit links keep their meaning when the renderer changes.
