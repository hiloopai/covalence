//! Promoting a checker edit: the trusted kernel must validate a certificate
//! bound to the exact current and candidate manifests.

use std::collections::BTreeMap;

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;

use crate::Error;
use crate::authority::{Authority, Head};
use crate::kernel::{Database, Frame, Limits, Role};
use crate::records::{Certificate, Checker, Theory, Upgrade, get_text, get_value, put_value};

/// The decision on a proposed checker edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Promotion {
    /// The ref now names the candidate.
    Promoted {
        /// The ref's new generation.
        generation: u64,
        /// The retained promotion record, which links the certificate.
        record: Cid<Bdasl>,
        /// The authority's receipt for that record.
        receipt: Cid<Bdasl>,
    },
    /// Some blocks were unavailable; nothing was judged.
    Missing {
        /// The unavailable blocks.
        blocks: Vec<Cid<Bdasl>>,
    },
    /// The certificate is for another upgrade.
    Unbound {
        /// The upgrade claim for the observed head and this candidate.
        expected: Cid<Bdasl>,
        /// The claim the certificate names.
        found: Cid<Bdasl>,
    },
    /// The edit is not one this kernel can certify.
    Unsupported {
        /// Which rule the edit breaks.
        reason: &'static str,
    },
    /// The trusted kernel did not validate the certificate.
    Rejected {
        /// The kernel's reason.
        reason: String,
    },
    /// No checker ref of that name named the presented head when promotion
    /// started; nothing was read.
    Stale {
        /// The checker ref's generation: 0 if the name is absent or a data ref.
        current: u64,
    },
    /// The edit was certified, but another promotion moved the ref first;
    /// nothing was published or claimed.
    Moved {
        /// The ref's current generation.
        current: u64,
    },
}

/// A checker edit that passed every check against an observed head.
///
/// Only [`certify`] makes one. [`Certified::apply`] publishes it if the ref
/// still names that head. Its fields are private, so it cannot be forged:
///
/// ```compile_fail,E0451
/// # use covalence_app_prover::{Certified, Head};
/// # fn forge(head: Head) -> Certified {
/// Certified { reference: "checker".into(), head, candidate: head.target,
///     upgrade: head.target, record: head.target }
/// # }
/// ```
///
/// The authority's checker-ref writer is private too:
///
/// ```compile_fail,E0624
/// # use covalence_app_prover::{Authority, Head};
/// # fn forge(authority: &Authority, head: Head) {
/// let t = head.target;
/// authority.advance("checker", head, t, "promotion/forged", t, t);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a certified edit changes nothing until it is applied"]
pub struct Certified {
    reference: String,
    head: Head,
    candidate: Cid<Bdasl>,
    upgrade: Cid<Bdasl>,
    record: Cid<Bdasl>,
}

impl Certified {
    /// An edit that a certifying function of this crate has checked.
    pub(crate) fn new(
        reference: String,
        head: Head,
        candidate: Cid<Bdasl>,
        upgrade: Cid<Bdasl>,
        record: Cid<Bdasl>,
    ) -> Self {
        Self {
            reference,
            head,
            candidate,
            upgrade,
            record,
        }
    }

    /// Move the ref to the candidate if it still names exactly the observed head.
    ///
    /// Stores a receipt for the promotion record `{upgrade, certificate}`,
    /// then in one transaction moves the ref and claims the record as
    /// `promotion/<upgrade CID>`. Answers:
    ///
    /// - [`Promotion::Promoted`] with the new generation, the record and the
    ///   claim's receipt;
    /// - [`Promotion::Moved`] if the ref no longer names the observed head.
    ///   Then neither the ref nor the claims change.
    pub fn apply(self, authority: &Authority) -> Result<Promotion, Error> {
        let claim = format!("promotion/{}", self.upgrade);
        let (receipt, _) = authority.receipt(&claim, self.record)?;
        Ok(
            match authority.advance(
                &self.reference,
                self.head,
                self.candidate,
                &claim,
                self.record,
                receipt,
            )? {
                Ok((generation, receipt)) => Promotion::Promoted {
                    generation,
                    record: self.record,
                    receipt,
                },
                Err(current) => Promotion::Moved { current },
            },
        )
    }
}

