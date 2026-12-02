//! Certified promotion of Milawa checker epochs: the current epoch's checker
//! must accept the switch certificate of the next level before the checker
//! ref may move to it.

use std::sync::Arc;

use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use covalence_proof_milawa::{
    CheckerEpoch, ProofAction, ProofActionOutcome, Recorder, WorldCheckpoint, run_proof_action,
};

use crate::Error;
use crate::authority::{Authority, Head};
use crate::promote::Certified;
use crate::records::{Checker, Fields, SCHEMA, Upgrade, Verdict, get_value, put_value};

/// The checker code of a Milawa epoch manifest.
pub const MILAWA_KERNEL: &str = "covalence-proof-milawa/reflective/1";
/// The request format a Milawa epoch checks.
pub const MILAWA_ABI: &str = "vc.cov.milawa.request.v1";
/// The proof language of a Milawa epoch.
pub const MILAWA_SEMANTICS: &str = "milawa-reflective/1";

const CERTIFICATE: &str = "vc.cov.milawa.certificate.v1";

impl Checker {
    /// The manifest of a Milawa checker epoch.
    ///
    /// `theory` is the epoch's `vc.cov.milawa.checker.v1` record and `state`
    /// its world checkpoint, whose `checker` must be that record.
    pub fn milawa(epoch: Cid<Bdasl>, world: Cid<Bdasl>) -> Self {
        Self {
            code: MILAWA_KERNEL.into(),
            abi: MILAWA_ABI.into(),
            theory: epoch,
            semantics: MILAWA_SEMANTICS.into(),
            schema: SCHEMA.into(),
            state: Some(world),
        }
    }

    fn is_milawa(&self) -> bool {
        self.code == MILAWA_KERNEL
            && self.abi == MILAWA_ABI
            && self.semantics == MILAWA_SEMANTICS
            && self.schema == SCHEMA
            && self.state.is_some()
    }
}

/// Evidence for a Milawa epoch [`Upgrade`]: the `SWITCH` event that opens the
/// candidate's level and carries the fidelity proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpochCertificate {
    /// The [`Upgrade`] claim it is for.
    pub upgrade: Cid<Bdasl>,
    /// The `vc.cov.milawa.event.v1` switch event.
    pub switch: Cid<Bdasl>,
}

impl EpochCertificate {
    /// Store the `vc.cov.milawa.certificate.v1` record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put_value(
            cas,
            &map([
                ("$type", Value::String(CERTIFICATE.into())),
                ("upgrade", Value::Link(self.upgrade)),
                ("switch", Value::Link(self.switch)),
            ]),
        )
    }

    fn decode(value: Value) -> Result<Self, Error> {
        let mut f = Fields::open(value, CERTIFICATE, &["upgrade", "switch"])?;
        Ok(Self {
            upgrade: f.link("upgrade", Format::DRISL_BLAKE3)?,
            switch: f.link("switch", Format::DRISL_BLAKE3)?,
        })
    }
}

/// Why a Milawa epoch promotion was refused. The checker ref is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EpochRefusal {
    /// No checker ref of that name named the presented head; nothing was read.
    Stale {
        /// The checker ref's generation: 0 if absent or a data ref.
        current: u64,
    },
    /// Some blocks were unavailable; nothing was judged.
    Missing {
        /// The unavailable blocks.
        blocks: Vec<Cid<Bdasl>>,
    },
    /// Some blocks did not match their CIDs or schemas; nothing was judged.
    Corrupt {
        /// The failing blocks.
        blocks: Vec<Cid<Bdasl>>,
    },
    /// The certificate is for another upgrade, such as one from another
    /// checker.
    Unbound {
        /// The upgrade claim for the observed head and this candidate.
        expected: Cid<Bdasl>,
        /// The claim the certificate names.
        found: Cid<Bdasl>,
    },
    /// The edit is not an adjacent Milawa epoch step this crate can certify.
    Unsupported {
        /// Which rule the edit breaks.
        reason: &'static str,
    },
    /// The current epoch's checker rejected the certificate.
    Rejected {
        /// The checker's reason.
        reason: String,
        /// The stored `vc.cov.prover.verdict.v1`, with `result: "rejected"`.
        verdict: Cid<Bdasl>,
    },
    /// The current epoch's checker ran out of gas; nothing was judged.
    GasExhausted {
        /// The epoch's budget.
        limit: u64,
        /// The gas used when it stopped.
        used: u64,
    },
}

