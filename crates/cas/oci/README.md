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

[`Image::open`] rechecks original bytes and replays the selected layers, so
it requires a writable store. This library does not authorize reads, flush
blocks, publish refs or attest that an image is safe to run. The fetch
callback and store are supplied by the caller; the importer reads whole
compressed blobs, and [`Limits`] bounds accepted inputs. The layer projector
spools decoded bytes to a temporary file and keeps path metadata in memory.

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
- Supports byte names, regular files, regular-file hardlinks to existing
  targets, symlinks, directories, and `SCHILY.xattr.user.*` PAX attributes on
  files and directories (names up to 255 bytes, values up to 64 KiB).
  Directory and hardlink updates retain xattrs not
  named by the new header.
- Uses deterministic metadata for the root and implicit directories (uid/gid
  zero, `0755`, Unix epoch). Root directory headers do not change the root.
  Filesystem-induced times, access times and change times are not recorded.
- Rejects paths that leave the image or descend through a symlink, forward
  hardlinks, sparse formats, special files, and unsupported PAX features.
  Symlink target bytes are recorded but never followed by the importer.
  The accepted path limit is 4,096 archive bytes and 128 components; the
  Zstandard decoder accepts windows up to 128 MiB.

The portable tree can be mounted with the source-profile mount adapter. Such
a mount is read-only and does not expose the extended metadata or hardlink
identity; it is not an OCI runtime or a process-checkpoint format.