/// Whether a proved frame can stand for an axiom's frame.
fn covers(proved: &Frame, axiom: &Frame) -> bool {
    proved.hypotheses == axiom.hypotheses
        && proved.conclusion == axiom.conclusion
        && proved.disjoint.iter().all(|d| axiom.disjoint.contains(d))
}

fn axioms(db: &Database) -> BTreeMap<&str, &Frame> {
    db.assertions()
        .iter()
        .filter(|a| a.source == 1)
        .map(|a| (a.label.as_str(), &a.frame))
        .collect()
}

struct Fetch<'a> {
    cas: &'a dyn Cas,
    missing: Vec<Cid<Bdasl>>,
}

impl Fetch<'_> {
    fn value<T>(
        &mut self,
        cid: Cid<Bdasl>,
        decode: fn(covalence_lib_dasl::Value) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        match get_value(self.cas, cid)? {
            Some(v) => Ok(Some(decode(v)?)),
            None => {
                self.missing.push(cid);
                Ok(None)
            }
        }
    }

    fn text(&mut self, cid: Option<Cid<Bdasl>>) -> Result<Option<Bytes>, Error> {
        let Some(cid) = cid else { return Ok(None) };
        let text = get_text(self.cas, cid)?;
        if text.is_none() {
            self.missing.push(cid);
        }
        Ok(text)
    }
}

