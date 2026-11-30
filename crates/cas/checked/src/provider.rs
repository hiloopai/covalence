use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};

use covalence_cas_kv::Compression;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;

use crate::compressed::{bounded_cas, decode_error};
use crate::stream::Spool;
use crate::{Authority, BoundedKv, Error, IrohProof, Operation, Scope};

/// Unchecked bytes returned by a provider.
#[derive(Clone, Debug)]
pub struct Unchecked(pub Bytes);

/// Bytes a provider vouches for under the requested key.
#[derive(Clone, Debug)]
pub struct Vouched(pub Bytes);

/// A provider answer before the view checks it against its query.
#[derive(Clone, Debug)]
pub enum Evidence {
    /// The provider makes no integrity claim.
    Unchecked(Unchecked),
    /// The provider vouches for the answer.
    Vouched(Vouched),
    /// The bytes were checked against this fact's own key, not necessarily the query.
    Fact(Fact),
}

impl Evidence {
    pub(crate) fn bytes(&self) -> &Bytes {
        match self {
            Self::Unchecked(Unchecked(bytes)) | Self::Vouched(Vouched(bytes)) => bytes,
            Self::Fact(fact) => fact.bytes(),
        }
    }

    pub(crate) fn check(self, query: &Query<'_>) -> Result<Fact, Error> {
        if self.bytes().len() > query.max_bytes {
            return Err(Error::Budget);
        }
        match self {
            Self::Fact(fact) if *fact.claim() == query.key => Ok(fact),
            Self::Fact(_) => Err(Error::Corrupt),
            Self::Unchecked(Unchecked(bytes)) | Self::Vouched(Vouched(bytes)) => {
                Fact::new(query.key, bytes).map_err(Error::from)
            }
        }
    }
}

/// An operation against an immutable key in the original access scope.
pub struct Query<'a> {
    scope: &'a Arc<Scope>,
    authority: &'a Arc<dyn Authority>,
    key: Cid,
    operation: Operation,
    max_bytes: usize,
    work: Option<&'a crate::walk::Work>,
    admissions: Mutex<Vec<(Arc<Retention>, Fact)>>,
}

impl<'a> Query<'a> {
    pub(crate) fn new(
        scope: &'a Arc<Scope>,
        authority: &'a Arc<dyn Authority>,
        operation: Operation,
        key: Cid,
        max_bytes: usize,
    ) -> Self {
        Self {
            scope,
            authority,
            key,
            operation,
            max_bytes,
            work: None,
            admissions: Mutex::default(),
        }
    }

    pub(crate) fn with_work(mut self, work: Option<&'a crate::walk::Work>) -> Self {
        self.work = work;
        self
    }

    /// The key exactly as requested, including its codec.
    pub fn key(&self) -> Cid {
        self.key
    }

    /// The original access scope; never replace it with a more privileged one.
    pub fn scope(&self) -> &Scope {
        self.scope
    }

    /// The maximum number of bytes the provider may return or stage.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Check the original operation against the live lease and authority again.
    pub fn authorize(&self) -> Result<(), Error> {
        if let Some(work) = self.work {
            work.charge()?;
        }
        self.scope
            .authorize(self.authority.as_ref(), self.operation, &self.key)
    }

    /// Reject a mismatched operation, then check its live lease and authority.
    pub fn authorize_for(&self, operation: Operation) -> Result<(), Error> {
        if self.operation != operation {
            return Err(Error::Denied);
        }
        self.authorize()
    }

    fn authorize_stage(&self, fact: &Fact) -> Result<(), Error> {
        self.authorize_for(Operation::Stage)?;
        if *fact.claim() != self.key {
            return Err(Error::Corrupt);
        }
        if fact.bytes().len() > self.max_bytes {
            return Err(Error::Budget);
        }
        Ok(())
    }

    pub(crate) fn finish_read(self, found: bool) -> Result<(), Error> {
        self.authorize_for(Operation::Read)?;
        if found {
            for (retention, fact) in self
                .admissions
                .into_inner()
                .map_err(|_| Error::Overloaded)?
            {
                retention.admit(self.scope, self.authority, fact);
            }
        }
        Ok(())
    }
}

/// Blocking I/O in the caller's original scope.
///
/// `None` is a non-authoritative miss. Denial, corruption and transport errors
/// must not be represented as misses. Respect the byte bound before allocating
/// or collecting a reply. A provider is not trusted to create checked facts
/// for the requested key: the view checks any returned evidence itself.
/// Use [`Query::authorize_for`] before accessing storage with a query.
pub trait Provider: Send + Sync {
    /// Read a whole block, with the level of evidence provided by this store.
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error>;

