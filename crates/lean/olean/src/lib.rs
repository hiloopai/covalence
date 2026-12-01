#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod object;
pub use object::{Object, Reference};

use std::io::{Read, Write};
use std::path::Path;

use covalence_blob_trait::Blob;
use covalence_cas_trait::{AsyncGet, AsyncGetExt, AsyncPut, Get, GetExt, Put};
use covalence_lib_cid::Cid;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

/// The producer's machine layout; the file does not encode this information.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Little-endian, 64-bit words (the supported object inspection layout).
    Little64,
    /// Big-endian, 64-bit words (header inspection only).
    Big64,
    /// Little-endian, 32-bit words (header inspection only).
    Little32,
    /// Big-endian, 32-bit words (header inspection only).
    Big32,
}

impl Layout {
    /// The size of a producer's machine word in bytes.
    pub fn word_size(self) -> usize {
        match self {
            Self::Little64 | Self::Big64 => 8,
            Self::Little32 | Self::Big32 => 4,
        }
    }

    pub(crate) fn word(self, bytes: &[u8], offset: usize) -> Result<u64, Error> {
        let size = self.word_size();
        let value = bytes
            .get(offset..offset.checked_add(size).ok_or(invalid("offset overflow"))?)
            .ok_or(invalid("truncated machine word"))?;
        let mut word = [0; 8];
        Ok(match self {
            Self::Little64 | Self::Little32 => {
                word[..size].copy_from_slice(value);
                u64::from_le_bytes(word)
            }
            Self::Big64 | Self::Big32 => {
                word[8 - size..].copy_from_slice(value);
                u64::from_be_bytes(word)
            }
        })
    }
}

/// A parsed envelope; this does not validate the runtime object graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// Structural header version, or zero for the legacy `oleanfile!!!!!!!` header.
    pub version: u8,
    /// Runtime flags, absent in legacy and v1 files; v2 bit zero selects GMP bignums.
    pub flags: Option<u8>,
    /// Producer version string, present in v2 files.
    pub lean_version: Option<String>,
    /// Producer build revision, absent in legacy files.
    pub git_revision: Option<String>,
    /// Preferred mapping address of the start of the file.
    pub base_address: u64,
    /// Number of bytes before the compacted region.
    pub size: usize,
    /// Explicit producer layout used for decoding.
    pub layout: Layout,
}

impl Header {
    /// Parse a legacy, v1 or v2 header from a prefix of a file.
    ///
    /// Rejects unknown versions (including experimental v3), bad magic,
    /// truncated fields and non-UTF-8 metadata. Does not infer the producer layout.
    pub fn parse(bytes: &[u8], layout: Layout) -> Result<Self, Error> {
        if bytes.get(..5) != Some(b"olean") {
            return Err(invalid("bad olean magic"));
        }
        let (version, flags, lean_version, git_revision, base) =
            if bytes.starts_with(b"oleanfile!!!!!!!") {
                (0, None, None, None, 16)
            } else {
                match bytes.get(5).copied().ok_or(invalid("truncated header"))? {
                    1 => (1, None, None, Some(text(bytes, 6, 42)?), 48),
                    2 => (
                        2,
                        Some(*bytes.get(6).ok_or(invalid("truncated flags"))?),
                        Some(text(bytes, 7, 33)?),
                        Some(text(bytes, 40, 40)?),
                        80,
                    ),
                    version => return Err(Error::Version { version }),
                }
            };
        let base_address = layout.word(bytes, base)?;
        Ok(Self {
            version,
            flags,
            lean_version,
            git_revision,
            base_address,
            size: base + layout.word_size(),
            layout,
        })
    }

    /// Whether the envelope records the same format, layout, flags and build identity.
    ///
    /// Returns false for legacy files without a build identity. A match does
    /// not prove that Lean can load the payload or its dependencies.
    pub fn same_build(&self, other: &Self) -> bool {
        self.version == other.version
            && self.layout == other.layout
            && self.flags == other.flags
            && self.lean_version == other.lean_version
            && self
                .git_revision
                .as_ref()
                .is_some_and(|rev| !rev.is_empty())
            && self.git_revision == other.git_revision
    }
}

fn text(bytes: &[u8], offset: usize, len: usize) -> Result<String, Error> {
    let value = bytes
        .get(offset..offset + len)
        .ok_or(invalid("truncated metadata"))?;
    let end = value.iter().position(|b| *b == 0).unwrap_or(len);
    // C's strncmp ignores everything after the first NUL; preserve that interpretation.
    Ok(std::str::from_utf8(&value[..end])
        .map_err(|_| invalid("non-UTF-8 metadata"))?
        .into())
}

/// Owned file bytes with a parsed envelope and an opaque compacted region.
///
/// Construction checks the envelope and space for a root word, not all objects.
/// Inspection never maps or executes the contents as native Lean objects.
#[derive(Clone, Debug)]
pub struct Olean {
    bytes: Bytes,
    header: Header,
}

impl Olean {
    /// Parse owned bytes without copying the compacted region.
    pub fn parse(bytes: Bytes, layout: Layout) -> Result<Self, Error> {
        let header = Header::parse(&bytes, layout)?;
        layout.word(&bytes, header.size)?;
        Ok(Self { bytes, header })
    }