/// Check a proposed replacement of the checker named by `reference`, observed
/// at `head`, by `candidate`; publish nothing.
///
/// Checks, in order, and answers the first failure:
///
/// 0. A checker ref named `reference` names exactly `head` (target and
///    generation): [`Promotion::Stale`]. A caller cannot present a head the
///    authority does not hold, and a stale head outranks every other failure.
/// 1. Every record and text involved is readable: [`Promotion::Missing`].
/// 2. The certificate's upgrade claim is `{before: head.target, after:
///    candidate}`: [`Promotion::Unbound`].
/// 3. The candidate differs from the head only by axioms added to its theory,
///    over the same grammar, and the head is this kernel:
///    [`Promotion::Unsupported`].
/// 4. The head's kernel (this crate) reads the grammar, the head's axioms and
///    the certificate's proofs, and every added axiom is proved there under
///    its own label with the same hypotheses and conclusion, needing no
///    disjoint-variable pair the axiom lacks: [`Promotion::Rejected`].
///
/// If all pass, it stores the promotion record and answers the
/// [`Certified`] edit.
pub fn certify(
    authority: &Authority,
    reference: &str,
    head: Head,
    candidate: Cid<Bdasl>,
    certificate: Cid<Bdasl>,
) -> Result<Result<Certified, Promotion>, Error> {
    let actual = authority.checker(reference)?;
    if actual != Some(head) {
        return Ok(Err(Promotion::Stale {
            current: actual.map_or(0, |h| h.generation),
        }));
    }
    let cas = authority.cas();
    let mut fetch = Fetch {
        cas: &*cas,
        missing: Vec::new(),
    };
    let current = fetch.value(head.target, Checker::decode)?;
    let next = fetch.value(candidate, Checker::decode)?;
    let cert = fetch.value(certificate, Certificate::decode)?;
    let old = match &current {
        Some(c) => fetch.value(c.theory, Theory::decode)?,
        None => None,
    };
    let new = match &next {
        Some(c) => fetch.value(c.theory, Theory::decode)?,
        None => None,
    };
    let syntax = fetch.text(old.as_ref().map(|t| t.syntax))?;
    let old_axioms = fetch.text(old.as_ref().map(|t| t.axioms))?;
    let new_axioms = fetch.text(new.as_ref().map(|t| t.axioms))?;
    let proofs = fetch.text(cert.map(|c| c.proofs))?;
    if !fetch.missing.is_empty() {
        return Ok(Err(Promotion::Missing {
            blocks: fetch.missing,
        }));
    }
    let (
        Some(current),
        Some(next),
        Some(cert),
        Some(old),
        Some(new),
        Some(syntax),
        Some(old_axioms),
        Some(new_axioms),
        Some(proofs),
    ) = (
        current, next, cert, old, new, syntax, old_axioms, new_axioms, proofs,
    )
    else {
        unreachable!("every read was present");
    };

    let upgrade = Upgrade {
        before: head.target,
        after: candidate,
    };
    let expected = upgrade.cid()?;
    if cert.upgrade != expected {
        return Ok(Err(Promotion::Unbound {
            expected,
            found: cert.upgrade,
        }));
    }

    let unsupported = |reason| Ok(Err(Promotion::Unsupported { reason }));
    if !current.runnable() {
        return unsupported("the trusted checker is not this kernel");
    }
    if (
        &next.code,
        &next.abi,
        &next.semantics,
        &next.schema,
        next.state,
    ) != (
        &current.code,
        &current.abi,
        &current.semantics,
        &current.schema,
        current.state,
    ) {
        return unsupported("only theory edits are certified; the code, format or state changed");
    }
    if new.syntax != old.syntax {
        return unsupported("the candidate changes the grammar");
    }
    let limits = Limits::default();
    let trusted = Database::load(
        &[(Role::Syntax, &syntax), (Role::Theory, &old_axioms)],
        limits,
    )
    .map_err(|_| Error::Invalid {
        reason: "the trusted theory does not load",
    })?;
    let proposed = match Database::load(
        &[(Role::Syntax, &syntax), (Role::Theory, &new_axioms)],
        limits,
    ) {
        Ok(db) => db,
        Err(rejection) => {
            return Ok(Err(Promotion::Rejected {
                reason: format!("candidate theory: {rejection}"),
            }));
        }
    };
    let (kept, added) = (axioms(&trusted), axioms(&proposed));
    if kept
        .iter()
        .any(|(label, frame)| added.get(label) != Some(frame))
    {
        return unsupported("the candidate removes or changes an axiom");
    }
    let certified = match Database::load(
        &[
            (Role::Syntax, &syntax),
            (Role::Theory, &old_axioms),
            (Role::Library, &proofs),
        ],
        limits,
    ) {
        Ok(db) => db,
        Err(rejection) => {
            return Ok(Err(Promotion::Rejected {
                reason: rejection.to_string(),
            }));
        }
    };
    for (label, frame) in added.iter().filter(|(l, _)| !kept.contains_key(*l)) {
        match certified.assertion(label) {
            Some(a) if a.proved && a.source == 2 && covers(&a.frame, frame) => {}
            _ => {
                return Ok(Err(Promotion::Rejected {
                    reason: format!("the certificate does not prove {label} as stated"),
                }));
            }
        }
    }

    let record = put_value(
        &*cas,
        &covalence_cas_trait::map([
            (
                "$type",
                covalence_lib_dasl::Value::String("vc.cov.prover.promotion.v1".into()),
            ),
            (
                "upgrade",
                covalence_lib_dasl::Value::Link(upgrade.store(&*cas)?),
            ),
            ("certificate", covalence_lib_dasl::Value::Link(certificate)),
        ]),
    )?;
    Ok(Ok(Certified::new(
        reference.into(),
        head,
        candidate,
        expected,
        record,
    )))
}

/// Replace the checker named by `reference`, observed at `head`, with `candidate`.
///
/// Runs [`certify`] and, if it passes, [`Certified::apply`]. So the answer is
/// the first of [`Promotion::Stale`], [`Promotion::Missing`],
/// [`Promotion::Unbound`], [`Promotion::Unsupported`], [`Promotion::Rejected`]
/// and [`Promotion::Moved`] that applies, else [`Promotion::Promoted`].
/// [`Certified::apply`], which this calls, is the only public way to move a
/// checker ref.
pub fn promote(
    authority: &Authority,
    reference: &str,
    head: Head,
    candidate: Cid<Bdasl>,
    certificate: Cid<Bdasl>,
) -> Result<Promotion, Error> {
    match certify(authority, reference, head, candidate, certificate)? {
        Ok(certified) => certified.apply(authority),
        Err(refusal) => Ok(refusal),
    }
}
