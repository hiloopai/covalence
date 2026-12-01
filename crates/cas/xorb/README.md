# Xorb packs and large blobs

Pack FastCDC content-defined chunks into [Xet Xorb v1][xet] objects of at
most 64 MiB. Read individual chunks or byte ranges using the Xorb index.
The codec supports bare chunk streams and v1 objects with an indexed footer.
Footer hashes cover decoded chunks. To authenticate a whole wire object, check
its bytes against a trusted content identifier (CID).

A content-addressed store (CAS) keeps blocks under [CIDs][cid]. The large-blob
API writes each Xorb under a raw BLAKE3 CID and stores a manifest in
[DRISL][drisl], the deterministic encoding from
Data-Addressed Structures & Links ([DASL][dasl]). The manifest uses the BDASL
profile for BLAKE3 links. Its whole-blob digest is a byte string, so traversal
follows only links to stored objects.

Pack writes bound data buffering to one Xorb plus a chunking window and
accumulate manifest metadata in memory. A failed write may leave unreferenced
blocks. Full reads check the whole-blob CID before reporting success and can
already have written data if verification fails. Range reads authenticate
whole intersecting CAS blocks and decompress only intersecting chunks.
`XorbStore::open` retains the decoded manifest for repeated range reads.
Opening a manifest or an Xorb index reads its metadata once. Range lookups
binary-search the stored byte offsets.

A version 1 manifest is the DRISL list
`[1, blob_digest, total_bytes_le, slices]`. The BLAKE3 digest is a 32-byte
string, and the total is an eight-byte little-endian unsigned integer stored
as a byte string. Each slice is the list
`[xorb_link, chunk_start, chunk_end, uncompressed_len]`. The link is a raw
BLAKE3 CID, and the remaining fields are integers. The ending chunk index is
exclusive. Slices occur in blob order and may refer to a physical chunk more
than once.

[xet]: https://huggingface.co/docs/xet/xorb
[cid]: https://dasl.ing/cid.html
[dasl]: https://dasl.ing/
[drisl]: https://dasl.ing/drisl.html
