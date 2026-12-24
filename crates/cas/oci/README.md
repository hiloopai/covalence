# covalence-cas-oci

Store exact Open Container Initiative ([OCI](https://github.com/opencontainers/image-spec))
image bytes and project their ordered filesystem layers into a content-addressed
store (CAS). A [content identifier (CID)](https://dasl.ing/cid.html) names stored
bytes; [DASL](https://dasl.ing/) is the data model, and
[DRISL](https://dasl.ing/drisl.html) is its deterministic binary encoding.

The extended root is separate from the OCI index and manifest digests: launch
configuration such as `Entrypoint` does not change the filesystem's identity.
The portable filesystem root alone omits extended metadata and must not be
substituted for the extended root when comparing filesystems.

## Exact Bytes

[`import`] takes a pinned index descriptor and an explicit Linux platform.
It checks the digest and byte count of each original blob and the DiffID
(the digest of an uncompressed layer) for every runnable image. It projects
only the selected entry. The input is a flat OCI image index; nested indexes,
Docker media types and inline artifact manifests are not accepted. Use
[`import_with_referrers`] to bind an explicit list of OCI artifacts to the
index or its image manifests. This does not discover referrers or verify
signatures. [`Image::export`] emits every retained blob byte for byte. It
does not write an OCI layout or push to a registry.

[`import_platform`] takes an OCI image index, a Docker manifest list or a
single image manifest, and an `os/architecture[/variant]` selector such as
`linux/arm64/v8`. It fetches and checks only the selected path: the root,
one image manifest, its config and its layers. Attestation manifests and
entries for other platforms, such as Windows entries, are skipped without
being fetched, and [`Limits`] bound only what is fetched. It accepts OCI and
Docker schema 2 manifests and configs, OCI plain, gzip and Zstandard layers
and Docker gzip layers; Docker foreign layers are refused. The platform's
variant must match exactly: `linux/arm64` does not select `linux/arm64/v8`.

[`Image::open`] rechecks original bytes and replays the selected layers, so
it requires a writable store. This library does not authorize reads, flush
blocks, publish refs or attest that an image is safe to run. The fetch
callback and store are supplied by the caller; the importer reads whole
compressed blobs, and [`Limits`] bounds accepted inputs. The layer projector
spools decoded bytes to a temporary file and keeps path metadata in memory.

## Digest Map

[`Rosetta`] keeps OCI blobs byte for byte in the store, which names them by
BLAKE3, and maps each OCI digest to the blob's raw BLAKE3 CID, size and media
type in a Prolly map on the same store, with repository tags. Writes check
the OCI digest; reads check the BLAKE3 CID, the OCI digest and the size, so a
faulty store cannot substitute bytes. Each change gives a new root; earlier
roots stay readable. It is a building block for a registry; it serves no
HTTP and does not collect garbage.

## Recipe Changes

[`Change`] is a filesystem operation of a build step: write a file, make a
directory or symlink, remove a path, clear a directory or set metadata.
[`Projection::apply_changes`] applies changes directly.
[`Projection::record_changes`] also returns uncompressed OCI layer tars
that [`Projection::apply`] turns into the same filesystem. A layer starts at
each removal or clear, because a whiteout acts only on the layers below it.
Both paths refuse what a layer cannot carry exactly, such as names starting
with `.wh.`, and newlines or an `=` in an xattr name where a PAX record would
hold them. The Lean model `OciRecipe` proves the two paths agree; the tests
replay its vectors through both.

## Pinned recipes and convergence

[`ingest_recipe`] writes a versioned DRISL record with the original
Dockerfile, a build-context tree link, pinned OCI descriptors and the
declared build parameters. A recipe CID identifies inputs separately from
the imported image record. Put secret mount IDs in `secret_ids` and supply
values to the builder through its secret interface. Keep Dockerfiles,
contexts and build arguments free of secret values.

[`hash_build_context`] traverses a quiescent Unix directory using
[`.dockerignore` rules](https://docs.docker.com/build/concepts/context/#dockerignore-files).
The capture includes x1 file metadata and hardlinks. Linux captures
`user.*` extended attributes on regular files and directories. The root
directory is implicit. The CLI uses a Dockerfile-specific ignore file when
one is present beside the Dockerfile. The owners and times of a fresh checkout
differ from those of the last one. Use [`hash_reproducible_build_context`] to
give both the same root, and so the same recipe CID.

Admission checks literal `FROM` pins, earlier stage aliases, named package
contexts and `scratch`. For example, `FROM alpine@sha256:… AS base` needs
an entry for the full `alpine@sha256:…` operand in `bases`, while
`FROM base` reuses the stage. Admission refuses interpolated FROM operands,
heredocs and alternate frontend directive formats. Use a digest-pinned
standard `# syntax=` directive when specifying a frontend in the Dockerfile.
The harness selects the builder and applies the recorded export settings.
A package snapshot is a target-platform OCI image whose manifest, config,
layers and DiffIDs pass admission.

[`encode_canonical_tar`] writes the x1 projection as a PAX archive ordered
by the raw slash-separated path bytes. It clamps modification times above
the supplied epoch and retains earlier times. [`parse_canonical_tar`] checks
the exact format and stores the normalized filesystem. The source archive
and its DiffIDs retain their original bytes and identities.

[`descriptor`] checks the OCI config translation of `Entrypoint`, `Cmd`,
`Env`, `WorkingDir`, `User`, `ExposedPorts`, `Labels` and `StopSignal`.
[`to_oci_config`] returns a fragment with the selected platform and those
fields. It omits `created`, `author`, `history`, `rootfs` and every config
field outside the retained list. [`runnable_identity`] includes the
filesystem CID and these launch fields. Two images can share a filesystem
CID and have different runnable identities.

[`converge`] compares same-path regular files and their payload-chunk CIDs.
The optional shared-block ratio is present when identical files have at
least one payload chunk. [`verify_convergence_independently`] reopens both
extended roots, checks both Merkle trees and metadata maps, and compares
the actual file bytes and checked chunk identities.

### SQLite harness commands

Build the helper with `cargo build -p covalence-cas-oci --bin covalence-oci-recipe`.
The commands emit JSON and the CLI provides `--help` for all options.

```sh
covalence-oci-recipe --cas cas.db ingest-recipe --recipe inputs.json \
  --dockerfile ./context/Dockerfile --context ./context --input-layout ./pinned-inputs
covalence-oci-recipe --cas cas.db import-layout --layout ./first --recipe-cid "$RECIPE_CID"
covalence-oci-recipe --cas cas.db import-layout --layout ./second \
  --platform linux/amd64 --source-date-epoch 100
covalence-oci-recipe --cas cas.db converge --a "$FIRST_RECORD_CID" --b "$SECOND_RECORD_CID"
covalence-oci-recipe --cas cas.db scan-canary --canary-file ./canary \
  --layout ./first --layout ./second --log ./buildkit.log --recipe-cid "$RECIPE_CID"
```

The recipe parameters JSON contains `builder` (`buildkit_version`,
`frontend_digest`, `serialization`), `platform` and `source_date_epoch`.
Optional fields are `bases` and `package_snapshots` as arrays of name and
descriptor pairs, `build_args` as an object and `secret_ids` as an array of
strings. `serialization` holds `oci_mediatypes: true`,
`compatibility_version: 30`, `compression: "gzip"`, `compression_level: 6`
and `force_compression: true`. Repeat `--input-layout` for separate blob
directories. With no input layout, admission reads OCI digests already
indexed in the SQLite store. Use the returned `recipe_cid` and
`record_cid` as the identifiers in subsequent commands. When an OCI
layout has one unlabelled image manifest, the helper imports that manifest
directly and checks the requested platform against its config.

`scan-canary` takes the exact bytes in the canary file. It searches raw
outputs and gzip or Zstandard streams for verbatim bytes, standard and
URL-safe base64, and lower- and uppercase hex. The SQLite scan includes
every inline object visible to a read transaction. Exit status 0 means
clean, 1 means a match and 2 means an error. Reports omit the canary itself.

## Extended Profile

The experimental `vc.cov.fs.x1.oci.c20.f10` root is a DRISL list of the
profile tag, the portable filesystem root, and a Prolly metadata map root.
Keys in the map are filesystem path keys; an empty key names the root.
Values record numerical uid and gid, mode, mtime seconds and nanoseconds,
sorted extended attributes, and the least path key in a regular file's
hardlink group (or null for an unlinked entry). Equal file payloads alone
do not imply a hardlink. [`Rootfs::diff`] and [`Rootfs::apply`] store and
replay a basis- and result-bound overlay of portable and metadata edits.

- Plain, gzip and Zstandard tar layers apply from base to tip. Whiteouts
  remove entries from lower layers only; opaque markers remove lower children,
  not entries supplied by the same layer.
- Supports byte names, regular files, symlinks, directories, and
  `SCHILY.xattr.user.*` PAX attributes on files and directories (names up to
  255 bytes, values up to 64 KiB). Directory and hardlink updates retain
  xattrs not named by the new header. Global PAX headers are ignored.
- A hardlink to an existing regular file, in the same or a lower layer,
  shares its inode. A hardlink to a symlink copies the symlink. Link names
  resolve inside the image: a leading `/` names the image root.
- Uses deterministic metadata for the root and implicit directories (uid/gid
  zero, `0755`, Unix epoch). Root directory headers do not change the root.
  Filesystem-induced times, access times and change times are not recorded.
- Rejects paths that leave the image or descend through a symlink, forward
  hardlinks and hardlinks to directories, sparse formats, devices and FIFOs,
  and unsupported PAX features, including xattrs outside `user.*`.
  Symlink target bytes are recorded but never followed by the importer.
  The accepted path limit is 4,096 archive bytes and 128 components; the
  Zstandard decoder accepts windows up to 128 MiB.

The portable tree can be mounted with the source-profile mount adapter. Such
a mount is read-only and does not expose the extended metadata or hardlink
identity; it is not an OCI runtime or a process-checkpoint format.
