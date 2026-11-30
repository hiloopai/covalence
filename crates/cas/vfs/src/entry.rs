//! Directory entries and their DRISL encoding.

use std::fmt;

use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::ensure;

use crate::{EntrySnafu, Error, Profile};

/// The most bytes a symbolic link's target has.
pub const MAX_TARGET: usize = 4095;

const FILE: i64 = 0;
const EXECUTABLE: i64 = 1;
const SYMLINK: i64 = 2;
const DIRECTORY: i64 = 3;

/// The CID of a file manifest: the root of an index over a file's chunks, a
/// DRISL BLAKE3 CID.
///
/// A manifest names an *encoded chunk layout*: the file's bytes as one
/// profile cuts and indexes them. It does not name the byte stream: the same
/// bytes generally have another manifest under another profile, and
/// [`file::flat`](crate::file::flat) finds the name they share.
///
/// ```
/// use covalence_cas_vfs::{FileLink, ManifestCid};
/// use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, HashFn};
///
/// let record = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"an index node");
/// let manifest = ManifestCid::new(record)?;
/// assert_eq!(manifest.cid(), record);
/// assert_eq!(FileLink::try_from(record)?, FileLink::Manifest(manifest));
/// // A raw CID is a flat CID, not a manifest; a SHA-256 CID is neither.
/// assert!(ManifestCid::new(record.with_codec(Codec::Raw)).is_err());
/// let flat = Blake3::of(b"bytes");
/// assert_eq!(FileLink::try_from(Cid::<Bdasl>::from(flat))?, FileLink::Flat(flat));
/// let sha256 = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"bytes");
/// assert!(FileLink::try_from(sha256).is_err());
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManifestCid(Cid<Bdasl>);

impl ManifestCid {
    /// `cid` as a manifest CID, or [`Error::Entry`] unless it is a DRISL
    /// BLAKE3 CID. What it names is not read.
    pub fn new(cid: Cid<Bdasl>) -> Result<Self, Error> {
        ensure!(
            cid.format() == Format::DRISL_BLAKE3,
            EntrySnafu {
                reason: "a manifest is not named by a DRISL BLAKE3 CID"
            }
        );
        Ok(ManifestCid(cid))
    }

    /// The CID, to read the manifest's root block by.
    pub fn cid(self) -> Cid<Bdasl> {
        self.0
    }
}

/// The CID's text form.
impl fmt::Display for ManifestCid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A file's content link: one of two kinds of name, which are different
/// types so that one is not taken for the other.
///
/// - [`FileLink::Flat`] is the *flat CID* of the file's bytes: the raw
///   BLAKE3 CID of the byte stream. It names the bytes themselves, whatever
///   profile they are stored under.
/// - [`FileLink::Manifest`] names an encoded chunk layout; see
///   [`ManifestCid`].
///
/// A file of at most one chunk is stored as one raw block, and its content
/// link is its flat CID. A larger file's content link is a manifest. That a
/// flat CID and a manifest name the same bytes is established only by
/// reading the bytes under the manifest and hashing them:
/// [`file::flat`](crate::file::flat) and
/// [`file::verify_flat`](crate::file::verify_flat).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileLink {
    /// The flat CID of the file's bytes.
    Flat(Blake3),
    /// The file's manifest.
    Manifest(ManifestCid),
}

impl FileLink {
    /// The link as a generic CID, as it is encoded in an entry and used to
    /// read its block.
    pub fn cid(self) -> Cid<Bdasl> {
        match self {
            FileLink::Flat(flat) => flat.into(),
            FileLink::Manifest(manifest) => manifest.cid(),
        }
    }

    /// The flat CID, if the link is one.
    pub fn as_flat(self) -> Option<Blake3> {
        match self {
            FileLink::Flat(flat) => Some(flat),
            FileLink::Manifest(_) => None,
        }
    }

