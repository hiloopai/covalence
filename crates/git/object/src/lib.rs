//! The Git object model shared by Covalence's Git crates: object formats,
//! object IDs chosen at run time, whole objects, and read access by ID.
//!
//! [`covalence_lib_git`] parses one object for a hash fixed at compile time.
//! A repository's hash is known only when it is opened, so this crate adds:
//!
//! - [`ObjectFormat`]: SHA-1 or SHA-256, with the width and CID format of
//!   its IDs.
//! - [`Oid`]: an object ID of either format, as a Git [CID].
//! - [`Object`]: a kind and its content, with [`Object::id`] to hash it.
//! - [`parse_tree`], [`parse_commit`], [`parse_tag`] and [`encode_tree`]: the
//!   strict parsers of [`covalence_lib_git`], with the format as an argument.
//! - [`Objects`]: read access to objects by ID, with [`MemoryObjects`] as the
//!   in-memory store.
//!
//! Terms:
//!
//! - A [CID] (content identifier) names bytes by their hash, tagged with how
//!   to read the bytes and which hash function made it. A Git CID has the
//!   multicodec `git-raw`; its binary form starts with a tag for the hash
//!   function, so IDs of the two formats never compare equal.
//! - An object ID (OID) is the hash of the object's block: `kind SP length
//!   NUL content`.
//!
//! ```
//! use covalence_git_object::{Kind, MemoryObjects, Mode, ObjectFormat, Objects, Lookup, parse_tree};
//!
//! let format = ObjectFormat::Sha1;
//! // The empty file, as `git hash-object /dev/null` names it.
//! let blob = format.hash_object(Kind::Blob, b"");
//! assert_eq!(covalence_git_object::to_hex(&blob), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
//! assert_eq!(format.from_hex("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")?, blob);
//!
//! let mut store = MemoryObjects::new(format);
//! let mut tree = b"100644 empty\0".to_vec();
//! tree.extend_from_slice(blob.digest());
//! let id = store.insert(Kind::Tree, tree.into());
//! let Lookup::Found(object) = store.get(&id)? else { panic!("stored above") };
//! let entries = parse_tree(format, &object.content)?;
//! assert_eq!((entries[0].mode, entries[0].name, entries[0].id), (Mode::FILE, &b"empty"[..], blob));
//! # Ok::<(), covalence_git_object::Error>(())
//! ```
//!
//! # SHA-1
//!
//! SHA-1 is not collision resistant: an attacker can make two different
//! objects with one ID. [`ObjectFormat::collision_resistance`] says which
//! formats this affects. [`ObjectFormat::hash_object`] is plain SHA-1.
//! [`ObjectFormat::hash_object_checked`] also runs the collision detection
//! stock Git uses ([SHA-1DC]) and fails on input that looks like part of an
//! attack. Detection covers the known attack classes; it does not make SHA-1
//! collision resistant.
//!
//! [CID]: https://github.com/multiformats/cid
//! [SHA-1DC]: https://github.com/cr-marcstevens/sha1collisiondetection

#![deny(missing_docs)]

mod store;
#[cfg(feature = "testing")]
pub mod testing;

use covalence_lib_cid::{Blake3, Cid, Format, Git, GitSha1, GitSha256};
use covalence_lib_data::Bytes;
use covalence_lib_error::{BoxError, snafu::Snafu};
pub use covalence_lib_git::{Kind, Mode};
use sha2::Digest;

pub use store::MemoryObjects;

/// A Git object ID of either format, as a Git CID.
///
/// Its binary form ([`Cid::to_bytes`]) starts with a tag for the hash
/// function, so it serves as a key that tells the two formats apart.
pub type Oid = Cid<Git>;

