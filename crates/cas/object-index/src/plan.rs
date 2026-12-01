//! Bounded publication plans for caller-owned transactions.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use covalence_cas_trait::{AsyncGet, AsyncPut, CasFuture, Get, Op, Put, ready};
use covalence_lib_cid::{Blake3, Fact};
use covalence_lib_dasl::DecodeProfile;

use super::*;
use covalence_cas_trait::Error as StoreError;
use std::io::{self, Write};

/// Maximum work allowed during preparation or validation.
#[derive(Clone, Copy, Debug)]
pub struct PlanLimits {
    /// Maximum read attempts, including scratch reads.
    pub max_reads: u64,
    /// Maximum bytes returned by reads.
    pub max_read_bytes: u64,
    /// Maximum blocks in the final write set.
    pub max_writes: u64,
    /// Maximum bytes in the final write set.
    pub max_write_bytes: u64,
    /// Maximum scratch writes, including repeats and discarded blocks.
    pub max_intermediate_writes: u64,
    /// Maximum bytes submitted to scratch.
    pub max_intermediate_bytes: u64,
    /// Maximum state opens, logical row edits and admission row visits.
    pub max_index_work: u64,
}

/// Work measured during successful preparation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanUsage {
    /// Read attempts.
    pub reads: u64,
    /// Bytes returned by reads.
    pub read_bytes: u64,
    /// Writes to scratch.
    pub intermediate_writes: u64,
    /// Bytes submitted to scratch.
    pub intermediate_bytes: u64,
    /// Final blocks.
    pub writes: u64,
    /// Final block bytes.
    pub write_bytes: u64,
    /// State opens, logical row edits and admission row visits.
    pub index_work: u64,
}

/// Bytes paired with the typed address they prove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedBlock {
    cid: Cid<Bdasl>,
    bytes: Bytes,
}

impl StagedBlock {
    /// Check a block's digest and, for DRISL, its canonical BDASL encoding.
    pub fn new(cid: Cid<Bdasl>, bytes: Bytes) -> Result<Self, PlanError> {
        let fact = Fact::new(cid, bytes).map_err(|_| PlanError::InvalidBlock { cid })?;
        if !is_content_format(cid.format()) {
            return Err(PlanError::InvalidBlock { cid });
        }
        if cid.codec() == Codec::Drisl.code() {
            Value::from_fact_with_profile(&fact, DecodeProfile::Bdasl)
                .map_err(|_| PlanError::InvalidBlock { cid })?;
        }
        Ok(Self {
            cid,
            bytes: fact.bytes().clone(),
        })
    }

    /// The full typed content address.
    pub fn cid(&self) -> Cid<Bdasl> {
        self.cid
    }

    /// The verified bytes.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

/// A candidate commit and the blocks needed to install it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachedPlan {
    /// Head observed during preparation.
    pub base_commit: Option<Cid<Bdasl>>,
    /// Generation observed during preparation.
    pub expected_generation: u64,
    /// Proposed commit CID.
    pub new_commit: Cid<Bdasl>,
    /// Proposed index descriptor CID.
    pub new_state: Cid<Bdasl>,
    /// Reachable staged blocks, strictly ordered by full CID bytes.
    pub writes: Vec<StagedBlock>,
    /// Reachable blocks supplied by the base, strictly ordered by full CID bytes.
    pub retained_dependencies: Vec<Cid<Bdasl>>,
    /// Measured preparation work. Apply independently measures its own reads and row visits.
    pub usage: PlanUsage,
}

/// Failure to prepare or verify a detached plan.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum PlanError {
    /// The observed head differs from the prepared head.
    StaleBase,
    /// The observed generation differs from the prepared generation.
    StaleGeneration,
    /// A read, write, byte or index work budget was exceeded.
    Budget,
    /// The commit header, genesis generation or block manifest is inconsistent.
    InvalidPlan,
    /// A block failed its digest, codec or encoding check.
    InvalidBlock {
        /// The rejected address.
        cid: Cid<Bdasl>,
    },
    /// The index worker could not start or panicked.
    Worker {
        /// The worker failure.
        source: io::Error,
    },
    /// A checked index, commit or history operation failed.
    #[snafu(context(false))]
    Index {
        /// The underlying error.
        source: Error,
    },
}

