//! Witness-carrying proof actions: a recording, integrity-checking store
//! adapter, the five action outcomes, prover dependency records and CARv2
//! witness archives that replay offline.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::sync::{Arc, Mutex, PoisonError};

use covalence_cas_car::{CarLimits, CarV2WriteOptions, export_blocks, import_car};
use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, map, ready};
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::canonical::formula_term;
use crate::checker::{Declarations, Halt, Kernel};
use crate::corpus::event_key;
use crate::world::load_event;
use crate::{
    CheckerEpoch, CorpusManifest, Declaration, DeclarationKind, Error, EventKind, Id, SyntaxArena,
    WorldCheckpoint, invalid, link, load, put,
};

const DEPENDENCIES: &str = "vc.cov.prover.dependencies.v1";

#[derive(Default)]
struct Log {
    read: BTreeSet<Id>,
    missing: Vec<Id>,
    corrupt: Vec<Id>,
}

/// A store adapter that checks and records every block read through it.
///
/// Each read is hashed against the requested CID. The recorder keeps the set
/// of blocks read intact, and the missing and corrupt blocks in the order it
/// met them. Writes pass through unrecorded. A corrupt block is passed on
/// unchanged, so checked reads above the recorder fail too.
///
/// ```
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::{Cas, GetExt};
/// use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
/// use covalence_proof_milawa::Recorder;
/// let store = MemoryCas::default().into_dyn();
/// let present = store.put("hello".into())?;
/// let absent = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"absent");
/// let recorder = Recorder::new(store);
/// assert!(recorder.get_fact(&present)?.is_some());
/// assert!(recorder.get_fact(&absent.into())?.is_none());
/// assert_eq!(recorder.missing(), [absent]);
/// assert_eq!(recorder.read().len(), 1);
/// # Ok::<(), covalence_cas_trait::Error>(())
/// ```
pub struct Recorder {
    inner: Arc<dyn Cas>,
    log: Mutex<Log>,
}

impl Recorder {
    /// Wrap `inner`.
    pub fn new(inner: Arc<dyn Cas>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            log: Mutex::new(Log::default()),
        })
    }

    fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The intact blocks read, in binary CID order.
    pub fn read(&self) -> Vec<Id> {
        self.log().read.iter().copied().collect()
    }

    /// The absent blocks requested, in request order.
    pub fn missing(&self) -> Vec<Id> {
        self.log().missing.clone()
    }

    /// The blocks whose bytes or encoding failed their checks, in order.
    pub fn corrupt(&self) -> Vec<Id> {
        self.log().corrupt.clone()
    }

    /// Record that a block read intact failed its schema.
    pub(crate) fn mark_corrupt(&self, cid: Id) {
        let mut log = self.log();
        log.read.remove(&cid);
        if !log.corrupt.contains(&cid) {
            log.corrupt.push(cid);
        }
    }
}

fn intact(key: Id, bytes: &[u8]) -> bool {
    let format = key.format();
    match (
        Codec::from_code(format.codec),
        HashFn::from_code(format.hash),
    ) {
        (Some(codec), Some(hash)) => Cid::<Bdasl>::of(codec, hash, bytes) == key,
        _ => false,
    }
}

impl Get for Recorder {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        let found = self.inner.get_unchecked(key)?;
        let Ok(cid) = Id::try_from(*key) else {
            return Ok(found);
        };
        let mut log = self.log();
        match &found {
            None => {
                if !log.missing.contains(&cid) {
                    log.missing.push(cid);
                }
            }
            Some(bytes) if intact(cid, bytes) => {
                log.read.insert(cid);
            }
            Some(_) => {
                if !log.corrupt.contains(&cid) {
                    log.corrupt.push(cid);
                }
            }
        }
        Ok(found)
    }
}