/// Errors from hashing, parsing and reading Git objects.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The object does not parse strictly.
    #[snafu(context(false), display("{source}"))]
    Parse {
        /// The parser's error.
        source: covalence_lib_git::Error,
    },
    /// The text is not an object ID of the format: lowercase hex of its
    /// exact width.
    #[snafu(display("not a {} object ID", format.name()))]
    Hex {
        /// The format asked for.
        format: ObjectFormat,
    },
    /// An ID has another object format than the one in use.
    #[snafu(display("{} is not a {} object ID", to_hex(id), format.name()))]
    Format {
        /// The ID.
        id: Oid,
        /// The format in use.
        format: ObjectFormat,
    },
    /// The object's bytes do not hash to the ID they were stored or asked
    /// for under.
    #[snafu(display("object does not hash to {}", to_hex(id)))]
    Corrupt {
        /// The ID claimed.
        id: Oid,
    },
    /// SHA-1 collision detection flagged the object as part of a collision
    /// attack, as stock Git would.
    #[snafu(display("SHA-1 collision attack detected in a {} object", kind.as_str()))]
    Sha1Attack {
        /// The object's kind.
        kind: Kind,
    },
    /// The storage under an [`Objects`] view failed.
    #[snafu(display("backend: {source}"))]
    Backend {
        /// The store's own error.
        source: BoxError,
    },
}

/// The hash function of a repository's object IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectFormat {
    /// SHA-1, with 20-byte IDs.
    Sha1,
    /// SHA-256, with 32-byte IDs.
    Sha256,
}

/// Whether a hash function resists collisions, which decides what an ID
/// alone establishes about bytes an adversary may have chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollisionResistance {
    /// No practical collision attack is known: an ID names one object.
    Strong,
    /// Collisions are practical (SHA-1): two different objects can share an
    /// ID, so an ID names an object only among bytes already checked.
    Broken,
}

impl ObjectFormat {
    /// The width of an ID, in bytes.
    pub const fn id_len(self) -> usize {
        match self {
            ObjectFormat::Sha1 => 20,
            ObjectFormat::Sha256 => 32,
        }
    }

    /// The CID format of its IDs.
    pub const fn cid_format(self) -> Format {
        match self {
            ObjectFormat::Sha1 => Format::GIT_SHA1,
            ObjectFormat::Sha256 => Format::GIT_SHA256,
        }
    }