fn charge(total: &mut u64, amount: u64, limit: u64) -> Result<(), PlanError> {
    *total = total
        .checked_add(amount)
        .filter(|&n| n <= limit)
        .ok_or(PlanError::Budget)?;
    Ok(())
}

#[derive(Default)]
struct Scratch {
    blocks: BTreeMap<Cid, Bytes>,
    usage: PlanUsage,
    pending_encodings: u64,
    failed: bool,
    exhausted: bool,
}

/// A read-only block source with a metadata-only size lookup.
///
/// Use one stable view for both methods. A transaction adapter can obtain
/// the size with a length query before reading the block bytes.
pub trait PlanSource: Get {
    /// Return the size without loading the block bytes, or absence.
    fn block_size(&self, cid: &Cid) -> Result<Option<u64>, StoreError>;
}

enum ReadRequest {
    Size(Cid, mpsc::SyncSender<Result<Option<u64>, StoreError>>),
    Block(Cid, mpsc::SyncSender<Result<Option<Bytes>, StoreError>>),
}

fn digest_key(cid: &Cid) -> Cid {
    Cid::new(
        Format {
            codec: Codec::Raw.code(),
            hash: cid.hash(),
        },
        cid.digest(),
    )
    .expect("valid multihash")
}

struct Overlay {
    scratch: Arc<Mutex<Scratch>>,
    limits: PlanLimits,
    requests: mpsc::Sender<ReadRequest>,
    // Only typed reads made during admission contribute to the final closure.
    seen: Mutex<BTreeSet<Vec<u8>>>,
    supplied: Option<BTreeMap<Vec<u8>, Bytes>>,
    prefer_base: bool,
    base_only: AtomicBool,
    retained: Mutex<BTreeSet<Vec<u8>>>,
}

fn budget_error() -> StoreError {
    StoreError::Io {
        source: std::io::Error::other("detached plan budget exceeded"),
    }
}

impl Overlay {
    fn index_work(&self, units: u64) -> Result<(), PlanError> {
        charge(
            &mut self.scratch.lock().unwrap().usage.index_work,
            units,
            self.limits.max_index_work,
        )
    }

    fn charge_read(&self) -> Result<(), StoreError> {
        let mut scratch = self.scratch.lock().unwrap();
        if charge(&mut scratch.usage.reads, 1, self.limits.max_reads).is_err() {
            scratch.exhausted = true;
            return Err(budget_error());
        }
        Ok(())
    }

    fn request<T>(
        &self,
        message: impl FnOnce(mpsc::SyncSender<Result<T, StoreError>>) -> ReadRequest,
    ) -> Result<T, StoreError> {
        self.charge_read()?;
        let (tx, rx) = mpsc::sync_channel(0);
        self.requests
            .send(message(tx))
            .map_err(|_| worker_closed())?;
        rx.recv().map_err(|_| worker_closed())?
    }

    fn local(&self, key: &Cid) -> Option<Bytes> {
        if self.base_only.load(Ordering::Relaxed) {
            return None;
        }
        match &self.supplied {
            Some(supplied) => supplied.get(&key.to_bytes()).cloned(),
            None => self
                .scratch
                .lock()
                .unwrap()
                .blocks
                .get(&digest_key(key))
                .cloned(),
        }
    }

    fn locate(&self, key: &Cid) -> Result<Option<LocatedBlock>, StoreError> {
        let local = self.local(key);
        if (self.prefer_base || local.is_none())
            && let Some(size) = self.request(|reply| ReadRequest::Size(*key, reply))?
        {
            return Ok(Some((size, None)));
        }
        if let Some(bytes) = local {
            self.charge_read()?;
            return Ok(Some((bytes.len() as u64, Some(bytes))));
        }
        Ok(None)
    }