    /// Read a proof covering `range` and the final BLAKE3 chunk.
    fn prove(&self, query: &Query<'_>, range: Range<u64>) -> Result<Option<IrohProof>, Error> {
        query.authorize_for(Operation::Read)?;
        let _ = range;
        Err(Error::Unsupported)
    }

    /// Stage a checked block in the current write lease, without publishing a root.
    fn stage(&self, query: &Query<'_>, fact: Fact) -> Result<(), Error> {
        query.authorize_for(Operation::Stage)?;
        let _ = fact;
        Err(Error::Unsupported)
    }
}

/// An adapter for a legacy Covalence store behind the view's own authority.
pub struct Legacy {
    store: Arc<dyn Cas>,
    streaming: bool,
    sha256_reads: bool,
}

impl Legacy {
    /// Wrap a local BLAKE3 store with bounded range reads (such as memory or SQLite).
    ///
    /// The backend must honor the range bound or already hold the whole block
    /// in memory. Do not use this adapter for remote or compressed storage.
    pub fn local(store: Arc<dyn Cas>) -> Self {
        Self {
            store,
            streaming: false,
            sha256_reads: false,
        }
    }

    /// Wrap a BLAKE3 store with independent stored-byte and decoded-byte limits.
    ///
    /// Uses the key layout of [`KvCas::new`](covalence_cas_kv::KvCas::new).
    /// A source without bounded reads is not queried through an unbounded
    /// fallback. Decoded bytes stay in a private spool bounded by the query
    /// until EOF and verification.
    pub fn streaming(
        source: Arc<dyn BoundedKv>,
        compression: Compression,
        max_stored_bytes: u64,
    ) -> Self {
        Self {
            store: Arc::new(bounded_cas(source, compression, max_stored_bytes)),
            streaming: true,
            sha256_reads: false,
        }
    }

    /// Enable SHA-256 reads on a local adapter whose store supports them.
    pub fn with_sha256_reads(mut self) -> Self {
        self.sha256_reads = true;
        self
    }
}

impl Provider for Legacy {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        let key = query.key();
        if key.raw_blake3().is_none()
            && !(self.sha256_reads && !self.streaming && key.raw_sha256().is_some())
        {
            return Err(Error::Unsupported);
        }
        if self.streaming {
            let mut spool = Spool::new(query.max_bytes());
            let result = self.store.get_to(&key, &mut spool).map_err(decode_error);
            if spool.exceeded() {
                return Err(Error::Budget);
            }
            let Some(len) = result? else {
                return if spool.is_empty() {
                    Ok(None)
                } else {
                    Err(Error::Corrupt)
                };
            };
            return Ok(Some(Evidence::Fact(spool.finish(key, len)?)));
        }
        let limit = (query.max_bytes() as u64)
            .checked_add(1)
            .ok_or(Error::Budget)?;
        if let Some(fact) = self.store.get_retained_fact(&key, query.max_bytes())? {
            if !fact.claim().same_multihash(&key) {
                return Err(Error::Corrupt);
            }
            if fact.bytes().len() > query.max_bytes() {
                return Err(Error::Budget);
            }
            return Ok(Some(Evidence::Fact(fact.with_codec(key.codec())?)));
        }
        let Some(bytes) = self.store.get_range_unchecked(&key, 0, limit)? else {
            return Ok(None);
        };
        if bytes.len() > query.max_bytes() {
            return Err(Error::Budget);
        }
        Ok(Some(Evidence::Unchecked(Unchecked(bytes))))
    }

    fn stage(&self, query: &Query<'_>, fact: Fact) -> Result<(), Error> {
        query.authorize_stage(&fact)?;
        let physical_key = query.key().raw_blake3().ok_or(Error::Unsupported)?;
        if self.store.put_fact(fact)?.raw_blake3() != Some(physical_key) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// Sequential mirrors; only a miss allows trying the next child with the same query.
pub struct Mirrored {
    first: Arc<dyn Provider>,
    second: Arc<dyn Provider>,
}

impl Mirrored {
    /// Read first from `first`, then from `second` only on a miss.
    pub fn new(first: Arc<dyn Provider>, second: Arc<dyn Provider>) -> Self {
        Self { first, second }
    }
}

impl Provider for Mirrored {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        match self.first.read(query)? {
            Some(answer) => Ok(Some(answer)),
            None => {
                query.authorize()?;
                self.second.read(query)
            }
        }
    }

    fn prove(&self, query: &Query<'_>, range: Range<u64>) -> Result<Option<IrohProof>, Error> {
        query.authorize_for(Operation::Read)?;
        match self.first.prove(query, range.clone())? {
            Some(answer) => Ok(Some(answer)),
            None => {
                query.authorize()?;
                self.second.prove(query, range)
            }
        }
    }
}