    /// The name Git gives the format: `sha1` or `sha256`.
    pub const fn name(self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        }
    }

    /// The format Git calls `name`, or `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "sha1" => Some(ObjectFormat::Sha1),
            "sha256" => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    /// The format of `id`.
    pub fn of(id: &Oid) -> Self {
        match id.digest().len() {
            20 => ObjectFormat::Sha1,
            _ => ObjectFormat::Sha256,
        }
    }

    /// Whether the format's hash function resists collisions.
    pub const fn collision_resistance(self) -> CollisionResistance {
        match self {
            ObjectFormat::Sha1 => CollisionResistance::Broken,
            ObjectFormat::Sha256 => CollisionResistance::Strong,
        }
    }

    /// The ID with `digest`.
    ///
    /// # Panics
    ///
    /// If `digest` is not [`ObjectFormat::id_len`] bytes. Use
    /// [`ObjectFormat::try_id`] for digests of unchecked width.
    pub fn id(self, digest: &[u8]) -> Oid {
        self.try_id(digest).expect("a digest of the ID's width")
    }

    /// The ID with `digest`, or `None` unless it is [`ObjectFormat::id_len`]
    /// bytes.
    pub fn try_id(self, digest: &[u8]) -> Option<Oid> {
        Cid::new(self.cid_format(), digest).ok()
    }

    /// The ID written as `hex`: lowercase hex of exactly the ID's width, as
    /// Git prints full IDs. Fails with [`Error::Hex`] otherwise.
    pub fn from_hex(self, hex: &str) -> Result<Oid, Error> {
        let lowercase = !hex.bytes().any(|b| b.is_ascii_uppercase());
        let digest = hex::decode(hex).ok().filter(|_| lowercase);
        digest
            .and_then(|digest| self.try_id(&digest))
            .ok_or(Error::Hex { format: self })
    }

    /// The ID of the object with this kind and content: the hash of its
    /// block, `kind SP length NUL content`. SHA-1 is plain SHA-1.
    pub fn hash_object(self, kind: Kind, content: &[u8]) -> Oid {
        let header = header(kind, content.len());
        match self {
            ObjectFormat::Sha1 => {
                let digest = sha1::Sha1::new()
                    .chain_update(&header)
                    .chain_update(content)
                    .finalize();
                self.id(&digest)
            }
            ObjectFormat::Sha256 => {
                let digest = sha2::Sha256::new()
                    .chain_update(&header)
                    .chain_update(content)
                    .finalize();
                self.id(&digest)
            }
        }
    }

    /// As [`ObjectFormat::hash_object`], but for SHA-1 also runs collision
    /// detection as stock Git does, failing with [`Error::Sha1Attack`] if the
    /// object's block looks like part of a collision attack. The ID of any
    /// other object is the same as [`ObjectFormat::hash_object`] gives.
    pub fn hash_object_checked(self, kind: Kind, content: &[u8]) -> Result<Oid, Error> {
        if self == ObjectFormat::Sha256 {
            return Ok(self.hash_object(kind, content));
        }
        let digest = sha1_checked(&[&header(kind, content.len()), content]);
        Ok(self.id(&digest.map_err(|_| Error::Sha1Attack { kind })?))
    }

    /// Fails with [`Error::Format`] unless `id` has this format.
    pub fn expect(self, id: &Oid) -> Result<(), Error> {
        if ObjectFormat::of(id) == self {
            Ok(())
        } else {
            Err(Error::Format {
                id: *id,
                format: self,
            })
        }
    }
}

/// SHA-1 collision detection flagged the hashed bytes as part of a collision
/// attack; see [`sha1_checked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sha1Attack {
    /// The plain SHA-1 digest of the bytes, which another message may share.
    pub digest: [u8; 20],
}

/// The SHA-1 digest of `parts`, hashed in order as one message, with the
/// collision detection stock Git uses ([SHA-1DC]).
///
/// Fails with [`Sha1Attack`] if the message looks like part of a collision
/// attack, as both files of the [SHAttered] pair do. Any other message gets
/// its plain SHA-1 digest.
///
/// ```
/// use covalence_git_object::sha1_checked;
///
/// let digest = sha1_checked(&[b"hello ", b"world"]).unwrap();
/// assert_eq!(hex::encode(digest), "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed");
/// ```
///
/// [SHA-1DC]: https://github.com/cr-marcstevens/sha1collisiondetection
/// [SHAttered]: https://shattered.io
pub fn sha1_checked(parts: &[&[u8]]) -> Result<[u8; 20], Sha1Attack> {
    let mut hasher = sha1dc::Hasher::new();
    for part in parts {
        hasher.update(part);
    }
    match hasher.finalize() {
        Ok(digest) => Ok(digest.to_bytes()),
        Err(collision) => Err(Sha1Attack {
            digest: collision.digest().to_bytes(),
        }),
    }
}

/// The block header of an object: `kind SP length NUL`.
pub fn header(kind: Kind, len: usize) -> Vec<u8> {
    format!("{} {len}\0", kind.as_str()).into_bytes()
}

/// `id` as Git prints it: lowercase hex of its digest.
pub fn to_hex(id: &Oid) -> String {
    hex::encode(id.digest())
}

/// A whole Git object: its kind and its content, inflated and with deltas
/// resolved, without the block header.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Object {
    /// The object's kind.
    pub kind: Kind,
    /// The object's content.
    pub content: Bytes,
}

impl Object {
    /// The object with this kind and content.
    pub fn new(kind: Kind, content: impl Into<Bytes>) -> Self {
        let content = content.into();
        Object { kind, content }
    }