    fn charge_bytes(&self, size: u64) -> Result<(), StoreError> {
        let mut scratch = self.scratch.lock().unwrap();
        if charge(
            &mut scratch.usage.read_bytes,
            size,
            self.limits.max_read_bytes,
        )
        .is_err()
        {
            scratch.exhausted = true;
            return Err(budget_error());
        }
        Ok(())
    }

    fn stage_bytes(
        &self,
        bytes: Bytes,
        key: impl FnOnce(&Bytes) -> Cid,
    ) -> Result<Cid, StoreError> {
        if self.supplied.is_some() {
            return Err(Op::Put.unsupported());
        }
        let mut scratch = self.scratch.lock().unwrap();
        if charge(
            &mut scratch.usage.intermediate_writes,
            1,
            self.limits.max_intermediate_writes,
        )
        .and_then(|()| {
            charge(
                &mut scratch.usage.intermediate_bytes,
                bytes.len() as u64,
                self.limits.max_intermediate_bytes,
            )
        })
        .is_err()
        {
            scratch.exhausted = true;
            return Err(budget_error());
        }
        let key = key(&bytes);
        scratch.blocks.insert(digest_key(&key), bytes);
        Ok(key)
    }

    fn encode_value(&self, value: &Value) -> Result<Vec<u8>, covalence_lib_dasl::Error> {
        let mut scratch = self.scratch.lock().unwrap();
        if charge(
            &mut scratch.usage.intermediate_writes,
            1,
            self.limits.max_intermediate_writes,
        )
        .is_err()
        {
            scratch.exhausted = true;
            return Err(io::Error::other("detached plan write budget exceeded").into());
        }
        let remaining = self.limits.max_intermediate_bytes - scratch.usage.intermediate_bytes;
        let mut writer = BoundedEncoding {
            remaining,
            bytes: Vec::new(),
            exhausted: false,
        };
        if let Err(error) = value.encode_to(&mut writer) {
            scratch.exhausted |= writer.exhausted;
            return Err(error);
        }
        scratch.usage.intermediate_bytes += writer.bytes.len() as u64;
        scratch.pending_encodings += 1;
        Ok(writer.bytes)
    }

    fn store_value(&self, value: &Value) -> Result<Cid<Bdasl>, PlanError> {
        Ok(store_with(self, value, &|value| self.encode_value(value))?)
    }
}

struct BoundedEncoding {
    remaining: u64,
    bytes: Vec<u8>,
    exhausted: bool,
}

impl Write for BoundedEncoding {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(remaining) = self.remaining.checked_sub(bytes.len() as u64) else {
            self.exhausted = true;
            return Err(io::Error::other("detached encoding exceeds byte budget"));
        };
        let needed = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("detached encoding length overflow"))?;
        if needed > self.bytes.capacity() {
            let maximum = needed.saturating_add(usize::try_from(remaining).unwrap_or(usize::MAX));
            let capacity = needed.max(self.bytes.capacity().saturating_mul(2).min(maximum));
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.remaining = remaining;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type LocatedBlock = (u64, Option<Bytes>);

fn worker_closed() -> StoreError {
    StoreError::Io {
        source: io::Error::other("detached plan read bridge closed"),
    }
}

impl Get for Overlay {
    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, StoreError> {
        Ok(self.locate(key)?.map(|(size, _)| size))
    }

    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        let Some((size, local)) = self.locate(key)? else {
            return Ok(None);
        };
        self.charge_bytes(size)?;
        let encoded = key.to_bytes();
        let bytes = match local {
            Some(bytes) => bytes,
            None => {
                let bytes = self.request(|reply| ReadRequest::Block(*key, reply))?;
                let Some(bytes) = bytes else { return Ok(None) };
                if bytes.len() as u64 != size {
                    return Err(StoreError::Io {
                        source: io::Error::other("block size changed during detached read"),
                    });
                }
                self.retained.lock().unwrap().insert(encoded.clone());
                bytes
            }
        };
        self.seen.lock().unwrap().insert(encoded);
        Ok(Some(bytes))
    }
}

