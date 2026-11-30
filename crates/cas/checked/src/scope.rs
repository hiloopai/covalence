use std::io::{self, Read, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use covalence_lib_cid::range::{CheckedRange, verify_iroh};
use covalence_lib_cid::{Cid, Codec, Fact};
use covalence_lib_dasl::{DecodeProfile, Value};

use crate::stream::Spool;
use crate::{CheckedStream, Error, Evidence, Provider, Query, Unchecked, Vouched};

/// The operation an authority must authorize for the exact key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// Read immutable bytes or evidence.
    Read,
    /// Stage a block without publishing a root.
    Stage,
}

/// An issuer's principal, namespace, grant snapshot and renewable lease.
///
/// The grant snapshot is an opaque identifier for the root set or direct
/// grants that the authority will consult. It is not a grant by itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    principal: String,
    namespace: String,
    snapshot: String,
    public_id: Option<String>,
    policy_version: u64,
    until: Instant,
}

impl Scope {
    /// Describe an access scope from authenticated, issuer-controlled values.
    pub fn new(
        principal: String,
        namespace: String,
        snapshot: String,
        policy_version: u64,
        until: Instant,
    ) -> Self {
        Self {
            principal,
            namespace,
            snapshot,
            public_id: None,
            policy_version,
            until,
        }
    }

    /// Bind an issuer-approved public label to this grant snapshot for reports.
    ///
    /// Only the credential issuer should set this label. Use a nonempty label
    /// distinct from the private snapshot identifier.
    pub fn with_public_id(mut self, id: String) -> Result<Self, Error> {
        if id.is_empty() || id == self.snapshot {
            return Err(Error::Denied);
        }
        self.public_id = Some(id);
        Ok(self)
    }

    /// The approved public label, if the issuer supplied one.
    pub fn public_id(&self) -> Option<&str> {
        self.public_id.as_deref()
    }

    /// The authenticated caller.
    pub fn principal(&self) -> &str {
        &self.principal
    }

    /// The caller's storage namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The identifier of the pinned grant snapshot.
    pub fn snapshot(&self) -> &str {
        &self.snapshot
    }

    /// The version of the policy under which this scope was issued.
    pub fn policy_version(&self) -> u64 {
        self.policy_version
    }

    /// The instant at or after which this lease cannot be used.
    pub fn expires_at(&self) -> Instant {
        self.until
    }

    pub(crate) fn same_partition(&self, other: &Self) -> bool {
        self.principal == other.principal
            && self.namespace == other.namespace
            && self.snapshot == other.snapshot
            && self.policy_version == other.policy_version
    }

    pub(crate) fn authorize(
        &self,
        authority: &dyn Authority,
        operation: Operation,
        key: &Cid,
    ) -> Result<(), Error> {
        if Instant::now() >= self.until {
            return Err(Error::Denied);
        }
        authority.authorize(self, operation, key)?;
        if Instant::now() >= self.until {
            return Err(Error::Denied);
        }
        Ok(())
    }
}

/// Live policy for reads and staging within a pinned scope.
///
/// Implementations must check current revocations and policy version as well
/// as the namespace, principal and pinned grants. A separate backend-only
/// denial mechanism cannot revoke an entry already in a front cache.
pub trait Authority: Send + Sync {
    /// Allow the named operation, or return a denial or authority failure.
    fn authorize(&self, scope: &Scope, operation: Operation, key: &Cid) -> Result<(), Error>;
}

impl<F> Authority for F
where
    F: Fn(&Scope, Operation, &Cid) -> Result<(), Error> + Send + Sync,
{
    fn authorize(&self, scope: &Scope, operation: Operation, key: &Cid) -> Result<(), Error> {
        self(scope, operation, key)
    }
}

/// Limits for one checked range operation.
#[derive(Clone, Copy, Debug)]
pub struct RangeLimits {
    /// Combined proof and returned-byte limit.
    pub proof_bytes: usize,
    /// Permit a whole-object fallback up to this many bytes, or disable it.
    pub fallback_bytes: Option<usize>,
}

/// A read and stage handle that checks live authorization for every operation.
pub struct View {
    pub(crate) scope: Arc<Scope>,
    authority: Arc<dyn Authority>,
    pub(crate) provider: Arc<dyn Provider>,
}

impl View {
    /// Bind a provider to the issuer's scope and live authority.
    pub fn new(scope: Scope, authority: Arc<dyn Authority>, provider: Arc<dyn Provider>) -> Self {
        Self {
            scope: Arc::new(scope),
            authority,
            provider,
        }
    }