struct Reads {
    recorder: Arc<Recorder>,
    missing: Vec<Cid<Bdasl>>,
}

impl Reads {
    fn value<T>(
        &mut self,
        cid: Cid<Bdasl>,
        decode: impl FnOnce(Value) -> Result<T, Error>,
    ) -> Result<Option<T>, Result<EpochRefusal, Error>> {
        let corrupt = |cid| Ok(EpochRefusal::Corrupt { blocks: vec![cid] });
        match get_value(&*self.recorder, cid) {
            Ok(Some(value)) => decode(value).map(Some).map_err(|error| match error {
                Error::Invalid { .. } | Error::Codec { .. } => corrupt(cid),
                other => Err(other),
            }),
            Ok(None) => {
                self.missing.push(cid);
                Ok(None)
            }
            Err(Error::Corrupt { cid }) => Err(corrupt(cid)),
            Err(other) => Err(Err(other)),
        }
    }

    fn milawa<T>(
        &mut self,
        cid: Cid<Bdasl>,
        load: impl FnOnce(&dyn Cas, Cid<Bdasl>) -> Result<T, covalence_proof_milawa::Error>,
    ) -> Result<Option<T>, Result<EpochRefusal, Error>> {
        use covalence_proof_milawa::Error as MilawaError;
        match load(&*self.recorder, cid) {
            Ok(found) => Ok(Some(found)),
            Err(MilawaError::Missing { cid }) => {
                self.missing.push(cid);
                Ok(None)
            }
            Err(MilawaError::Corrupt { cid }) => {
                Err(Ok(EpochRefusal::Corrupt { blocks: vec![cid] }))
            }
            Err(MilawaError::Invalid { .. } | MilawaError::Codec { .. }) => {
                Err(Ok(EpochRefusal::Corrupt { blocks: vec![cid] }))
            }
            Err(other) => Err(Err(other.into())),
        }
    }
}

/// Check a proposed promotion of the Milawa checker named by `reference`,
/// observed at `head`, to `candidate`; publish nothing.
///
/// `certificate` is a `vc.cov.milawa.certificate.v1` record. The current
/// epoch `n` and its world come from `head`'s manifest; the candidate must be
/// epoch `n + 1`. Checks, in order, and answers the first failure:
///
/// 0. A checker ref named `reference` names exactly `head`:
///    [`EpochRefusal::Stale`]. Nothing is read.
/// 1. The manifests, certificate, epoch records and worlds are readable and
///    intact: [`EpochRefusal::Missing`], [`EpochRefusal::Corrupt`].
/// 2. The certificate's upgrade is `{before: head.target, after: candidate}`:
///    [`EpochRefusal::Unbound`].
/// 3. Both manifests are Milawa epochs whose `theory` is their world's
///    checker; the candidate is level `n + 1` for `1 <= n < 11`, its world
///    succeeds the current one, and the certificate pins the switch that
///    opens it: [`EpochRefusal::Unsupported`].
/// 4. The current epoch's checker, reading only through a recorder, checks
///    that the candidate world is the corpus's next level, re-checks every
///    theorem of the current level, and checks the switch's fidelity proof
///    against the current world. Undecided runs
///    answer [`EpochRefusal::Missing`], [`EpochRefusal::Corrupt`] or
///    [`EpochRefusal::GasExhausted`]. A decided run stores its dependencies
///    and a verdict; a rejection answers [`EpochRefusal::Rejected`].
///
/// Only an acceptance stores the promotion record `{upgrade, certificate,
/// verdict}` and answers the [`Certified`] edit. Code outside this crate can
/// neither build one nor move a checker ref without one:
///
/// ```compile_fail,E0451
/// # use covalence_app_prover::{Certified, Head};
/// # fn forge(head: Head) -> Certified {
/// Certified { reference: "milawa".into(), head, candidate: head.target,
///     upgrade: head.target, record: head.target }
/// # }
/// ```
///
/// ```compile_fail,E0624
/// # use covalence_app_prover::{Authority, Certified, Head};
/// # fn forge(authority: &Authority, head: Head) {
/// let t = head.target;
/// let _ = Certified::new("milawa".into(), head, t, t, t);
/// authority.advance("milawa", head, t, "promotion/forged", t, t);
/// # }
/// ```
pub fn certify_milawa_epoch(
    authority: &Authority,
    reference: &str,
    head: Head,
    candidate: Cid<Bdasl>,
    certificate: Cid<Bdasl>,
) -> Result<Result<Certified, EpochRefusal>, Error> {
    let actual = authority.checker(reference)?;
    if actual != Some(head) {
        return Ok(Err(EpochRefusal::Stale {
            current: actual.map_or(0, |h| h.generation),
        }));
    }
    let cas = authority.cas();
    match judge(&cas, reference, head, candidate, certificate) {
        Ok(certified) => Ok(Ok(certified)),
        Err(Ok(refusal)) => Ok(Err(refusal)),
        Err(Err(error)) => Err(error),
    }
}