impl AsyncGet for Overlay {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Overlay {
    fn put(&self, bytes: Bytes) -> Result<Cid, StoreError> {
        if self.supplied.is_some() {
            return Err(Op::Put.unsupported());
        }
        // All generated blocks pass through encode_value before hashing and storage.
        let mut scratch = self.scratch.lock().unwrap();
        scratch.pending_encodings =
            scratch
                .pending_encodings
                .checked_sub(1)
                .ok_or_else(|| StoreError::Io {
                    source: io::Error::other("unbudgeted detached block"),
                })?;
        let key = Cid::from(Blake3::of(&bytes));
        scratch.blocks.insert(key, bytes);
        Ok(key)
    }
}

impl AsyncPut for Overlay {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Overlay {}

// ObjectIndex stores an owned CAS. Keep the borrowed backing on the calling
// thread and give the temporary index a channel-backed CAS for this operation.
fn with_overlay<T: Send>(
    base: &dyn PlanSource,
    scratch: &Arc<Mutex<Scratch>>,
    limits: PlanLimits,
    supplied: Option<BTreeMap<Vec<u8>, Bytes>>,
    prefer_base: bool,
    run: impl FnOnce(Arc<Overlay>) -> Result<T, PlanError> + Send,
) -> Result<T, PlanError> {
    if scratch
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .failed
    {
        return Err(PlanError::InvalidPlan);
    }
    let (requests, reads) = mpsc::channel::<ReadRequest>();
    let overlay = Arc::new(Overlay {
        scratch: scratch.clone(),
        limits,
        requests,
        seen: Mutex::default(),
        supplied,
        prefer_base,
        base_only: AtomicBool::new(false),
        retained: Mutex::default(),
    });
    let result = std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .spawn_scoped(scope, move || run(overlay))
            .map_err(|source| PlanError::Worker { source })?;
        for request in reads {
            match request {
                ReadRequest::Size(key, reply) => {
                    let _ = reply.send(base.block_size(&key));
                }
                ReadRequest::Block(key, reply) => {
                    let _ = reply.send(base.get_unchecked(&key));
                }
            }
        }
        worker.join().map_err(|_| PlanError::Worker {
            source: io::Error::other("detached plan worker panicked"),
        })?
    });
    let mut scratch = scratch
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let result = if scratch.exhausted {
        Err(PlanError::Budget)
    } else {
        result
    };
    if result.is_err() {
        scratch.failed = true;
        scratch.blocks.clear();
    }
    result
}

fn check_header(
    commit: &Commit,
    base: Option<Cid<Bdasl>>,
    state: Cid<Bdasl>,
) -> Result<(), PlanError> {
    if commit.state != state
        || base.is_some() && commit.parents.first().copied() != base
        || commit.parents.iter().collect::<BTreeSet<_>>().len() != commit.parents.len()
    {
        return Err(PlanError::InvalidPlan);
    }
    Ok(())
}

fn admit(overlay: &Arc<Overlay>, head: Cid<Bdasl>) -> Result<(), PlanError> {
    let limits = overlay.limits;
    ObjectIndex::admit_history_with(
        overlay.clone(),
        head,
        Limits {
            blocks: limits.max_reads,
            bytes: limits.max_read_bytes,
            rows: limits.max_index_work,
        },
        || overlay.index_work(1).map_err(|_| Error::AdmissionBudget),
    )
    .map_err(|err| match err {
        Error::AdmissionBudget => PlanError::Budget,
        other => other.into(),
    })?;
    Ok(())
}

fn admit_base(overlay: &Arc<Overlay>, head: Option<Cid<Bdasl>>) -> Result<(), PlanError> {
    if let Some(head) = head {
        overlay.base_only.store(true, Ordering::Relaxed);
        admit(overlay, head)?;
        overlay.base_only.store(false, Ordering::Relaxed);
    }
    Ok(())
}

/// Prepares a commit against borrowed backing without publishing any blocks.
pub struct DetachedPlanBuilder<'a> {
    base: &'a dyn PlanSource,
    scratch: Arc<Mutex<Scratch>>,
    limits: PlanLimits,
    base_commit: Option<Cid<Bdasl>>,
    expected_generation: u64,
    state: Cid<Bdasl>,
}

