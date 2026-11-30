# Append-log recovery

This note describes the retired SQLite append-log experiment. The Lean model
and its generated vectors remain available.

The authority for readers after reopen is the separately checksummed commit
file, not the last parseable frame. One writer syncs the data, writes and syncs
a temporary commit file, renames it, syncs its parent, publishes the whole
index update and only then acknowledges. `AppendLog.lean` models those cuts
over any number of already acknowledged groups. Failed data fsync poisons the
writer; even a complete frame and failed rollback cannot publish that group.
A failed parent sync **after rename** is an unknown outcome, not failed data
fsync. Both directory outcomes preserve the prior prefix.

The proof assumes stable synced bytes, exclusive append, atomic rename and
correct hash/length validation. The reader sees a single index generation.
A corrupt committed prefix or inadmissible suffix refuses open without
changing the data or the commit boundary. A nonempty suffix shorter than the
48-byte header is torn, regardless of contents. At 48 bytes or more, recovery
requires the prefix of **one** frame, using these checks in wire order:

- Check magic, body length, its complement and the preceding chain tip. Refuse
  bytes beyond the aligned end, even if the next frame would be valid.
- For each record, the available low bytes of its little-endian length must
  allow the rest of the declared body to be filled exactly: at most 128 record
  headers of 36 bytes each and at most 4 MiB of payload in the whole group.
- Once a digest is present, it must be new in both the committed log and this
  group. Check BLAKE3 as soon as the full payload is present. For length zero,
  even a partial digest must match the same prefix of BLAKE3 of the empty string.
  For an unfinished nonempty payload the hash is unknown; recovery does not
  guess missing bytes or search the payload for frame magic.
- All padding bytes present must be zero. Once footer bytes are present,
  compare them with the same prefix of the frame checksum.

The first failed check refuses open, even with valid records later in the
file. If all available checks pass, discard the suffix up to and including a
whole uncommitted frame. Never install its records in the index.

`lengthFits_iff` proves the length check against the possible record counts.
`bad_record_refused` covers a failed length or full-payload check for any list
of following records. The model takes digest comparisons as observations; it
does not implement BLAKE3. The retired Rust vector consumer built writer-produced
frames, applied the specified byte changes and cuts, and compared both files
after reopen. The two malformed fixtures have a 68-byte body. One declares a `0xffffffff` payload, and one contains all
32 payload bytes with a bad digest but no footer. Both must be preserved.

### Recovery of a fragment shorter than the header

A 16-byte suffix with valid magic and inconsistent length fields is
discarded as a torn header. The committed prefix remains readable. A complete
48-byte header with the same inconsistent fields is refused and preserved.