    /// The manifest, if the link is one.
    pub fn as_manifest(self) -> Option<ManifestCid> {
        match self {
            FileLink::Flat(_) => None,
            FileLink::Manifest(manifest) => Some(manifest),
        }
    }
}

impl From<Blake3> for FileLink {
    fn from(flat: Blake3) -> Self {
        FileLink::Flat(flat)
    }
}

impl From<ManifestCid> for FileLink {
    fn from(manifest: ManifestCid) -> Self {
        FileLink::Manifest(manifest)
    }
}

/// A raw BLAKE3 CID is a flat CID and a DRISL BLAKE3 CID is a manifest. Any
/// other CID, such as one with a SHA-256 hash, fails with [`Error::Entry`].
impl TryFrom<Cid<Bdasl>> for FileLink {
    type Error = Error;

    fn try_from(cid: Cid<Bdasl>) -> Result<Self, Error> {
        match (cid.raw_blake3(), cid.codec() == Codec::Raw.code()) {
            (Some(flat), true) => Ok(FileLink::Flat(flat)),
            (Some(_), false) => Ok(FileLink::Manifest(ManifestCid(cid))),
            (None, _) => EntrySnafu {
                reason: "a content link is not a BLAKE3 CID",
            }
            .fail(),
        }
    }
}

/// The CID's text form.
impl fmt::Display for FileLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cid().fmt(f)
    }
}

/// The content of a file: its content link and its length in bytes.
///
/// The link is the flat CID of the bytes when the file fits in one chunk of
/// its profile, and otherwise its manifest; see [`FileLink`] and
/// [`crate::file`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Content {
    /// The content link.
    pub link: FileLink,
    /// The length of the file in bytes.
    pub size: u64,
}

/// What a directory holds under a name.
///
/// The encoding is a DRISL list starting with the kind: `[0, link, size]`
/// for a file, `[1, link, size]` for an executable file, `[2, target]` for a
/// symbolic link and `[3, link]` for a directory. Two entries are equal when
/// their encodings are.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    /// A regular file.
    File {
        /// Whether the file is executable.
        executable: bool,
        /// The file's content.
        content: Content,
    },
    /// A symbolic link.
    Symlink {
        /// The target, kept as bytes: 1 to [`MAX_TARGET`] of them, without
        /// `0x00`.
        target: Bytes,
    },
    /// A directory.
    Directory {
        /// The root of the directory's map. The empty directory links to the
        /// empty map.
        root: Cid<Bdasl>,
    },
}

impl Entry {
    /// A file that is not executable.
    pub fn file(content: Content) -> Self {
        Entry::File {
            executable: false,
            content,
        }
    }

    /// An executable file.
    pub fn executable(content: Content) -> Self {
        Entry::File {
            executable: true,
            content,
        }
    }

    /// A symbolic link to `target`.
    pub fn symlink(target: impl Into<Bytes>) -> Self {
        Entry::Symlink {
            target: target.into(),
        }
    }

    /// A directory with root `root`.
    pub fn directory(root: Cid<Bdasl>) -> Self {
        Entry::Directory { root }
    }

    /// Whether this is a directory.
    pub fn is_directory(&self) -> bool {
        matches!(self, Entry::Directory { .. })
    }

    /// The directory's root, if this is a directory.
    pub fn as_directory(&self) -> Option<Cid<Bdasl>> {
        match self {
            Entry::Directory { root } => Some(*root),
            _ => None,
        }
    }

    /// The file's content, if this is a file.
    pub fn as_file(&self) -> Option<Content> {
        match self {
            Entry::File { content, .. } => Some(*content),
            _ => None,
        }
    }