impl<'a> DetachedPlanBuilder<'a> {
    /// Open the observed commit or create a generation-zero empty index.
    ///
    /// Backing reads run on the calling thread. Supply a stable view of the
    /// base with a metadata-only size lookup, such as a local transaction adapter.
    pub fn new(
        base: &'a dyn PlanSource,
        base_commit: Option<Cid<Bdasl>>,
        expected_generation: u64,
        limits: PlanLimits,
    ) -> Result<Self, PlanError> {
        if base_commit.is_none() != (expected_generation == 0) {
            return Err(PlanError::InvalidPlan);
        }
        let scratch = Arc::new(Mutex::new(Scratch::default()));
        let state = with_overlay(base, &scratch, limits, None, false, |overlay| {
            overlay.index_work(1)?;
            Ok(match base_commit {
                Some(cid) => {
                    let commit = Commit::open(&*overlay, cid)?;
                    ObjectIndex::open(overlay, commit.state)?.root()
                }
                None => {
                    ObjectIndex::empty_with(overlay.clone(), &|value| overlay.encode_value(value))?
                        .root()
                }
            })
        })?;
        Ok(Self {
            base,
            scratch,
            limits,
            base_commit,
            expected_generation,
            state,
        })
    }

    /// Stage a verified block for use by a binding or a native link.
    ///
    /// Unreachable blocks are discarded at finalization.
    pub fn stage(&mut self, block: StagedBlock) -> Result<Cid<Bdasl>, PlanError> {
        with_overlay(
            self.base,
            &self.scratch,
            self.limits,
            None,
            false,
            |overlay| {
                overlay
                    .stage_bytes(block.bytes().clone(), |_| block.cid().into())
                    .map_err(Error::from)?;
                Ok(block.cid())
            },
        )
    }

    /// Bind an object to a canonical DRISL value.
    pub fn put(&mut self, object: ObjectId, value: &Value) -> Result<(), PlanError> {
        self.edit(1, |index, overlay| {
            let cid = overlay.store_value(value)?;
            Ok((
                index.bind_content_with(object, cid, &|value| overlay.encode_value(value))?,
                (),
            ))
        })
    }

    /// Bind an object to a raw or DRISL block in scratch or backing.
    pub fn bind(&mut self, object: ObjectId, cid: Cid<Bdasl>) -> Result<(), PlanError> {
        self.edit(1, |index, overlay| {
            Ok((
                index.bind_content_with(object, cid, &|value| overlay.encode_value(value))?,
                (),
            ))
        })
    }

    /// Find or allocate a domain-local number for a bound object.
    pub fn attach(&mut self, domain: DomainId, object: ObjectId) -> Result<NonZeroU64, PlanError> {
        let scratch = self.scratch.clone();
        let limit = self.limits.max_index_work;
        self.edit(0, |index, overlay| {
            index.attach_with(domain, object, &|value| overlay.encode_value(value), || {
                charge(&mut scratch.lock().unwrap().usage.index_work, 3, limit)
            })
        })
    }

    fn edit<T: Send>(
        &mut self,
        units: u64,
        apply: impl FnOnce(ObjectIndex, &Overlay) -> Result<(ObjectIndex, T), PlanError> + Send,
    ) -> Result<T, PlanError> {
        let state = self.state;
        let limits = self.limits;
        let (state, result) =
            with_overlay(self.base, &self.scratch, limits, None, false, |overlay| {
                overlay.index_work(1 + units)?;
                let (index, result) = apply(ObjectIndex::open(overlay.clone(), state)?, &overlay)?;
                Ok((index.root(), result))
            })?;
        self.state = state;
        Ok(result)
    }

