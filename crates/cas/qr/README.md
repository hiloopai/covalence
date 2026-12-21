# QR CAS Explorer

`cas-qr` encodes, renders and inspects references to immutable blocks over
public HTTP. A content-addressed store (CAS) keeps blocks under keys derived
from their bytes. A [content identifier (CID)](https://dasl.ing/cid.html)
specifies the hash and how to interpret the bytes.
[Data-Addressed Structures & Links (DASL)](https://dasl.ing/) defines the data
model. [DRISL](https://dasl.ing/drisl.html) is DASL's deterministic encoding.

```sh
cargo build --locked -p covalence-cas-qr
cid=bafkr4ihgnra6g67vkmhwq5tzcdonylj6z3ndvqheq3qr3tzvmoxg2lu2qi
tag=$(target/debug/cas-qr encode "$cid")
target/debug/cas-qr decode "$tag"
target/debug/cas-qr render "$tag" --format svg > block.svg
target/debug/cas-qr resolve "$tag" --json
```

`encode` uses `https://public-cas.autoresearch.inc` by default. Use `--origin`
to choose another origin. `encode` writes the tag to stdout and the QR budget
to stderr. `decode` shows the URL of the encoded root. For an object,
`resolve` reports the URL and CID of the bound payload. Use `--ecc l|m|q|h`
and `--max-version 1..40` with `encode` and `render`. They default to ECC M
with a version 12 ceiling. The
wire text uses QR byte mode. The budget reports the capacity of byte mode and
alphanumeric mode at the ceiling, plus the actual version and matrix size.
SVG and terminal output add a four-module quiet zone. Use a light terminal
background with a dark foreground for scanning Unicode or ASCII output.

## Tag format

Version 1 starts with `cq1:`, followed by `r` for raw or `d` for DRISL
and the block's BLAKE3 digest. Digests and 256-bit identities use 52
lowercase, unpadded RFC 4648 base32 characters. CLI identity arguments and
inspection reports use lowercase hexadecimal.

Optional fields appear in this order, each at most once:

| Field | Value |
| --- | --- |
| `;h=` | HTTPS authority as serialized by the URL origin, omitted for `cas.autoresearch.inc` |
| `;o=` or `;s=` | Object ID, with the root interpreted as a commit or snapshot respectively |
| `;a=` | Numbering domain ID, optionally followed by a dot and positive decimal slot, requires an object |
| `;p=` | Profile version followed by zero or more `/role:selector` steps |
| `;l=` | Observation law name |
| `;e=` | Peer DRISL digest, requires a law |

Names use lowercase ASCII letters, digits, periods, underscores and hyphens.
Selectors use `i` plus a decimal position, `k` plus an even number of
lowercase hexadecimal digits, or the typed member digest in the same form
as the root. Decimal numbers have no leading zeros except the position
`0`. Origins require HTTPS and omit credentials, paths, queries, fragments
and the default port. Tags include no whitespace or escaping and have a
2,953-byte wire limit. The selected error correction level and maximum
version usually impose a smaller limit.

Existing `cq1` tags without `;h=` still identify `https://cas.autoresearch.inc`.
To use the public read origin for those tags, re-encode them with the current
default origin. The explicit authority uses 30 more bytes, so a tag near the
QR capacity may need a higher `--max-version`.

## Verification

The public HTTP adapter uses HEAD for metadata and GET for bodies at
`/blake3/<digest>/bytes`. It verifies every GET against the requested
digest, uses a configurable 32 MiB per-body limit by default, and rejects
redirects. The CLI compares the payload's HEAD length to its checked GET
length. A custom HTTPS origin in a tag controls where the CLI sends requests.

Rust callers can also open a separate block endpoint with
`HttpCas::bearer(endpoint, token, max_bytes)`. It appends the raw BLAKE3 CID
to the configured base URL. Each PUT requires a 201 response and a verified
GET. The CLI never derives an authenticated endpoint from a tag.

Batches run serially by default. `HttpCas::with_read_concurrency` configures
a shared pool for both read and write batches. Each write waits for its
verified GET on the same worker. Receipts follow input order. If a batch
fails, some blocks may have been stored.

The library accepts a borrowed store, including an in-memory store. It checks
BLAKE3 facts and validates DRISL with the BDASL decoding profile, the
BLAKE3-linked variant. Object resolution checks the commit header or snapshot,
the binding at that snapshot, and the reciprocal domain rows when requested.
It verifies blocks read by the lookup. Commit parents and unrelated rows
are outside the lookup.

The resolver takes trusted profile and law definitions from the caller.
Assembly verification checks the root and each visited assembly's direct
children. A path descends only through a nested assembly profile declared
for the selected role. If the tag omits a profile, the primary layout selects its registered profile
by type tag. A peer layout is checked under its own registered
profile before applying the observation law to the two layouts. A law
without a peer is looked up without claiming equivalence. Library callers
can also provide a parent rule, claim, context commit and child proofs.

The CLI loads profiles from a local JSON array with `resolve --profiles FILE`.
For example, a profile with one ordered role holding raw blocks is:

```json
[
  {
    "id": "example.parts.v1",
    "identity_fields": [],
    "roles": [
      {"name": "parts", "membership": "ordered", "min": 1, "max": 8, "children": ["raw"]}
    ]
  }
]
```

Membership may be `ordered`, `keyed`, `set`, `sequence` or `multiset`.
Child alternatives may be `"raw"`, `{"record":"example.record.v1"}` for a
DRISL record with the given type tag, or `{"assembly":"example.parts.v1"}`
for a profile declared earlier in the file. The CLI offers the
`vc.cov.observe.same-fields.v1` law, which compares all top-level fields
besides `$type`. Application-specific predicates and parent rules use the
Rust API.
