# Covalence OCI registry server

Serve [OCI Distribution v1.1](https://github.com/opencontainers/distribution-spec/tree/v1.1.1)
from a content-addressed store (CAS). A content identifier (CID) names CAS
bytes by their BLAKE3 hash. The registry checks those bytes before serving
them and uses SHA-256 for the digests on the wire.

Run `covalence-oci-serve --cas ./registry --bind 127.0.0.1:5000`. The
default loopback listener permits anonymous access. Use `--memory` for a
disposable registry. Deleting a tag or member leaves the original CAS block
available to other repositories.

For Basic authentication on loopback, set `COVALENCE_REGISTRY_PASSWORD` and
pass `--basic-user USER`. For scoped Bearer authentication, set
`COVALENCE_REGISTRY_TOKEN_KEY` to a unique secret of at least 32 bytes and
pass `--realm URL --service NAME`. To enable the fixture's `/token` realm,
also configure a Basic user and repeat `--grant repository:NAME:pull,push,delete`
for the repositories and actions that login may request. Use a private
network or TLS proxy for a non-loopback listener.

A blob is one CAS block. Uploads are capped at 512 MiB, manifests at 4 MiB.
The registry supports one byte range per request. On the first range read,
it checks the whole block against the CID, OCI digest and size. It keeps up
to 512 MiB of verified blob data in memory for subsequent ranges, evicting
the least recently used blobs first. Each request still checks access and
repository membership. Full GET and HEAD requests recheck the store.

Upload sessions live in the refs database and survive a restart.

Tags are listed in case-insensitive order. Concurrent writes to a tag use
the version observed before the request body is read. A stale request
returns HTTP 409 and publishes no manifest membership or tag.

To serve a closure retained by `covalence-oci pull` or
`covalence-oci pull-referrers`, point the server at the same CAS directory
and pass `--admit REPOSITORY@DIGEST`. Repeat the option for each image or
artifact root. This is a local operator action. The server rechecks the
entire closure and its digests before publishing repository membership.

## Measuring amplification

Run `cargo bench -p covalence-cas-oci-serve --bench shapes` for CSV from a
loopback server with an in-memory CAS. Each case starts a fresh server and
measures the upload separately:

- 1,000 full reads of a 128-byte blob.
- 20 seeded random 64 KiB ranges over a 2 MiB blob.
- One full read of a 16 MiB blob.
- One 4 KiB range over a 1 MiB blob, cold and warm.

Both range cases replay the same requests against the warm cache. `read_x`
and `write_x` divide CAS bytes (including catalog blocks) by HTTP payload
bytes uploaded or returned in that phase. A cold range can exceed 1× because
verification reads the whole blob. `calls_per_request` counts CAS calls,
not SQL statements or disk operations. Latency includes the client and
response checks; only counts and bytes are used for regression tests.