    /// The object's ID in `format`; see [`ObjectFormat::hash_object`].
    pub fn id(&self, format: ObjectFormat) -> Oid {
        format.hash_object(self.kind, &self.content)
    }

    /// The object's block: its header, then its content. These are the
    /// bytes its ID hashes.
    pub fn to_block(&self) -> Vec<u8> {
        let mut block = header(self.kind, self.content.len());
        block.extend_from_slice(&self.content);
        block
    }
}

/// A tree entry, with an ID of the repository's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeEntry<'a> {
    /// The entry mode.
    pub mode: Mode,
    /// The entry name, raw bytes.
    pub name: &'a [u8],
    /// The referenced object.
    pub id: Oid,
}

/// The objects a commit references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The root tree.
    pub tree: Oid,
    /// The parent commits, in order.
    pub parents: Vec<Oid>,
}

/// The object an annotated tag references.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tag {
    /// The tagged object.
    pub object: Oid,
    /// The tagged object's kind.
    pub kind: Kind,
}

/// Parse tree content of a `format` repository, as
/// [`covalence_lib_git::parse_tree`] does: entries come back in the tree's
/// own order, which is Git's.
pub fn parse_tree(format: ObjectFormat, content: &[u8]) -> Result<Vec<TreeEntry<'_>>, Error> {
    fn widen<'a, S: covalence_lib_cid::Hashed>(
        entries: Vec<covalence_lib_git::Entry<'a, S>>,
    ) -> Vec<TreeEntry<'a>>
    where
        Cid<S>: Into<Oid>,
    {
        let widen = |entry: covalence_lib_git::Entry<'a, S>| TreeEntry {
            mode: entry.mode,
            name: entry.name,
            id: entry.id.into(),
        };
        entries.into_iter().map(widen).collect()
    }
    Ok(match format {
        ObjectFormat::Sha1 => widen(covalence_lib_git::parse_tree::<GitSha1>(content)?),
        ObjectFormat::Sha256 => widen(covalence_lib_git::parse_tree::<GitSha256>(content)?),
    })
}

/// Encode tree content for a `format` repository, sorting entries in Git's
/// order, as [`covalence_lib_git::encode_tree`] does. Fails with
/// [`Error::Format`] if an entry's ID has another format.
pub fn encode_tree(format: ObjectFormat, entries: &[TreeEntry<'_>]) -> Result<Vec<u8>, Error> {
    fn narrow<'a, S: covalence_lib_cid::Hashed>(
        format: ObjectFormat,
        entries: &[TreeEntry<'a>],
    ) -> Result<Vec<covalence_lib_git::Entry<'a, S>>, Error>
    where
        Cid<S>: TryFrom<Oid>,
    {
        let narrow = |entry: &TreeEntry<'a>| {
            let id = Cid::<S>::try_from(entry.id).map_err(|_| Error::Format {
                id: entry.id,
                format,
            })?;
            Ok(covalence_lib_git::Entry {
                mode: entry.mode,
                name: entry.name,
                id,
            })
        };
        entries.iter().map(narrow).collect()
    }
    Ok(match format {
        ObjectFormat::Sha1 => covalence_lib_git::encode_tree(&narrow::<GitSha1>(format, entries)?)?,
        ObjectFormat::Sha256 => {
            covalence_lib_git::encode_tree(&narrow::<GitSha256>(format, entries)?)?
        }
    })
}

/// Parse commit content of a `format` repository, as
/// [`covalence_lib_git::parse_commit`] does.
pub fn parse_commit(format: ObjectFormat, content: &[u8]) -> Result<Commit, Error> {
    fn widen<S: covalence_lib_cid::Hashed>(commit: covalence_lib_git::Commit<S>) -> Commit
    where
        Cid<S>: Into<Oid>,
    {
        Commit {
            tree: commit.tree.into(),
            parents: commit.parents.into_iter().map(Into::into).collect(),
        }
    }
    Ok(match format {
        ObjectFormat::Sha1 => widen(covalence_lib_git::parse_commit::<GitSha1>(content)?),
        ObjectFormat::Sha256 => widen(covalence_lib_git::parse_commit::<GitSha256>(content)?),
    })
}

