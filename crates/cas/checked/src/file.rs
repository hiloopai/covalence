use std::sync::Mutex;

use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Op, Put, ready,
};
use covalence_cas_vfs::file as codec;
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;

use crate::{Error, Operation, View};

pub use covalence_cas_vfs::{Content, FileLink, ManifestCid, Profile};

/// Limits for a checked file read or flat association.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum number of block requests, including repeated requests.
    pub blocks: usize,
    /// Maximum bytes returned by the view across block requests.
    pub backing_bytes: usize,
    /// Maximum bytes returned by the view in one block.
    pub block_bytes: usize,
    /// Maximum logical bytes returned by a read or hashed for an association.
    pub file_bytes: u64,
}

/// Read verified bytes over a file's checked index and whole leaves.
///
/// A short or empty read is returned only after checking the object's extent
/// against `content.size`. Missing referenced blocks are incomplete, not EOF.
/// Each block uses the caller's scope and the operation's remaining budget.
/// For raw blocks with proof support, [`View::get_range`] can instead verify
/// an exact interval without retrieving the whole block.
pub fn read(
    view: &View,
    profile: Profile,
    content: Content,
    offset: u64,
    len: u64,
    limits: Limits,
) -> Result<Bytes, Error> {
    let take = len.min(content.size.saturating_sub(offset));
    if take > limits.file_bytes || usize::try_from(take).is_err() {
        return Err(Error::Budget);
    }
    let store = ScopedBlocks::new(view, limits);
    if take == 0 && codec::resolve(&store, profile, content.link).map_err(file_error)? != content {
        return Err(Error::Corrupt);
    }
    let bytes = codec::read(&store, profile, content, offset, len).map_err(file_error)?;
    store.finish(content.link)?;
    Ok(bytes)
}

/// A checked association between a profile's manifest and a flat byte identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Association {
    flat: Blake3,
    manifest: ManifestCid,
    profile: Profile,
    len: u64,
}

impl Association {
    /// Check the association by reconstructing and hashing the entire stream.
    pub fn check(
        view: &View,
        profile: Profile,
        manifest: ManifestCid,
        flat: Blake3,
        limits: Limits,
    ) -> Result<Self, Error> {
        let store = ScopedBlocks::new(view, limits);
        let content = codec::resolve(&store, profile, manifest.into()).map_err(file_error)?;
        if content.size > limits.file_bytes {
            return Err(Error::Budget);
        }
        codec::verify_flat(&store, profile, content, flat).map_err(file_error)?;
        store.finish(content.link)?;
        Ok(Self {
            flat,
            manifest,
            profile,
            len: content.size,
        })
    }

    /// The checked flat identity.
    pub fn flat(&self) -> Blake3 {
        self.flat
    }

    /// The checked layout identity within [`Self::profile`].
    pub fn manifest(&self) -> ManifestCid {
        self.manifest
    }

    /// The profile used to decode the manifest.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// The number of reconstructed bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the layout reconstructed an empty stream.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

fn file_error(error: covalence_cas_vfs::Error) -> Error {
    use covalence_cas_vfs::Error as FileError;
    match error {
        FileError::Cas {
            source: CasError::Backend { source },
        } => match source.downcast::<Error>() {
            Ok(error) => *error,
            Err(source) => CasError::Backend { source }.into(),
        },
        FileError::Cas { source } => source.into(),
        FileError::Missing { .. } => Error::Incomplete,
        FileError::Unsupported { .. } => Error::Unsupported,
        _ => Error::Corrupt,
    }
}

struct ScopedBlocks<'a> {
    view: &'a View,
    remaining: Mutex<Limits>,
}

impl<'a> ScopedBlocks<'a> {
    fn new(view: &'a View, limits: Limits) -> Self {
        Self {
            view,
            remaining: Mutex::new(limits),
        }
    }

    fn finish(&self, link: FileLink) -> Result<(), Error> {
        self.view.query(Operation::Read, link.cid().into(), 0)?;
        Ok(())
    }

    fn fact(&self, key: Cid) -> Result<Option<Fact>, Error> {
        let mut remaining = self.remaining.lock().expect("sequential file codec");
        remaining.blocks = remaining.blocks.checked_sub(1).ok_or(Error::Budget)?;
        let fact = self
            .view
            .get(key, remaining.backing_bytes.min(remaining.block_bytes))?;
        remaining.backing_bytes -= fact.as_ref().map_or(0, |fact| fact.bytes().len());
        Ok(fact)
    }
}

impl Get for ScopedBlocks<'_> {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        Ok(self
            .get_fact_unchecked(key)?
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, CasError> {
        self.fact(*key).map_err(|source| CasError::Backend {
            source: Box::new(source),
        })
    }
}

impl Put for ScopedBlocks<'_> {
    fn put(&self, _: Bytes) -> Result<Cid, CasError> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncGet for ScopedBlocks<'_> {
    fn aget_unchecked(&self, _: &Cid) -> CasFuture<'_, Option<Bytes>> {
        ready(Err(Op::Get.unsupported()))
    }
}

impl AsyncPut for ScopedBlocks<'_> {
    fn aput(&self, _: Bytes) -> CasFuture<'_, Cid> {
        ready(Err(Op::Put.unsupported()))
    }
}

impl Cas for ScopedBlocks<'_> {}