    /// Finalize and admit the new commit, preserving the base as first parent.
    pub fn finish(
        self,
        extra_parents: Vec<Cid<Bdasl>>,
        metadata: Value,
    ) -> Result<DetachedPlan, PlanError> {
        let Self {
            base,
            scratch,
            limits,
            base_commit,
            expected_generation,
            state,
        } = self;
        with_overlay(base, &scratch, limits, None, true, |overlay| {
            let commit = Commit {
                state,
                parents: base_commit.into_iter().chain(extra_parents).collect(),
                metadata,
            };
            check_header(&commit, base_commit, state)?;
            admit_base(&overlay, base_commit)?;
            let new_commit = overlay.store_value(&commit.into_record()?)?;
            admit(&overlay, new_commit)?;
            let mut writes = Vec::new();
            let mut retained_dependencies = Vec::new();
            let mut scratch = overlay.scratch.lock().unwrap();
            let retained = overlay.retained.lock().unwrap();
            for key in &*overlay.seen.lock().unwrap() {
                let cid = Cid::<Bdasl>::from_bytes(key).map_err(|_| PlanError::InvalidPlan)?;
                if retained.contains(key) {
                    retained_dependencies.push(cid);
                } else {
                    let bytes = scratch
                        .blocks
                        .get(&digest_key(&cid.into()))
                        .cloned()
                        .ok_or(PlanError::InvalidPlan)?;
                    charge(&mut scratch.usage.writes, 1, limits.max_writes)?;
                    charge(
                        &mut scratch.usage.write_bytes,
                        bytes.len() as u64,
                        limits.max_write_bytes,
                    )?;
                    writes.push(StagedBlock::new(cid, bytes)?);
                }
            }
            if base_commit.is_some_and(|cid| !retained.contains(&cid.to_bytes())) {
                return Err(PlanError::InvalidPlan);
            }
            Ok(DetachedPlan {
                base_commit,
                expected_generation,
                new_commit,
                new_state: state,
                writes,
                retained_dependencies,
                usage: scratch.usage,
            })
        })
    }
}