/// A bounded FIFO cache of whole facts, partitioned by authority, scope and key.
///
/// Only checked successful reads are retained. Misses, denials and failed
/// validation are not cached. The view checks authorization even on hits and
/// admits new entries only after a successful whole-block read.
pub struct Cache {
    remote: Arc<dyn Provider>,
    retention: Arc<Retention>,
}

struct Retention {
    max_entries: usize,
    max_bytes: usize,
    entries: Mutex<Entries>,
}

struct Entry {
    scope: Arc<Scope>,
    authority: Weak<dyn Authority>,
    fact: Fact,
}

impl Entry {
    fn matches(&self, scope: &Arc<Scope>, authority: &Arc<dyn Authority>, key: &Cid) -> bool {
        std::ptr::addr_eq(self.authority.as_ptr(), Arc::as_ptr(authority))
            && self.scope == *scope
            && self.fact.claim() == key
    }
}

#[derive(Default)]
struct Entries {
    ordered: VecDeque<Entry>,
    bytes: usize,
}

impl Retention {
    fn admit(&self, scope: &Arc<Scope>, authority: &Arc<dyn Authority>, fact: Fact) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries
            .ordered
            .iter()
            .any(|entry| entry.matches(scope, authority, fact.claim()))
        {
            return;
        }
        let len = fact.bytes().len();
        while entries.ordered.len() >= self.max_entries || entries.bytes > self.max_bytes - len {
            let Some(evicted) = entries.ordered.pop_front() else {
                return;
            };
            entries.bytes -= evicted.fact.bytes().len();
        }
        entries.ordered.push_back(Entry {
            scope: scope.clone(),
            authority: Arc::downgrade(authority),
            fact,
        });
        entries.bytes += len;
    }
}

impl Cache {
    /// Cache at most `max_entries` facts and `max_bytes` logical payload bytes.
    pub fn new(remote: Arc<dyn Provider>, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            remote,
            retention: Arc::new(Retention {
                max_entries,
                max_bytes,
                entries: Mutex::default(),
            }),
        }
    }

    /// Number of retained entries, across all scopes, for store operators.
    pub fn entries(&self) -> Result<usize, Error> {
        Ok(self
            .retention
            .entries
            .lock()
            .map_err(|_| Error::Overloaded)?
            .ordered
            .len())
    }
}

impl Provider for Cache {
    #[tracing::instrument(target = "covalence_cas", name = "cas.provider.cache", skip_all, fields(cache.outcome = tracing::field::Empty))]
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        if let Some(entry) = self
            .retention
            .entries
            .lock()
            .map_err(|_| Error::Overloaded)?
            .ordered
            .iter()
            .find(|entry| entry.matches(query.scope, query.authority, &query.key))
        {
            if entry.fact.bytes().len() > query.max_bytes() {
                return Err(Error::Budget);
            }
            tracing::Span::current().record("cache.outcome", "hit");
            return Ok(Some(Evidence::Fact(entry.fact.clone())));
        }

        tracing::Span::current().record("cache.outcome", "miss");
        let Some(answer) = tracing::info_span!(target: "covalence_cas", "cas.provider.read")
            .in_scope(|| self.remote.read(query))?
        else {
            return Ok(None);
        };
        let fact = answer.check(query)?;
        if self.retention.max_entries != 0 && fact.bytes().len() <= self.retention.max_bytes {
            let mut admissions = query.admissions.lock().map_err(|_| Error::Overloaded)?;
            admissions.try_reserve(1).map_err(|_| Error::Budget)?;
            admissions.push((self.retention.clone(), fact.clone()));
        }
        Ok(Some(Evidence::Fact(fact)))
    }

    fn prove(&self, query: &Query<'_>, range: Range<u64>) -> Result<Option<IrohProof>, Error> {
        query.authorize_for(Operation::Read)?;
        self.remote.prove(query, range)
    }

    fn stage(&self, query: &Query<'_>, fact: Fact) -> Result<(), Error> {
        query.authorize_stage(&fact)?;
        self.remote.stage(query, fact)
    }
}