impl AsyncGet for Recorder {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Recorder {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for Recorder {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Recorder {}

/// One object resolution in a dependencies record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The object's 32-byte ID.
    pub object: [u8; 32],
    /// The DRISL record resolved for it.
    pub record: Id,
    /// The raw text that record names.
    pub text: Id,
}

/// What a proof action read: the prover's `vc.cov.prover.dependencies.v1`.
///
/// `commit` is the corpus record and `state` the world checkpoint. Milawa
/// actions read no raw text, so `resolved` and `sources` are empty for
/// them; every block read, records and Prolly nodes alike, is in `blocks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyManifest {
    /// The commit pinning the world.
    pub commit: Id,
    /// The pinned state.
    pub state: Id,
    /// Objects resolved, in resolution order.
    pub resolved: Vec<Resolution>,
    /// Raw texts in consumption order.
    pub sources: Vec<Id>,
    /// Every block read, in binary CID order, without repeats.
    pub blocks: Vec<Id>,
}

impl DependencyManifest {
    fn value(&self) -> Result<Value, Error> {
        let drisl = |cid: Id| cid.format() == Format::DRISL_BLAKE3;
        let raw = |cid: Id| cid.format() == Format::BLAKE3;
        if !drisl(self.commit)
            || !drisl(self.state)
            || self
                .resolved
                .iter()
                .any(|r| !drisl(r.record) || !raw(r.text))
            || !self.sources.iter().copied().all(raw)
            || self.blocks.windows(2).any(|p| p[0] >= p[1])
        {
            return Err(invalid("invalid dependency manifest"));
        }
        let links = |ids: &[Id]| Value::List(ids.iter().copied().map(Value::Link).collect());
        Ok(map([
            ("$type", Value::String(DEPENDENCIES.into())),
            ("commit", Value::Link(self.commit)),
            ("state", Value::Link(self.state)),
            (
                "resolved",
                Value::List(
                    self.resolved
                        .iter()
                        .map(|r| {
                            map([
                                ("object", Value::Bytes(r.object.to_vec().into())),
                                ("record", Value::Link(r.record)),
                                ("text", Value::Link(r.text)),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("sources", links(&self.sources)),
            ("blocks", links(&self.blocks)),
        ]))
    }

    /// Store the record.
    ///
    /// Fails with [`Error::Invalid`] unless `commit`, `state` and records are
    /// DRISL links, texts are raw links and `blocks` strictly increase.
    pub fn store(&self, cas: &dyn Cas) -> Result<Id, Error> {
        put(cas, &self.value()?)
    }

    /// The record's CID, computed without storing it.
    pub fn cid(&self) -> Result<Id, Error> {
        Ok(self.value()?.cid()?)
    }
}

/// A proof action against a pinned world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofAction {
    /// Check the proof of a `VERIFY` event of the world's own level.
    ///
    /// The proof may cite only theorems bound the same in the previous world
    /// and this one, so proofs within a level cannot cite each other in a
    /// cycle.
    Verify {
        /// The event record.
        event: Id,
    },
    /// Check the switch that opens the next world, with this world's checker.
    ///
    /// - The next world must be the one the corpus derives for the next level.
    /// - Every `VERIFY` of this world's level must check, as by `Verify`.
    /// - The switch must name a new builder, and its certificate must prove
    ///   the fidelity obligation; it may cite every theorem of this world.
    Promote {
        /// The next level's world checkpoint.
        next: Id,
    },
}

impl ProofAction {
    /// The block the action is about.
    pub fn target(&self) -> Id {
        match *self {
            ProofAction::Verify { event } => event,
            ProofAction::Promote { next } => next,
        }
    }

    /// The action as a DASL value: `{kind: "verify" | "promote", target}`.
    pub fn value(&self) -> Value {
        let kind = match self {
            ProofAction::Verify { .. } => "verify",
            ProofAction::Promote { .. } => "promote",
        };
        map([
            ("kind", Value::String(kind.into())),
            ("target", Value::Link(self.target())),
        ])
    }
}

/// How a proof action ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofActionOutcome {
    /// The checker accepted; the theorem is the canonical declaration of the
    /// proved formula.
    Accepted {
        /// The `vc.cov.milawa.decl.v1` CID of the proved formula.
        theorem_cid: Id,
        /// Everything the action read.
        dependencies: DependencyManifest,
    },
    /// Every input was intact, and the checker rejected the proof.
    Rejected {
        /// Where the proof fails.
        reason: String,
        /// Everything the action read.
        dependencies: DependencyManifest,
    },
    /// Some blocks were absent; nothing was decided.
    Missing {
        /// The absent blocks, in request order.
        blocks: Vec<Id>,
    },
    /// Some blocks did not hash to their CIDs or failed their schema;
    /// nothing was decided.
    Corrupt {
        /// The failing blocks, in order.
        blocks: Vec<Id>,
    },
    /// The checker ran out of gas; nothing was decided.
    GasExhausted {
        /// The epoch's budget.
        limit: u64,
        /// The gas used when it stopped, more than `limit`.
        used: u64,
    },
}

/// A proof action's outcome and the gas it used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofActionResult {
    /// How the action ended.
    pub outcome: ProofActionOutcome,
    /// The gas used.
    pub gas_used: u64,
}

/// Which theorems a kernel run may cite.
enum Citeable {
    /// None: level 1 theorems cite nothing.
    Nothing,
    /// Those of earlier levels: bound the same in the previous world (this
    /// map) and in this one.
    Earlier(Map),
    /// Every theorem of this world.
    All,
}

struct WorldView {
    recorder: Arc<Recorder>,
    all: Map,
    citeable: Citeable,
}

impl Declarations for WorldView {
    fn lookup(&mut self, name: &str, citeable: bool) -> Result<Option<Declaration>, Error> {
        let key = name.as_bytes();
        let value = match (citeable, &self.citeable) {
            (false, _) | (true, Citeable::All) => self.all.get(key)?,
            (true, Citeable::Nothing) => None,
            (true, Citeable::Earlier(previous)) => {
                let earlier = previous.get(key)?;
                if earlier.is_some() && earlier == self.all.get(key)? {
                    earlier
                } else {
                    None
                }
            }
        };
        let Some(value) = value else {
            return Ok(None);
        };
        checked(&self.recorder, link(value)?, Declaration::from_value).map(Some)
    }
}

/// The gas the kernel runs of one action share.
struct Meter {
    epoch: CheckerEpoch,
    used: u64,
}

impl Meter {
    /// Run `check` in a fresh kernel over `world` with the gas left.
    fn run<T>(
        &mut self,
        recorder: &Arc<Recorder>,
        world: &WorldCheckpoint,
        citeable: Citeable,
        check: impl FnOnce(&mut Kernel<'_>) -> Result<T, Halt>,
    ) -> Result<T, Halt> {
        let mut view = WorldView {
            recorder: recorder.clone(),
            all: Map::open(recorder.clone(), world.declarations),
            citeable,
        };
        let budget = CheckerEpoch {
            gas: self.epoch.gas - self.used,
            ..self.epoch.clone()
        };
        let mut kernel = Kernel::new(budget, &mut view);
        let result = check(&mut kernel);
        self.used += kernel.used();
        match result {
            Err(Halt::Gas { .. }) => Err(Halt::Gas { used: self.used }),
            other => other,
        }
    }
}

/// Read and decode a DRISL record, marking it corrupt if its schema fails.
fn checked<T>(
    recorder: &Arc<Recorder>,
    cid: Id,
    decode: impl FnOnce(Value) -> Result<T, Error>,
) -> Result<T, Error> {
    let value = load(recorder.as_ref(), cid)?;
    decode(value).map_err(|error| match error {
        Error::Invalid { .. } | Error::Codec { .. } => {
            recorder.mark_corrupt(cid);
            Error::Corrupt { cid }
        }
        other => other,
    })
}

fn rejected<T>(reason: &str) -> Result<T, Halt> {
    Err(Halt::Reject(reason.into()))
}

/// Run a proof action with the checker epoch `world` pins, reading only
/// through a [`Recorder`] over `cas`.
///
/// The outcome is, in this order of precedence:
///
/// - [`ProofActionOutcome::Corrupt`] if any block read failed its hash or
///   schema;
/// - [`ProofActionOutcome::Missing`] if any block was absent;
/// - [`ProofActionOutcome::GasExhausted`] if the epoch's gas ran out;
/// - [`ProofActionOutcome::Accepted`] or [`ProofActionOutcome::Rejected`].
///
/// Store failures other than these are errors.
pub fn run_proof_action(
    cas: Arc<dyn Cas>,
    world: Id,
    action: &ProofAction,
) -> Result<ProofActionResult, Error> {
    let recorder = Recorder::new(cas);
    let mut limit = 0;
    let mut used = 0;
    let mut commit = None;
    let decision = execute(&recorder, world, action, &mut limit, &mut used, &mut commit);
    let corrupt = recorder.corrupt();
    let missing = recorder.missing();
    let outcome = if !corrupt.is_empty() {
        ProofActionOutcome::Corrupt { blocks: corrupt }
    } else if !missing.is_empty() {
        ProofActionOutcome::Missing { blocks: missing }
    } else {
        let dependencies = |commit: Option<Id>| DependencyManifest {
            commit: commit.unwrap_or(world),
            state: world,
            resolved: Vec::new(),
            sources: Vec::new(),
            blocks: recorder.read(),
        };
        match decision {
            Ok(theorem_cid) => ProofActionOutcome::Accepted {
                theorem_cid,
                dependencies: dependencies(commit),
            },
            Err(Halt::Reject(reason)) => ProofActionOutcome::Rejected {
                reason,
                dependencies: dependencies(commit),
            },
            Err(Halt::Gas { used }) => ProofActionOutcome::GasExhausted { limit, used },
            Err(Halt::Fail(Error::Missing { cid })) => {
                ProofActionOutcome::Missing { blocks: vec![cid] }
            }
            Err(Halt::Fail(Error::Corrupt { cid })) => {
                ProofActionOutcome::Corrupt { blocks: vec![cid] }
            }
            Err(Halt::Fail(error)) => return Err(error),
        }
    };
    Ok(ProofActionResult {
        outcome,
        gas_used: used,
    })
}

fn execute(
    recorder: &Arc<Recorder>,
    world_cid: Id,
    action: &ProofAction,
    limit: &mut u64,
    used: &mut u64,
    commit: &mut Option<Id>,
) -> Result<Id, Halt> {
    let world = checked(recorder, world_cid, WorldCheckpoint::from_value)?;
    *commit = Some(world.corpus);
    let epoch = checked(recorder, world.checker_cid, CheckerEpoch::from_value)?;
    *limit = epoch.gas;
    if epoch.level != world.level {
        return rejected("the world's checker is for another level");
    }
    let mut meter = Meter { epoch, used: 0 };
    let result = match *action {
        ProofAction::Verify { event } => verify(recorder, &world, event, &mut meter),
        ProofAction::Promote { next } => promote(recorder, world_cid, &world, next, &mut meter),
    };
    *used = meter.used;
    result
}

fn event_of(recorder: &Arc<Recorder>, cid: Id) -> Result<crate::Event, Error> {
    load_event(recorder.as_ref(), cid).map_err(|error| match error {
        Error::Invalid { .. } | Error::Codec { .. } => {
            recorder.mark_corrupt(cid);
            Error::Corrupt { cid }
        }
        other => other,
    })
}

fn verify(
    recorder: &Arc<Recorder>,
    world: &WorldCheckpoint,
    event_cid: Id,
    meter: &mut Meter,
) -> Result<Id, Halt> {
    let events = Map::open(recorder.clone(), world.events);
    let key = event_key(world.level.into(), event_cid, 0);
    if events.get(&key).map_err(Error::from)? != Some(Value::Link(event_cid)) {
        return rejected("the event is not in this world's level");
    }
    let event = event_of(recorder, event_cid)?;
    if *event.kind() != EventKind::Verify {
        return rejected("only VERIFY events carry a proof to check");
    }
    let [_, formula, proof, ..] = event.arguments()[..] else {
        return rejected("the theorem has no proof");
    };
    let citeable = match world.previous {
        Some(previous) => {
            let previous = checked(recorder, previous, WorldCheckpoint::from_value)?;
            Citeable::Earlier(Map::open(recorder.clone(), previous.declarations))
        }
        None => Citeable::Nothing,
    };
    meter.run(recorder, world, citeable, |kernel| {
        let formula = kernel.admit(event.arena(), formula)?;
        let proof = kernel.admit(event.arena(), proof)?;
        kernel.formula(formula, 0)?;
        if kernel.prove(proof, 0)? != formula {
            return rejected("the proof concludes another formula");
        }
        Ok(())
    })?;
    let decl = crate::declaration(&event)?.ok_or_else(|| invalid("a VERIFY declares"))?;
    Ok(decl.cid()?)
}

fn promote(
    recorder: &Arc<Recorder>,
    world_cid: Id,
    world: &WorldCheckpoint,
    next_cid: Id,
    meter: &mut Meter,
) -> Result<Id, Halt> {
    let next = checked(recorder, next_cid, WorldCheckpoint::from_value)?;
    if u32::from(next.level) != u32::from(world.level) + 1
        || next.previous != Some(world_cid)
        || next.corpus != world.corpus
    {
        return rejected("the next world is not this world's successor");
    }
    match crate::world::derives(recorder.clone(), world, &next) {
        Ok(true) => {}
        Ok(false) | Err(Error::Invalid { .. }) => {
            return rejected("the next world is not the corpus's next level");
        }
        Err(error) => return Err(Halt::Fail(error)),
    }
    let incoming = checked(recorder, next.checker_cid, CheckerEpoch::from_value)?;
    let switch_cid = next
        .promotion
        .ok_or_else(|| invalid("a successor has a switch"))?;
    let switch = event_of(recorder, switch_cid)?;
    let Some((builder, certificate)) = switch.switch() else {
        return rejected("the promotion is not a SWITCH");
    };
    let outgoing = meter.epoch.builder.clone();
    if switch.epoch_target() != Some(next.level.into()) {
        return rejected("only a numeric SWITCH to the next level carries a certificate");
    }
    if builder != incoming.builder || incoming.level != next.level {
        return rejected("the switch names another checker than the next world's");
    }
    if builder == outgoing {
        return rejected("the switch must name a new builder");
    }
    let arena = switch.arena();
    let [certificate] = certificate else {
        return rejected("the switch carries one certificate");
    };
    let parts = arena.list(*certificate).unwrap_or_default();
    let [tag, from, to, appeal] = parts[..] else {
        return rejected("a certificate is (CERTIFY-CHECKER outgoing incoming proof)");
    };
    if arena.symbol(tag) != Some("CERTIFY-CHECKER")
        || arena.symbol(from) != Some(outgoing.as_str())
        || arena.symbol(to) != Some(builder)
    {
        return rejected("the certificate is for another transition");
    }

    // Close the level: every theorem of it must check before any is cited.
    let corpus = match CorpusManifest::load(recorder.as_ref(), world.corpus) {
        Ok(corpus) => corpus,
        Err(Error::Invalid { .. }) => return rejected("the corpus does not hold this level"),
        Err(error) => return Err(Halt::Fail(error)),
    };
    let events: BTreeSet<Id> = corpus
        .level_events(recorder.as_ref(), world.level.into())?
        .into_iter()
        .collect();
    for cid in events {
        let event = event_of(recorder, cid)?;
        if *event.kind() == EventKind::Verify {
            verify(recorder, world, cid, meter).map_err(|halt| match halt {
                Halt::Reject(reason) => Halt::Reject(format!(
                    "theorem {}: {reason}",
                    event.name().unwrap_or_default()
                )),
                other => other,
            })?;
        }
    }

    // The fidelity obligation: the incoming builder agrees with the outgoing
    // one on every input.
    let obligation = {
        let mut text = SyntaxArena::default();
        let x = text.intern_sym("X")?;
        let inc = text.intern_sym(builder)?;
        let out = text.intern_sym(&outgoing)?;
        let left = text.intern_list(&[inc, x], None)?;
        let right = text.intern_list(&[out, x], None)?;
        let equal = text.intern_sym("PEQUAL*")?;
        let root = text.intern_list(&[equal, left, right], None)?;
        formula_term(&text, root)?
    };
    meter.run(recorder, world, Citeable::All, |kernel| {
        let appeal = kernel.admit(arena, appeal)?;
        let conclusion = kernel.prove(appeal, 0)?;
        if formula_term(kernel.heap(), conclusion)? != obligation {
            return rejected("the certificate proves another formula than the fidelity obligation");
        }
        Ok(())
    })?;
    Ok(Declaration {
        kind: DeclarationKind::Theorem,
        arity: 0,
        term: obligation,
    }
    .cid()?)
}

/// Write a CARv2 archive of exactly the blocks `dependencies` lists, with
/// `roots` as its roots, read from `cas`.
///
/// Fails if a block is absent or corrupt in `cas`, or the archive exceeds
/// `limits`.
pub fn export_witness_car(
    cas: &dyn Cas,
    roots: &[Id],
    dependencies: &DependencyManifest,
    limits: CarLimits,
) -> Result<Vec<u8>, Error> {
    let roots: Vec<Cid> = roots.iter().map(|&c| c.into()).collect();
    let blocks: Vec<Cid> = dependencies.blocks.iter().map(|&c| c.into()).collect();
    let options = CarV2WriteOptions {
        limits,
        ..CarV2WriteOptions::default()
    };
    Ok(export_blocks(cas, &roots, &blocks, &options)?)
}

/// The result of replaying a proof action from a witness archive alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replay {
    /// The replayed result.
    pub result: ProofActionResult,
    /// The blocks the archive held.
    pub blocks: usize,
}

impl Replay {
    /// Whether the replay reached exactly `original`: the same outcome, the
    /// same dependencies and the same gas.
    pub fn reproduces(&self, original: &ProofActionResult) -> bool {
        self.result == *original
    }
}

/// Load a witness archive into a fresh, empty memory store and run the
/// action there, with nothing else to read.
///
/// Fails if the archive is malformed, exceeds `limits`, or holds a block
/// that does not match its CID.
pub fn replay_from_witness_car(
    car: &[u8],
    world: Id,
    action: &ProofAction,
    limits: CarLimits,
) -> Result<Replay, Error> {
    let store = MemoryCas::default().into_dyn();
    let report = import_car(store.as_ref(), Cursor::new(car), &limits)?;
    let result = run_proof_action(store, world, action)?;
    Ok(Replay {
        result,
        blocks: report.block_count,
    })
}