    /// The decoded envelope.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Original file bytes, unchanged.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// Compacted region bytes, including its root reference word.
    pub fn payload(&self) -> Bytes {
        self.bytes.slice(self.header.size..)
    }

    /// Read a stream within `max_bytes`, rejecting larger files.
    ///
    /// Consumes at most one byte beyond the limit to detect oversized input.
    pub fn read(reader: impl Read, layout: Layout, max_bytes: u64) -> Result<Self, Error> {
        let mut bytes = Vec::new();
        reader
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        check_size(bytes.len() as u64, max_bytes)?;
        Self::parse(bytes.into(), layout)
    }

    /// Read a disk file within an explicit size limit.
    pub fn read_path(
        path: impl AsRef<Path>,
        layout: Layout,
        max_bytes: u64,
    ) -> Result<Self, Error> {
        Self::read(std::fs::File::open(path)?, layout, max_bytes)
    }

    /// Read a blob within a size limit, checking that the reply has the reported size.
    ///
    /// A blob can still lie about its content; use a checked CAS read for CID integrity.
    pub fn read_blob(blob: &dyn Blob, layout: Layout, max_bytes: u64) -> Result<Self, Error> {
        let size = blob.size().map_err(|source| Error::Blob { source })?;
        check_size(size, max_bytes)?;
        let bytes = blob
            .read_range(0, size)
            .map_err(|source| Error::Blob { source })?;
        if bytes.len() as u64 != size {
            return Err(invalid("blob size changed or range reply has wrong length"));
        }
        Self::parse(bytes, layout)
    }

    /// Fetch and verify a complete CAS block before parsing; missing blocks return `None`.
    ///
    /// Checks size after fetching. The store may allocate the full block before this limit is checked.
    pub fn from_cas(
        store: &(impl Get + ?Sized),
        cid: &Cid,
        layout: Layout,
        max_bytes: u64,
    ) -> Result<Option<Self>, Error> {
        let Some(fact) = store.get_fact(cid)? else {
            return Ok(None);
        };
        check_size(fact.bytes().len() as u64, max_bytes)?;
        Self::parse(fact.bytes().clone(), layout).map(Some)
    }

    /// Fetch and verify a complete CAS block asynchronously, as [`Self::from_cas`].
    pub async fn afrom_cas(
        store: &(impl AsyncGet + ?Sized),
        cid: &Cid,
        layout: Layout,
        max_bytes: u64,
    ) -> Result<Option<Self>, Error> {
        let Some(fact) = store.aget_fact(cid).await? else {
            return Ok(None);
        };
        check_size(fact.bytes().len() as u64, max_bytes)?;
        Self::parse(fact.bytes().clone(), layout).map(Some)
    }

    /// Store the original bytes, returning the store's CID without rewriting the payload.
    pub fn put(&self, store: &(impl Put + ?Sized)) -> Result<Cid, Error> {
        Ok(store.put(self.bytes.clone())?)
    }

    /// Store the original bytes asynchronously, as [`Self::put`].
    pub async fn aput(&self, store: &(impl AsyncPut + ?Sized)) -> Result<Cid, Error> {
        Ok(store.aput(self.bytes.clone()).await?)
    }

    /// Write the original bytes to a stream; a failed write may leave partial output.
    ///
    /// For files Lean may have mapped, write a new temporary file and rename it
    /// rather than overwriting the mapped file in place.
    pub fn write_to(&self, mut writer: impl Write) -> Result<(), Error> {
        Ok(writer.write_all(&self.bytes)?)
    }
}

fn check_size(size: u64, limit: u64) -> Result<(), Error> {
    if size > limit {
        Err(Error::Limit { size, limit })
    } else {
        Ok(())
    }
}

pub(crate) fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

/// Errors from envelope parsing, safe object inspection, and storage.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// Malformed or unsupported object data.
    #[snafu(display("invalid olean: {reason}"))]
    Invalid {
        /// The failed structural check.
        reason: &'static str,
    },
    /// A structural header version this reader does not implement.
    #[snafu(display("unsupported olean header version {version}"))]
    Version {
        /// The version byte found after the magic.
        version: u8,
    },
    /// Input exceeded the caller's size limit.
    #[snafu(display("olean size {size} exceeds limit {limit}"))]
    Limit {
        /// The size observed, possibly only the limit plus one.
        size: u64,
        /// The allowed size in bytes.
        limit: u64,
    },
    /// Disk or stream I/O failed.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// A checked CAS operation failed, including content verification.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The store or verification error.
        source: covalence_cas_trait::Error,
    },
    /// Reading a blob failed.
    #[snafu(display("{source}"))]
    Blob {
        /// The blob's error.
        source: covalence_blob_trait::Error,
    },
}

/// Compiler-specific semantic decoding and extraction from chained object files.
pub mod schema;
/// Persistent environment extension decoding.
pub use schema::entries;
/// Semantic expression traversals and shape hashes.
pub use schema::expr;
/// Per-module declaration facts.
pub use schema::facts;
/// Semantic object-file envelope and chained region support.
pub use schema::format;
/// Compiler-specific data layouts.
pub use schema::layout;
/// Discover the sibling parts of a module.
pub use schema::module_parts;
/// Semantic facts, expression walks, and the module loader.
pub use schema::{ConstKind, DeclFacts, Module, ModuleFacts, NameId, Names, READER_VERSION, Range};