    /// Check that the entry can be written under `profile`, or fail with
    /// [`Error::Entry`]:
    ///
    /// - a file's link is a flat CID if the file fits in a chunk and a
    ///   manifest otherwise, an empty file's link is the flat CID of no
    ///   bytes, and a file's size is below 2^63;
    /// - a target is 1 to [`MAX_TARGET`] bytes without `0x00`;
    /// - a directory's root is a DRISL BLAKE3 CID.
    ///
    /// What the links name is not read.
    pub fn check(&self, profile: Profile) -> Result<(), Error> {
        let reason = match self {
            Entry::File { content, .. } => {
                let one_block = content.size <= profile.chunk_size();
                match content.link {
                    _ if i64::try_from(content.size).is_err() => {
                        Some("a file's size is 2^63 or more")
                    }
                    FileLink::Flat(flat) if content.size == 0 && flat != Blake3::of(b"") => {
                        Some("an empty file does not link to the empty block")
                    }
                    FileLink::Manifest(_) if one_block => {
                        Some("a file that fits in a chunk does not link to a raw BLAKE3 block")
                    }
                    FileLink::Flat(_) if !one_block => {
                        Some("a file larger than a chunk does not link to a BLAKE3 index node")
                    }
                    _ => None,
                }
            }
            Entry::Symlink { target } if target.is_empty() => Some("a link target is empty"),
            Entry::Symlink { target } if target.len() > MAX_TARGET => {
                Some("a link target is longer than 4095 bytes")
            }
            Entry::Symlink { target } if target.contains(&0) => {
                Some("a link target contains a zero byte")
            }
            Entry::Symlink { .. } => None,
            Entry::Directory { root } if root.format() != Format::DRISL_BLAKE3 => {
                Some("a directory does not link to a BLAKE3 map node")
            }
            Entry::Directory { .. } => None,
        };
        match reason {
            Some(reason) => EntrySnafu { reason }.fail(),
            None => Ok(()),
        }
    }

    /// The DRISL value of the entry. It is what a reader accepts only if
    /// [`Entry::check`] passes.
    pub fn to_value(&self) -> Value {
        Value::List(match self {
            Entry::File {
                executable,
                content,
            } => vec![
                Value::Integer(if *executable { EXECUTABLE } else { FILE }),
                Value::Link(content.link.cid()),
                // Sizes of 2^63 and more fail `check`; they are written as a
                // value no reader accepts.
                Value::Integer(i64::try_from(content.size).unwrap_or(-1)),
            ],
            Entry::Symlink { target } => {
                vec![Value::Integer(SYMLINK), Value::Bytes(target.clone())]
            }
            Entry::Directory { root } => vec![Value::Integer(DIRECTORY), Value::Link(*root)],
        })
    }

    /// The entry a DRISL value encodes under `profile`.
    ///
    /// Fails with [`Error::Entry`] for any value that is not exactly one of
    /// the four lists, or that fails [`Entry::check`].
    pub fn from_value(profile: Profile, value: &Value) -> Result<Self, Error> {
        let Value::List(items) = value else {
            return EntrySnafu {
                reason: "an entry is not a list",
            }
            .fail();
        };
        let entry = match &items[..] {
            [
                Value::Integer(kind @ (FILE | EXECUTABLE)),
                Value::Link(link),
                Value::Integer(size),
            ] => {
                let size = u64::try_from(*size).ok();
                ensure!(
                    size.is_some(),
                    EntrySnafu {
                        reason: "a file's size is negative"
                    }
                );
                let (link, size) = (FileLink::try_from(*link)?, size.unwrap_or_default());
                Entry::File {
                    executable: *kind == EXECUTABLE,
                    content: Content { link, size },
                }
            }
            [Value::Integer(SYMLINK), Value::Bytes(target)] => Entry::Symlink {
                target: target.clone(),
            },
            [Value::Integer(DIRECTORY), Value::Link(root)] => Entry::Directory { root: *root },
            _ => {
                return EntrySnafu {
                    reason: "an entry is not [0|1, link, size], [2, target] or [3, link]",
                }
                .fail();
            }
        };
        entry.check(profile)?;
        Ok(entry)
    }
}
