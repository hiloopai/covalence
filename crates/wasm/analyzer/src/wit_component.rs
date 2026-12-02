use std::{collections::HashMap, sync::Arc};

use wasmtime::component::{Linker, Resource, ResourceTable};

use crate::{
    BlockId, ExecOutcome,
    wit::{CasBlobHandle, CasRangeBlobSource, RangeVerifiedBlobSource, WitCasBlobHandle},
};

/// A retained handle shared by component resources in one invocation.
pub type SharedBlob = Arc<CasBlobHandle>;

wasmtime::component::bindgen!({
    path: "wit",
    world: "analyzer",
    with: { "covalence:cas/blobs.blob": SharedBlob },
    imports: { default: trappable },
});

use covalence::cas::blobs::{BlobError, Host, HostBlob};

/// Per-invocation resource table and verified source for the component ABI.
pub struct WitComponentHost {
    table: ResourceTable,
    source: CasRangeBlobSource,
    blobs: HashMap<BlockId, Arc<CasBlobHandle>>,
    first_error: Option<ExecOutcome>,
}

impl WitComponentHost {
    /// Create an empty resource table for the invocation.
    pub fn new(source: CasRangeBlobSource) -> Self {
        Self {
            table: ResourceTable::new(),
            source,
            blobs: HashMap::new(),
            first_error: None,
        }
    }

    /// Register the WIT imports in a component linker.
    pub fn add_to_linker<T: 'static>(
        linker: &mut Linker<T>,
        host: fn(&mut T) -> &mut Self,
    ) -> wasmtime::Result<()> {
        Analyzer::add_to_linker::<T, wasmtime::component::HasSelf<Self>>(linker, host)
    }

    /// Return the earliest CAS failure recorded in this invocation.
    pub fn first_error(&self) -> Option<&ExecOutcome> {
        self.first_error.as_ref()
    }

    fn fail(&mut self, error: ExecOutcome) -> BlobError {
        let mapped = match error {
            ExecOutcome::MissingBlob { .. } => BlobError::Missing,
            ExecOutcome::CorruptBlob { .. } => BlobError::Corrupt,
            _ => BlobError::Backend,
        };
        self.first_error.get_or_insert(error);
        mapped
    }
}

impl Host for WitComponentHost {
    fn open(
        &mut self,
        cid: Vec<u8>,
    ) -> wasmtime::Result<Result<Resource<Arc<CasBlobHandle>>, BlobError>> {
        let Ok(cid) = BlockId::from_bytes(&cid) else {
            return Ok(Err(BlobError::Corrupt));
        };
        let blob = if let Some(blob) = self.blobs.get(&cid) {
            blob.clone()
        } else {
            let blob = match self.source.open(cid) {
                Ok(blob) => Arc::new(blob),
                Err(error) => return Ok(Err(self.fail(error))),
            };
            self.blobs.insert(cid, blob.clone());
            blob
        };
        Ok(Ok(self.table.push(blob)?))
    }
}

impl HostBlob for WitComponentHost {
    fn cid(&mut self, blob: Resource<Arc<CasBlobHandle>>) -> wasmtime::Result<Vec<u8>> {
        Ok(self.table.get(&blob)?.cid().to_bytes())
    }

    fn len(&mut self, blob: Resource<Arc<CasBlobHandle>>) -> wasmtime::Result<u64> {
        Ok(self.table.get(&blob)?.len())
    }

    fn read(
        &mut self,
        blob: Resource<Arc<CasBlobHandle>>,
        offset: u64,
        len: u32,
    ) -> wasmtime::Result<Result<Vec<u8>, BlobError>> {
        let blob = self.table.get(&blob)?;
        if offset
            .checked_add(u64::from(len))
            .is_none_or(|end| end > blob.len())
        {
            return Ok(Err(BlobError::InvalidRange));
        }
        Ok(blob
            .read(offset, len)
            .map(|bytes| bytes.to_vec())
            .map_err(|error| self.fail(error)))
    }

    fn drop(&mut self, blob: Resource<Arc<CasBlobHandle>>) -> wasmtime::Result<()> {
        self.table.delete(blob)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;

    #[test]
    fn resource_operations_read_verified_bytes() {
        let cas = MemoryCas::default().into_dyn();
        let cid: BlockId = cas.put("hello".into()).unwrap().try_into().unwrap();
        let mut host = WitComponentHost::new(CasRangeBlobSource::new(cas));
        let blob = host.open(cid.to_bytes()).unwrap().unwrap();
        let borrow = || Resource::new_borrow(blob.rep());
        assert_eq!(host.cid(borrow()).unwrap(), cid.to_bytes());
        assert_eq!(host.len(borrow()).unwrap(), 5);
        assert_eq!(host.read(borrow(), 1, 3).unwrap().unwrap(), b"ell");
        assert!(matches!(
            host.read(borrow(), 0, 6).unwrap(),
            Err(BlobError::InvalidRange)
        ));
        host.drop(blob).unwrap();
    }
}