impl DetachedPlan {
    /// Recheck a plan against the caller's current transactional observation.
    ///
    /// Keep the same transaction open through installation and head advancement.
    pub fn validate(
        &self,
        base: &dyn PlanSource,
        current_commit: Option<Cid<Bdasl>>,
        current_generation: u64,
        limits: &PlanLimits,
    ) -> Result<(), PlanError> {
        if current_commit != self.base_commit {
            return Err(PlanError::StaleBase);
        }
        if current_generation != self.expected_generation {
            return Err(PlanError::StaleGeneration);
        }
        if current_commit.is_none() != (current_generation == 0) {
            return Err(PlanError::InvalidPlan);
        }
        let mut usage = self.usage;
        usage.writes = 0;
        usage.write_bytes = 0;
        if usage.reads > limits.max_reads
            || usage.read_bytes > limits.max_read_bytes
            || usage.intermediate_writes > limits.max_intermediate_writes
            || usage.intermediate_bytes > limits.max_intermediate_bytes
            || usage.index_work > limits.max_index_work
        {
            return Err(PlanError::Budget);
        }
        let mut supplied = BTreeMap::new();
        let mut last = None;
        for block in &self.writes {
            charge(&mut usage.writes, 1, limits.max_writes)?;
            charge(
                &mut usage.write_bytes,
                block.bytes().len() as u64,
                limits.max_write_bytes,
            )?;
            let key = block.cid().to_bytes();
            if Some(block.cid()) == self.base_commit
                || last.as_ref().is_some_and(|previous| previous >= &key)
            {
                return Err(PlanError::InvalidPlan);
            }
            StagedBlock::new(block.cid(), block.bytes().clone())?;
            last = Some(key.clone());
            supplied.insert(key, block.bytes().clone());
        }
        if (usage.writes, usage.write_bytes) != (self.usage.writes, self.usage.write_bytes)
            || self.retained_dependencies.len() as u64 > limits.max_reads
        {
            return Err(PlanError::InvalidPlan);
        }
        with_overlay(
            base,
            &Arc::default(),
            *limits,
            Some(supplied),
            false,
            |overlay| {
                admit_base(&overlay, self.base_commit)?;
                let commit = Commit::open(&*overlay, self.new_commit)?;
                check_header(&commit, self.base_commit, self.new_state)?;
                admit(&overlay, self.new_commit)?;
                // Admission visits every strong link through get_fact. Equality
                // with the base portion of that walk checks both coverage and
                // that each declared dependency was read from backing.
                let seen = overlay.seen.lock().unwrap();
                let supplied = overlay.supplied.as_ref().unwrap();
                let retained = overlay.retained.lock().unwrap();
                if !supplied
                    .keys()
                    .all(|key| seen.contains(key) && !retained.contains(key))
                    || !seen
                        .iter()
                        .filter(|key| !supplied.contains_key(*key))
                        .eq(self
                            .retained_dependencies
                            .iter()
                            .map(Cid::to_bytes)
                            .collect::<Vec<_>>()
                            .iter())
                {
                    return Err(PlanError::InvalidPlan);
                }
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_memory::MemoryCas;

    impl PlanSource for MemoryCas {
        fn block_size(&self, cid: &Cid) -> Result<Option<u64>, StoreError> {
            Get::size_unchecked(self, cid)
        }
    }

    #[test]
    fn bounded_encoding_stops_before_copying_a_large_payload() {
        let mut encoding = BoundedEncoding {
            remaining: 8,
            bytes: Vec::new(),
            exhausted: false,
        };
        assert!(
            Value::Bytes(Bytes::from(vec![42; 4096]))
                .encode_to(&mut encoding)
                .is_err()
        );
        assert!(encoding.exhausted);
        assert_eq!(encoding.bytes.len(), 3);
    }

    #[test]
    fn map_node_encoding_exhausts_budget_before_put() {
        let cas = MemoryCas::default();
        let limits = PlanLimits {
            max_reads: 100,
            max_read_bytes: 100_000,
            max_writes: 100,
            max_write_bytes: 100_000,
            max_intermediate_writes: 100,
            max_intermediate_bytes: 1,
            max_index_work: 100,
        };
        let result = with_overlay(&cas, &Arc::default(), limits, None, false, |overlay| {
            let result =
                Map::build_with_encoder(overlay.clone(), [], &|value| overlay.encode_value(value));
            let scratch = overlay.scratch.lock().unwrap();
            assert!(scratch.blocks.is_empty());
            assert_eq!(scratch.pending_encodings, 0);
            assert!(scratch.exhausted);
            result
                .map(|_| ())
                .map_err(|error| Error::from(error).into())
        });
        assert!(matches!(result, Err(PlanError::Budget)));
    }

    #[test]
    fn worker_failure_is_returned_as_a_plan_error() {
        let limits = PlanLimits {
            max_reads: 0,
            max_read_bytes: 0,
            max_writes: 0,
            max_write_bytes: 0,
            max_intermediate_writes: 0,
            max_intermediate_bytes: 0,
            max_index_work: 0,
        };
        let base = MemoryCas::default();
        let scratch = Arc::default();
        let result: Result<(), _> = with_overlay(&base, &scratch, limits, None, false, |overlay| {
            let _guard = overlay.scratch.lock().unwrap();
            panic!("injected worker panic");
        });
        assert!(matches!(result, Err(PlanError::Worker { .. })));
        assert!(matches!(
            with_overlay(&base, &scratch, limits, None, false, |_| Ok(())),
            Err(PlanError::InvalidPlan)
        ));
    }

    #[test]
    fn validate_rechecks_staged_bytes_even_if_the_manifest_was_altered() {
        let cas = MemoryCas::default();
        let limits = PlanLimits {
            max_reads: 1_000,
            max_read_bytes: 100_000,
            max_writes: 100,
            max_write_bytes: 100_000,
            max_intermediate_writes: 100,
            max_intermediate_bytes: 100_000,
            max_index_work: 100,
        };
        let mut plan = DetachedPlanBuilder::new(&cas, None, 0, limits)
            .unwrap()
            .finish(vec![], Value::Null)
            .unwrap();
        let bad = &mut plan.writes[0];
        let mut bytes = bad.bytes.to_vec();
        bytes[0] ^= 1;
        bad.bytes = bytes.into();
        let expected = bad.cid;
        assert!(matches!(
            plan.validate(&cas, None, 0, &limits),
            Err(PlanError::InvalidBlock { cid }) if cid == expected
        ));
        assert!(cas.is_empty());
    }
}
