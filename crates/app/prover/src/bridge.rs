use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use covalence_cas_checked::offline::Archive;
use covalence_cas_checked::{Authority, Evidence, Operation, Provider, Query, Scope, View};
use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::ObjectId;
use covalence_cas_trait::{self as cas, AsyncGet, AsyncPut, Cas, CasFuture, Get, Op, Put};
use covalence_lib_cid::{Bdasl, Cid, Fact};
use covalence_lib_data::Bytes;

use crate::check::{check_on, replay_on};
use crate::{Error, Outcome, Replay, pin};

struct DeclaredBlocks(BTreeMap<Cid, Fact>);

impl Provider for DeclaredBlocks {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, covalence_cas_checked::Error> {
        query.authorize_for(Operation::Read)?;
        Ok(self.0.get(&query.key()).cloned().map(Evidence::Fact))
    }
}

struct Inputs {
    view: View,
    declared: Arc<DeclaredBlocks>,
}

impl Get for Inputs {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, cas::Error> {
        let Some(expected) = self.declared.0.get(key) else {
            return Ok(None);
        };
        self.view
            .get(*key, expected.bytes().len())
            .map(|fact| fact.map(|fact| fact.bytes().clone()))
            .map_err(|source| cas::Error::Backend {
                source: Box::new(source),
            })
    }
}

impl AsyncGet for Inputs {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        cas::ready(self.get_unchecked(key))
    }
}

impl Put for Inputs {
    fn put(&self, _: Bytes) -> Result<Cid, cas::Error> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncPut for Inputs {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        cas::ready(self.put(bytes))
    }
}

impl Cas for Inputs {}

/// A prover session with receipt-declared inputs and separate scratch records.
pub struct ArchiveProver {
    root: Cid<Bdasl>,
    inputs: Arc<dyn Cas>,
    scratch: MemoryCas,
}

impl ArchiveProver {
    /// Verify an archive's pinned receipt and load its declared inputs.
    ///
    /// The issuer's scope must carry the receipt's public label. Every declared block is
    /// authorized and verified before the session can run a check. The bridge
    /// accepts an aggregate payload byte limit and retains the checked bytes
    /// in memory. During pinning, checking and replay, each input read checks
    /// the live authority again. Input reads are keyed by the full CID.
    pub fn open(
        path: impl AsRef<Path>,
        receipt_cid: Cid<Bdasl>,
        scope: Scope,
        authority: Arc<dyn Authority>,
        max_bytes: usize,
    ) -> Result<Self, Error> {
        use covalence_cas_checked::Error as CheckedError;

        let archive = Arc::new(Archive::open(path).map_err(|source| Error::Archive { source })?);
        let receipt = archive
            .receipt(receipt_cid)
            .map_err(|source| Error::Archive { source })?;
        if scope.public_id() != Some(receipt.scope_id.as_str()) {
            return Err(Error::Archive {
                source: CheckedError::Denied,
            });
        }
        let view = View::new(scope.clone(), authority.clone(), archive);
        let mut blocks = BTreeMap::new();
        let mut remaining = max_bytes;
        for cid in receipt.declared_blocks {
            let fact = view
                .get(cid.into(), remaining)
                .map_err(|source| match source {
                    CheckedError::Corrupt => Error::Corrupt { cid },
                    other => Error::Archive { source: other },
                })?
                .ok_or_else(|| Error::Missing { blocks: vec![cid] })?;
            remaining -= fact.bytes().len();
            blocks.insert(cid.into(), fact);
        }
        let declared = Arc::new(DeclaredBlocks(blocks));
        Ok(Self {
            root: receipt.projection_root,
            inputs: Arc::new(Inputs {
                view: View::new(scope, authority, declared.clone()),
                declared,
            }),
            scratch: MemoryCas::default(),
        })
    }

    /// Pin the proof at the exported commit, store its request and run the check.
    pub fn check(
        &self,
        object: ObjectId,
        checker: Cid<Bdasl>,
    ) -> Result<(Cid<Bdasl>, Outcome), Error> {
        let request = pin(self.inputs.clone(), self.root, object, checker)?;
        let cid = request.store(&self.scratch)?;
        Ok((cid, check_on(self.inputs.clone(), &self.scratch, cid)?))
    }

    /// Replay a verdict generated in this session.
    pub fn replay(&self, verdict: Cid<Bdasl>) -> Result<Replay, Error> {
        replay_on(self.inputs.clone(), &self.scratch, verdict)
    }

    /// Read the bytes of a generated request, dependency manifest or verdict.
    pub fn output(&self, cid: Cid<Bdasl>) -> Result<Option<Bytes>, Error> {
        let key: Cid = cid.into();
        Ok(self.scratch.get_unchecked(&key)?)
    }
}
