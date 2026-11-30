# Raw SHA-1 alias maps

`RawSha1Map` indexes the raw BLAKE3 content identifiers
([CIDs](https://dasl.ing/cid.html)) observed for each SHA-1 digest. Both
hashes cover exactly the input bytes. A SHA-1 match is a lookup hint, not
proof that two byte strings are equal. The underlying Prolly map stores
aliases, not the target bytes.

`merge` returns a new map and reports differing target sets under shared
keys. Identical mappings need no report. No candidate wins a conflict:
`targets` on the merged root still returns all of them.

Each key is a 20-byte digest. Its value is a single raw BLAKE3 link, or a
list of two or more such links in strictly increasing CID order. Reopening a
root does not verify the whole map: lookups check the value they return, and
merge checks the entries it imports or combines. An alias read from another
store is a claim, not verification of the target bytes.

## Reproduce the SHAttered test

The default tests use two 320-byte prefixes from the existing CID test
fixtures. To test the **complete** PDFs (a different SHA-1), run from the
workspace root:

```sh
export SHATTERED_DIR="$(mktemp -d)"
for n in 1 2; do
  curl -fsSL "https://shattered.io/static/shattered-$n.pdf" -o "$SHATTERED_DIR/shattered-$n.pdf" || exit 1
done
cargo test --locked -p covalence-cas-rosetta --test merge shattered_full_pdfs -- --ignored --exact --nocapture
```

The test checks the files against fixed raw BLAKE3 CIDs and reports the two
targets returned by merging independently built maps. Neither Git blob
framing nor collision-detecting SHA-1 is used.
