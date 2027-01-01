use covalence_cas_trait::Error;
use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;

/// The outcome for one requested CID. Only a verified block carries bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockRead {
    /// The returned bytes hash to the requested CID.
    Verified(Fact),
    /// The provider reported no block for this CID.
    Missing(Cid),
    /// The returned bytes do not hash to this CID.
    Corrupt(Cid),
}

impl BlockRead {
    /// Check supplied bytes without fetching or decoding them.
    ///
    /// Unsupported hashes return an error. A missing block says nothing
    /// about whether the hash is supported.
    pub fn verify(key: Cid, block: Option<Bytes>) -> Result<Self, Error> {
        let Some(bytes) = block else {
            return Ok(Self::Missing(key));
        };
        match Fact::new(key, bytes) {
            Ok(fact) => Ok(Self::Verified(fact)),
            Err(covalence_lib_cid::Error::Mismatch) => Ok(Self::Corrupt(key)),
            Err(error) => Err(error.into()),
        }
    }

    /// The requested CID, including its codec.
    pub fn cid(&self) -> Cid {
        match self {
            Self::Verified(fact) => *fact.claim(),
            Self::Missing(key) | Self::Corrupt(key) => *key,
        }
    }
}

/// Verify an ordered batch from a caller's provider, preserving repeated CIDs.
///
/// Each response counts toward `max_bytes`, including corrupt bytes. A
/// provider error, unsupported hash, wrong response count or exceeded limit
/// fails the batch. Limit the transfer at the provider as well.
#[cfg(feature = "batch")]
pub fn verify_blocks(
    keys: &[Cid],
    blocks: impl IntoIterator<Item = Result<Option<Bytes>, Error>>,
    mut max_bytes: u64,
) -> Result<Vec<BlockRead>, Error> {
    let mut blocks = blocks.into_iter();
    let mut reads = Vec::with_capacity(keys.len());
    for &key in keys {
        let block = blocks.next().ok_or(Error::Mismatch)??;
        if let Some(bytes) = &block {
            max_bytes = max_bytes
                .checked_sub(bytes.len() as u64)
                .ok_or(Error::ByteLimit)?;
        }
        reads.push(BlockRead::verify(key, block)?);
    }
    if blocks.next().transpose()?.is_some() {
        return Err(Error::Mismatch);
    }
    Ok(reads)
}