type Judged<T> = Result<T, Result<EpochRefusal, Error>>;

fn refuse<T>(refusal: EpochRefusal) -> Judged<T> {
    Err(Ok(refusal))
}

fn fail<T>(error: impl Into<Error>) -> Judged<T> {
    Err(Err(error.into()))
}

fn judge(
    cas: &Arc<dyn Cas>,
    reference: &str,
    head: Head,
    candidate: Cid<Bdasl>,
    certificate: Cid<Bdasl>,
) -> Judged<Certified> {
    let mut reads = Reads {
        recorder: Recorder::new(cas.clone()),
        missing: Vec::new(),
    };
    let current = reads.value(head.target, Checker::decode)?;
    let next = reads.value(candidate, Checker::decode)?;
    let cert = reads.value(certificate, EpochCertificate::decode)?;
    if !reads.missing.is_empty() {
        return refuse(EpochRefusal::Missing {
            blocks: reads.missing,
        });
    }
    let (Some(current), Some(next), Some(cert)) = (current, next, cert) else {
        unreachable!("every read was present");
    };
    let upgrade = Upgrade {
        before: head.target,
        after: candidate,
    };
    let expected = upgrade.cid().or_else(fail)?;
    if cert.upgrade != expected {
        return refuse(EpochRefusal::Unbound {
            expected,
            found: cert.upgrade,
        });
    }
    let unsupported = |reason| refuse(EpochRefusal::Unsupported { reason });
    if !current.is_milawa() || !next.is_milawa() {
        return unsupported("both manifests must be Milawa epochs");
    }
    let (Some(world_cid), Some(next_world_cid)) = (current.state, next.state) else {
        unreachable!("Milawa manifests pin a world");
    };
    let epoch = reads.milawa(current.theory, CheckerEpoch::load)?;
    let next_epoch = reads.milawa(next.theory, CheckerEpoch::load)?;
    let world = reads.milawa(world_cid, WorldCheckpoint::load)?;
    let next_world = reads.milawa(next_world_cid, WorldCheckpoint::load)?;
    if !reads.missing.is_empty() {
        return refuse(EpochRefusal::Missing {
            blocks: reads.missing,
        });
    }
    let (Some(epoch), Some(next_epoch), Some(world), Some(next_world)) =
        (epoch, next_epoch, world, next_world)
    else {
        unreachable!("every read was present");
    };
    if world.checker_cid != current.theory || next_world.checker_cid != next.theory {
        return unsupported("a manifest's theory must be its world's checker");
    }
    if !(1..11).contains(&epoch.level) || next_epoch.level != epoch.level + 1 {
        return unsupported("a promotion moves to the adjacent next level only");
    }
    if next_world.previous != Some(world_cid) {
        return unsupported("the candidate world does not succeed the current one");
    }
    if next_world.promotion != Some(cert.switch) {
        return unsupported("the certificate pins another switch than the candidate's");
    }

    let action = ProofAction::Promote {
        next: next_world_cid,
    };
    let result = run_proof_action(cas.clone(), world_cid, &action).map_err(|e| Err(e.into()))?;
    let (accepted, reason, dependencies) = match result.outcome {
        ProofActionOutcome::Missing { blocks } => return refuse(EpochRefusal::Missing { blocks }),
        ProofActionOutcome::Corrupt { blocks } => return refuse(EpochRefusal::Corrupt { blocks }),
        ProofActionOutcome::GasExhausted { limit, used } => {
            return refuse(EpochRefusal::GasExhausted { limit, used });
        }
        ProofActionOutcome::Accepted { dependencies, .. } => (true, None, dependencies),
        ProofActionOutcome::Rejected {
            reason,
            dependencies,
        } => (false, Some(reason), dependencies),
    };
    let dependencies = dependencies
        .store(cas.as_ref())
        .map_err(|e| Err(e.into()))?;
    let request = put_value(
        cas.as_ref(),
        &map([
            ("$type", Value::String(MILAWA_ABI.into())),
            ("checker", Value::Link(head.target)),
            ("world", Value::Link(world_cid)),
            ("action", action.value()),
        ]),
    )
    .or_else(fail)?;
    let verdict = Verdict {
        request,
        checker: head.target,
        dependencies,
        accepted,
        target: format!("promotion/level-{}", next_epoch.level),
        statement: accepted
            .then(|| format!("(PEQUAL* ({} X) ({} X))", next_epoch.builder, epoch.builder)),
        reason: reason.clone(),
    };
    let verdict = put_value(cas.as_ref(), &verdict.value()).or_else(fail)?;
    if let Some(reason) = reason {
        return refuse(EpochRefusal::Rejected { reason, verdict });
    }
    let record = put_value(
        cas.as_ref(),
        &map([
            ("$type", Value::String("vc.cov.prover.promotion.v1".into())),
            (
                "upgrade",
                Value::Link(upgrade.store(cas.as_ref()).or_else(fail)?),
            ),
            ("certificate", Value::Link(certificate)),
            ("verdict", Value::Link(verdict)),
        ]),
    )
    .or_else(fail)?;
    Ok(Certified::new(
        reference.into(),
        head,
        candidate,
        expected,
        record,
    ))
}

