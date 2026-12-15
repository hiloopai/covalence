use std::collections::BTreeMap;

use covalence_cas_client::{BlockWalk, WalkError, put_verified};
use covalence_cas_trait::{Get, Put};
use covalence_lib_cid::{Bdasl, Cid, Multicodec};
use covalence_lib_dasl::{DecodeProfile, Value};

use crate::{Dag, Error, Export, Limits, bad};

/// A failure to store or reconstruct a linked Lean export.
#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum StoreError {
    /// The export is invalid or exceeds a decoding budget.
    #[snafu(context(false), display("{source}"))]
    Export {
        /// The export validation error.
        source: Error,
    },
    /// A block write or receipt check failed.
    #[snafu(context(false), display("{source}"))]
    Write {
        /// The underlying store error.
        source: covalence_cas_trait::Error,
    },
    /// A linked block was missing, invalid, unreadable or over budget.
    #[snafu(context(false), display("{source}"))]
    Walk {
        /// The graph traversal error.
        source: WalkError,
    },
}

impl Export {
    /// Store the export's DRISL blocks, check write receipts and return the manifest CID.
    ///
    /// A failed write can leave some blocks in the store.
    pub fn put(&self, store: &(impl Put + ?Sized)) -> Result<Cid<Bdasl>, StoreError> {
        let dag = self.to_dag()?;
        for value in dag.blocks().values() {
            let data = value.encode().map_err(|e| bad(e.to_string()))?;
            put_verified(store, data.into())?;
        }
        Ok(dag
            .root()
            .parse::<Cid<Bdasl>>()
            .map_err(|e| bad(e.to_string()))?)
    }

    /// Read and validate a linked export within byte, event and distinct-block limits.
    ///
    /// The byte budget applies to the collected blocks and to the reconstructed
    /// NDJSON separately. The store may fetch a whole block before the size check.
    pub fn get(
        store: &(impl Get + ?Sized),
        root: Cid,
        limits: Limits,
        max_blocks: usize,
    ) -> Result<Self, StoreError> {
        let mut walk = BlockWalk::new(max_blocks, limits.bytes as u64);
        walk.add_root(root)?;
        let mut blocks = BTreeMap::new();
        while let Some((key, bytes)) = walk.next_block(store)? {
            if key.codec() != Multicodec::DAG_CBOR || key.hash() != Multicodec::BLAKE3 {
                return Err(bad("expected a DRISL BLAKE3 export block").into());
            }
            let value = Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)
                .map_err(|e| bad(e.to_string()))?;
            blocks.insert(key.to_string(), value);
        }
        Ok(Dag::resolve(&root.to_string(), &blocks, limits)?)
    }
}