    /// Use a renewed scope without changing the provider or authority.
    ///
    /// The credential issuer, not a request, supplies the new scope.
    pub fn with_scope(&self, scope: Scope) -> Self {
        Self::new(scope, self.authority.clone(), self.provider.clone())
    }

    pub(crate) fn query(
        &self,
        operation: Operation,
        key: Cid,
        max_bytes: usize,
    ) -> Result<Query<'_>, Error> {
        self.read_query(operation, key, max_bytes, None)
    }

    pub(crate) fn read_query<'a>(
        &'a self,
        operation: Operation,
        key: Cid,
        max_bytes: usize,
        work: Option<&'a crate::walk::Work>,
    ) -> Result<Query<'a>, Error> {
        let query =
            Query::new(&self.scope, &self.authority, operation, key, max_bytes).with_work(work);
        query.authorize()?;
        Ok(query)
    }

    #[tracing::instrument(target = "covalence_cas", name = "cas.checked.read", skip_all)]
    fn read<T>(
        &self,
        key: Cid,
        max_bytes: usize,
        convert: impl FnOnce(Evidence, &Query<'_>) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        self.read_with_work(key, max_bytes, None, convert)
    }

    fn read_with_work<T>(
        &self,
        key: Cid,
        max_bytes: usize,
        work: Option<&crate::walk::Work>,
        convert: impl FnOnce(Evidence, &Query<'_>) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let query = self.read_query(Operation::Read, key, max_bytes, work)?;
        if let Some(work) = work {
            work.charge()?;
        }
        let answer = self
            .provider
            .read(&query)?
            .map(|evidence| {
                if evidence.bytes().len() > max_bytes {
                    return Err(Error::Budget);
                }
                convert(evidence, &query)
            })
            .transpose()?;
        query.finish_read(answer.is_some())?;
        Ok(answer)
    }

    /// Read byte data without checking its name.
    pub fn get_unchecked(&self, key: Cid, max_bytes: usize) -> Result<Option<Unchecked>, Error> {
        self.read(key, max_bytes, |answer, _| {
            Ok(Unchecked(answer.bytes().clone()))
        })
    }

    /// Read bytes vouched for by the provider, or verify them locally if it does not vouch.
    pub fn get_vouched(&self, key: Cid, max_bytes: usize) -> Result<Option<Vouched>, Error> {
        self.read(key, max_bytes, |answer, query| match answer {
            Evidence::Vouched(vouched) => Ok(vouched),
            answer => Ok(Vouched(answer.check(query)?.bytes().clone())),
        })
    }

    /// Read a locally verified fact for exactly `key`.
    pub fn get(&self, key: Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        self.read(key, max_bytes, Evidence::check)
    }

    pub(crate) fn get_metered(
        &self,
        key: Cid,
        max_bytes: usize,
        work: &crate::walk::Work,
    ) -> Result<Option<Fact>, Error> {
        self.read_with_work(key, max_bytes, Some(work), Evidence::check)
            .map_err(|e| match e {
                Error::Budget => crate::walk::exceeded(crate::BudgetLimit::Bytes),
                other => other,
            })
    }

    /// Read facts in request order, subject to aggregate block and byte limits.
    pub fn get_many(
        &self,
        keys: &[Cid],
        max_blocks: usize,
        max_bytes: usize,
    ) -> Result<Vec<Option<Fact>>, Error> {
        if keys.len() > max_blocks {
            return Err(Error::Budget);
        }
        let mut remaining = max_bytes;
        let mut facts = Vec::new();
        facts
            .try_reserve_exact(keys.len())
            .map_err(|_| Error::Budget)?;
        for key in keys {
            let fact = self.get(*key, remaining)?;
            remaining -= fact.as_ref().map_or(0, |fact| fact.bytes().len());
            facts.push(fact);
        }
        for key in keys {
            self.scope
                .authorize(self.authority.as_ref(), Operation::Read, key)?;
        }
        Ok(facts)
    }

    /// Read exactly an interval, using proof evidence or an explicitly bounded fallback.
    ///
    /// Absence, denial and malformed evidence never trigger fallback. Ranges
    /// are exact, not clamped to an unverified end-of-file.
    pub fn get_range(
        &self,
        key: Cid,
        range: Range<u64>,
        limits: RangeLimits,
    ) -> Result<Option<CheckedRange>, Error> {
        let query = self.query(Operation::Read, key, limits.proof_bytes)?;
        if range.start > range.end {
            return Err(Error::Bounds);
        }
        let proof = match key.raw_blake3().filter(|raw| Cid::from(*raw) == key) {
            Some(raw) => match self.provider.prove(&query, range.clone()) {
                Ok(Some(proof)) => {
                    let fact = verify_iroh(raw, proof.len, range, &proof.bytes, limits.proof_bytes);
                    query.authorize()?;
                    return Ok(Some(fact?));
                }
                Ok(None) => {
                    query.authorize()?;
                    return Ok(None);
                }
                Err(Error::Bounds) => Error::Corrupt,
                Err(error) => error,
            },
            None => Error::Unsupported,
        };
        if !matches!(proof, Error::Unsupported | Error::ProofUnavailable) {
            return Err(proof);
        }
        let limit = limits.fallback_bytes.ok_or(proof)?;
        self.read(key, limit, |answer, query| {
            let fact = answer.check(query)?;
            Ok(CheckedRange::from_fact(&fact, range)?)
        })
    }

    /// Open a stream of authenticated intervals without whole-object fallback.
    ///
    /// The first proof is fetched at open. A miss returns `Ok(None)`, which
    /// is not authenticated EOF. A later miss fails with [`Error::Incomplete`].
    /// Every frame must authenticate `size`, and the buffered first frame
    /// is reauthorized before it is released.
    pub fn proof_stream(
        &self,
        key: Cid,
        size: u64,
        interval_bytes: NonZeroU64,
        max_intervals: NonZeroUsize,
        proof_bytes: usize,
    ) -> Result<Option<CheckedStream<impl Iterator<Item = Result<CheckedRange, Error>> + '_>>, Error>
    {
        self.query(Operation::Read, key, proof_bytes)?;
        if size.div_ceil(interval_bytes.get()).max(1) > max_intervals.get() as u64 {
            return Err(Error::Budget);
        }
        let read_frame = move |range| {
            let frame = self.get_range(
                key,
                range,
                RangeLimits {
                    proof_bytes,
                    fallback_bytes: None,
                },
            )?;
            if frame
                .as_ref()
                .is_some_and(|fact| fact.extent().len() != size)
            {
                return Err(Error::Corrupt);
            }
            Ok(frame)
        };
        let mut offset = interval_bytes.get().min(size);
        let Some(first) = read_frame(0..offset)? else {
            return Ok(None);
        };
        let mut first = Some(first);
        let source = std::iter::from_fn(move || {
            if let Some(first) = first.take() {
                return Some(self.query(Operation::Read, key, proof_bytes).map(|_| first));
            }
            if offset == size {
                return None;
            }
            let end = offset.saturating_add(interval_bytes.get()).min(size);
            let range = offset..end;
            offset = end;
            Some(read_frame(range).and_then(|frame| frame.ok_or(Error::Incomplete)))
        });
        Ok(Some(CheckedStream::new(key, source)))
    }

    /// Stage exactly one complete byte stream, even when the block already exists.
    ///
    /// No stage is attempted until the byte bound, actual EOF, length, digest
    /// and current write lease have all been checked. DRISL blocks must pass
    /// the strict profile.
    pub fn stage(
        &self,
        key: Cid,
        len: u64,
        source: impl Read,
        max_bytes: usize,
    ) -> Result<(), Error> {
        self.stage_with_profile(key, len, source, max_bytes, DecodeProfile::Strict)
    }

    /// Stage a complete byte stream, admitting BLAKE3 links in DRISL blocks.
    ///
    /// This applies the BDASL profile and the same stream and lease checks as
    /// [`Self::stage`].
    pub fn stage_bdasl(
        &self,
        key: Cid,
        len: u64,
        source: impl Read,
        max_bytes: usize,
    ) -> Result<(), Error> {
        self.stage_with_profile(key, len, source, max_bytes, DecodeProfile::Bdasl)
    }

    fn stage_with_profile(
        &self,
        key: Cid,
        len: u64,
        mut source: impl Read,
        max_bytes: usize,
        profile: DecodeProfile,
    ) -> Result<(), Error> {
        let query = self.query(Operation::Stage, key, max_bytes)?;
        if len > max_bytes as u64 {
            return Err(Error::Budget);
        }
        let mut spool = Spool::new(len as usize);
        let mut remaining = len;
        let mut buffer = [0; 8192];
        loop {
            query.authorize()?;
            let ask = remaining.saturating_add(1).min(buffer.len() as u64) as usize;
            let count = match source.read(&mut buffer[..ask]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            if count == 0 {
                break;
            }
            remaining = remaining.checked_sub(count as u64).ok_or(Error::Corrupt)?;
            spool.write_all(&buffer[..count])?;
        }
        let fact = spool.finish(key, len)?;
        let validation = if key.codec() == Codec::Drisl.code() {
            Value::decode_with_profile(fact.bytes(), profile)
                .map(drop)
                .map_err(|_| Error::MalformedRecord)
        } else {
            Ok(())
        };
        query.authorize()?;
        validation?;
        self.provider.stage(&query, fact)
    }
}
