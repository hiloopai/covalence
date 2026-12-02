//! Verified blob resources for analyzer invocations.

pub use crate::e6_iface::{RangeVerifiedBlobSource, WitCasBlobHandle};
use crate::{BlockId, ExecOutcome, read, trapped};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Codec, HashFn};
use covalence_lib_data::Bytes;
use std::{collections::HashMap, sync::Arc};

/// Maximum bytes in a blob verified by reading its entire contents.
pub const MAX_IDENTITY_BLOCK_BYTES: u64 = 32 * 1024 * 1024;

/// Trusted BLAKE3 chunk digests for a pinned blob.
pub struct BlobChunks {
    size: u64,
    chunk_size: u64,
    digests: Vec<[u8; 32]>,
}

impl BlobChunks {
    /// Construct a layout supplied by an authority that binds it to the blob CID.
    ///
    /// The caller must authenticate that binding before installing the layout.
    pub fn new(size: u64, chunk_size: u64, digests: Vec<[u8; 32]>) -> Result<Self, ExecOutcome> {
        if !(1..=MAX_IDENTITY_BLOCK_BYTES).contains(&chunk_size)
            || size.div_ceil(chunk_size) != digests.len() as u64
        {
            return Err(trapped("invalid blob chunk layout"));
        }
        Ok(Self {
            size,
            chunk_size,
            digests,
        })
    }
}

enum Backing {
    Identity(Bytes),
    Chunks {
        cas: Arc<dyn Cas>,
        layout: Arc<BlobChunks>,
    },
}

/// A pinned blob backed by shared verified bytes or authenticated range reads.
pub struct CasBlobHandle {
    cid: BlockId,
    backing: Backing,
}

impl WitCasBlobHandle for CasBlobHandle {
    type Error = ExecOutcome;

    fn cid(&self) -> BlockId {
        self.cid
    }

    fn len(&self) -> u64 {
        match &self.backing {
            Backing::Identity(bytes) => bytes.len() as u64,
            Backing::Chunks { layout, .. } => layout.size,
        }
    }

    fn read(&self, offset: u64, len: u32) -> Result<Bytes, Self::Error> {
        let invalid = || trapped("blob read exceeds the verified extent");
        let end = offset.checked_add(u64::from(len)).ok_or_else(invalid)?;
        if end > self.len() || u64::from(len) > MAX_IDENTITY_BLOCK_BYTES {
            return Err(invalid());
        }
        if len == 0 {
            return Ok(Bytes::new());
        }
        match &self.backing {
            Backing::Identity(bytes) => Ok(bytes.slice(offset as usize..end as usize)),
            Backing::Chunks { cas, layout } => {
                let first = offset / layout.chunk_size;
                let last = (end - 1) / layout.chunk_size;
                let mut aggregate = Vec::new();
                for index in first..=last {
                    let start = index * layout.chunk_size;
                    let size = layout.chunk_size.min(layout.size - start);
                    let chunk = cas
                        .get_range(&self.cid.into(), start, size)
                        .map_err(trapped)?
                        .ok_or(ExecOutcome::MissingBlob { cid: self.cid })?;
                    let expected = &layout.digests[index as usize];
                    let actual = BlockId::of(Codec::Raw, HashFn::Blake3, &chunk);
                    if chunk.len() as u64 != size || actual.digest() != expected {
                        return Err(ExecOutcome::CorruptBlob { cid: self.cid });
                    }
                    let local_start = offset.saturating_sub(start) as usize;
                    let local_end = (end - start).min(size) as usize;
                    if first == last {
                        return Ok(chunk.slice(local_start..local_end));
                    }
                    aggregate.extend_from_slice(&chunk[local_start..local_end]);
                }
                Ok(aggregate.into())
            }
        }
    }
}

/// Opens identity-verified blocks and blobs with registered trusted chunk layouts.
#[derive(Clone)]
pub struct CasRangeBlobSource {
    cas: Arc<dyn Cas>,
    layouts: HashMap<BlockId, Arc<BlobChunks>>,
}

impl CasRangeBlobSource {
    /// Bind a source to a content-addressed store.
    pub fn new(cas: Arc<dyn Cas>) -> Self {
        Self {
            cas,
            layouts: HashMap::new(),
        }
    }

    /// Associate a caller-authenticated chunk layout with its pinned CID.
    pub fn with_chunks(mut self, cid: BlockId, layout: Arc<BlobChunks>) -> Self {
        self.layouts.insert(cid, layout);
        self
    }
}

impl RangeVerifiedBlobSource for CasRangeBlobSource {
    type Handle = CasBlobHandle;
    type Error = ExecOutcome;

    fn open(&self, cid: BlockId) -> Result<Self::Handle, Self::Error> {
        if let Some(layout) = self.layouts.get(&cid) {
            return Ok(CasBlobHandle {
                cid,
                backing: Backing::Chunks {
                    cas: self.cas.clone(),
                    layout: layout.clone(),
                },
            });
        }
        let size = self
            .cas
            .size(&cid.into())
            .map_err(trapped)?
            .ok_or(ExecOutcome::MissingBlob { cid })?;
        if size > MAX_IDENTITY_BLOCK_BYTES {
            return Err(trapped("identity blob exceeds 32 MiB"));
        }
        let bytes = read(&*self.cas, cid)?;
        if bytes.len() as u64 != size {
            return Err(ExecOutcome::CorruptBlob { cid });
        }
        Ok(CasBlobHandle {
            cid,
            backing: Backing::Identity(bytes),
        })
    }
}