/// Parse tag content of a `format` repository, as
/// [`covalence_lib_git::parse_tag`] does.
pub fn parse_tag(format: ObjectFormat, content: &[u8]) -> Result<Tag, Error> {
    Ok(match format {
        ObjectFormat::Sha1 => {
            let tag = covalence_lib_git::parse_tag::<GitSha1>(content)?;
            Tag {
                object: tag.object.into(),
                kind: tag.kind,
            }
        }
        ObjectFormat::Sha256 => {
            let tag = covalence_lib_git::parse_tag::<GitSha256>(content)?;
            Tag {
                object: tag.object.into(),
                kind: tag.kind,
            }
        }
    })
}

/// Why a view does not hold an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Absence {
    /// The view does not hold the object and does not know why. This is a
    /// local observation, not proof that no such object exists.
    Missing,
    /// The object lies beyond a recorded shallow boundary: history was cut
    /// there on purpose, so the object was never fetched.
    Shallow,
    /// The view is not allowed to read the object.
    Denied,
}

/// The answer to [`Objects::get`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The object, checked to hash to the ID asked for.
    Found(Object),
    /// The view does not hold the object.
    Absent(Absence),
}

impl Lookup {
    /// The object, or `None` if absent.
    pub fn found(self) -> Option<Object> {
        match self {
            Lookup::Found(object) => Some(object),
            Lookup::Absent(_) => None,
        }
    }
}

/// Where an object's content is stored natively: under the raw BLAKE3 CID of
/// the content, without the block header. The kind and length rebuild the
/// header, so the three together reproduce the exact Git object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Native {
    /// The object's kind.
    pub kind: Kind,
    /// The length of the content in bytes.
    pub len: u64,
    /// The raw BLAKE3 CID of the content.
    pub cid: Blake3,
}

/// Read access to the Git objects of one repository, by ID.
///
/// A view holds some of a repository's objects. It may lack others: a
/// shallow clone cuts history, a partial clone leaves blobs or trees
/// unfetched, and access rules may hide objects. [`Objects::get`] says which
/// case applies rather than failing, so callers can report what they still
/// need.
pub trait Objects {
    /// The format of the repository's IDs.
    fn format(&self) -> ObjectFormat;

    /// The object `id`, or why the view does not hold it.
    ///
    /// Implementations return only objects whose block hashes to `id`:
    ///
    /// - [`Error::Corrupt`] if the stored bytes do not hash to `id`.
    /// - [`Error::Format`] if `id` has another format than the view.
    /// - [`Error::Backend`] if the storage fails.
    fn get(&self, id: &Oid) -> Result<Lookup, Error>;

    /// Where the content of object `id` is stored natively, if the view
    /// records that, without reading the content. `None` by default, and for
    /// an object the view does not hold.
    fn native(&self, id: &Oid) -> Result<Option<Native>, Error> {
        let _ = id;
        Ok(None)
    }
}

impl<T: Objects + ?Sized> Objects for &T {
    fn format(&self) -> ObjectFormat {
        (**self).format()
    }
    fn get(&self, id: &Oid) -> Result<Lookup, Error> {
        (**self).get(id)
    }
    fn native(&self, id: &Oid) -> Result<Option<Native>, Error> {
        (**self).native(id)
    }
}

impl<T: Objects + ?Sized> Objects for std::sync::Arc<T> {
    fn format(&self) -> ObjectFormat {
        (**self).format()
    }
    fn get(&self, id: &Oid) -> Result<Lookup, Error> {
        (**self).get(id)
    }
    fn native(&self, id: &Oid) -> Result<Option<Native>, Error> {
        (**self).native(id)
    }
}