/// What [`promote_milawa_epoch`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EpochPromotion {
    /// The checker ref moved, or another promotion moved it first; see
    /// [`Certified::apply`].
    Applied(crate::Promotion),
    /// The promotion was refused and nothing moved.
    Refused(EpochRefusal),
}

/// Promote the Milawa checker named by `reference`, observed at `head`, to
/// `candidate`: [`certify_milawa_epoch`], then [`Certified::apply`].
///
/// The checker ref moves only on acceptance by the current epoch's checker,
/// and then atomically with the claim `promotion/<upgrade CID>`, whose
/// durable receipt the answer carries.
pub fn promote_milawa_epoch(
    authority: &Authority,
    reference: &str,
    head: Head,
    candidate: Cid<Bdasl>,
    certificate: Cid<Bdasl>,
) -> Result<EpochPromotion, Error> {
    Ok(
        match certify_milawa_epoch(authority, reference, head, candidate, certificate)? {
            Ok(certified) => EpochPromotion::Applied(certified.apply(authority)?),
            Err(refusal) => EpochPromotion::Refused(refusal),
        },
    )
}

impl From<covalence_proof_milawa::Error> for Error {
    fn from(error: covalence_proof_milawa::Error) -> Self {
        use covalence_proof_milawa::Error as MilawaError;
        match error {
            MilawaError::Missing { cid } => Error::Missing { blocks: vec![cid] },
            MilawaError::Corrupt { cid } => Error::Corrupt { cid },
            MilawaError::Store { source } => Error::Store { source },
            MilawaError::Codec { source } => Error::Codec { source },
            _ => Error::Invalid {
                reason: "a Milawa record is invalid",
            },
        }
    }
}
