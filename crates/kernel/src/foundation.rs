//! Admission audit for replay using the HOL foundation without legacy datatypes.
//!
//! This policy grants no theorem authority. The same sealed TCB checks every
//! accepted inference. It additionally refuses legacy semantic dependencies,
//! including those hidden inside authenticated definitions and descriptors.

use std::collections::BTreeSet;

use covalence_cas_trait::Cas;
use covalence_tcb_kernel::foundation::{
    IND_TYPE_CID, INFINITY_AXIOM_CID, ind_descriptor, infinity_axiom_value,
};

use crate::{Cid, Error, KernelLimits, KernelSession, Result, TypeOp, Value, invalid, require};

/// Immutable admission profile chosen before any proof enters the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionPolicy {
    /// Existing prototype rules, including primitive Nat/List computation.
    Full,
    /// Classical HOL, fixed infinity, ordinary definitions and ordinary typedef.
    Foundation,
}

impl KernelSession {
    /// Begin fresh replay with all primitive Nat/List semantics disabled.
    pub fn foundation(cas: std::sync::Arc<dyn Cas>) -> Self {
        Self::foundation_with_limits(cas, KernelLimits::default())
    }

    /// Foundation replay with explicit execution budgets.
    pub fn foundation_with_limits(cas: std::sync::Arc<dyn Cas>, limits: KernelLimits) -> Self {
        let mut session = Self::with_limits(cas, limits);
        session.admission = AdmissionPolicy::Foundation;
        session
    }

    /// Current immutable replay admission profile.
    pub fn admission_policy(&self) -> AdmissionPolicy {
        self.admission
    }

    /// Explicitly install the two pinned basis descriptors as authenticated data.
    /// This creates no theorem and replay never silently repairs missing facts.
    pub fn install_foundation(&mut self) -> Result<()> {
        require(
            self.intern(ind_descriptor())? == IND_TYPE_CID.into(),
            "fixed Ind descriptor pin differs",
        )?;
        require(
            self.intern(infinity_axiom_value()?)? == INFINITY_AXIOM_CID.into(),
            "fixed infinity descriptor pin differs",
        )
    }

    pub(crate) fn admit(&self, value: &Value) -> Result<()> {
        if self.admission == AdmissionPolicy::Full {
            return Ok(());
        }
        let mut audit = Audit {
            session: self,
            complete: &mut self.admission_checked.borrow_mut(),
            active: BTreeSet::new(),
            remaining: self.limits.decode.max_nodes,
        };
        audit.value(value, 0)
    }
}

struct Audit<'a> {
    session: &'a KernelSession,
    complete: &'a mut BTreeSet<Cid>,
    active: BTreeSet<Cid>,
    remaining: usize,
}

impl Audit<'_> {
    fn value(&mut self, value: &Value, depth: usize) -> Result<()> {
        if depth >= self.session.limits.decode.max_depth {
            return Err(Error::Limit);
        }
        self.remaining = self.remaining.checked_sub(1).ok_or(Error::Limit)?;
        match value {
            Value::Link(cid) => {
                let cid = Cid::from(*cid);
                require(
                    !self.active.contains(&cid),
                    "cyclic foundation dependencies",
                )?;
                if self.complete.contains(&cid) {
                    return Ok(());
                }
                self.active.insert(cid);
                let dependency = self.session.value(cid)?;
                // Premise certificates are checked independently by derive(),
                // which also audits every uncached inference. Avoid repeatedly
                // expanding the complete certificate DAG in a syntax audit.
                if matches!(&dependency, Value::Map(fields) if matches!(fields.get("$type"), Some(Value::String(tag)) if tag.starts_with("vc.cov.proof#")))
                {
                    self.active.remove(&cid);
                    return Ok(());
                }
                self.value(&dependency, depth + 1)?;
                self.active.remove(&cid);
                self.complete.insert(cid);
            }
            Value::List(values) => {
                for value in values {
                    self.value(value, depth + 1)?;
                }
            }
            Value::Map(fields) => {
                let mut nominal_link = None;
                if let Some(Value::String(tag)) = fields.get("$type") {
                    require(allowed(tag), format!("foundation replay denies {tag}"))?;
                    if tag == "vc.cov.ty#app" {
                        let Some(Value::Link(operator)) = fields.get("op") else {
                            return Err(invalid("type application needs an operator link"));
                        };
                        let operator = Cid::from(*operator);
                        require(
                            !(operator == TypeOp::list().cid()
                                && fields.get("arity") == Some(&Value::Integer(1))
                                && matches!(fields.get("args"), Some(Value::List(args)) if args.len() == 1)),
                            "foundation replay denies primitive List",
                        )?;
                        // Opaque names, including malformed datatype instances,
                        // grant no semantics. Audit their argument types, but
                        // inspect descriptors only at an interpretation boundary.
                        nominal_link = Some("op");
                    } else if tag == "vc.cov.ty#const" {
                        nominal_link = Some("def");
                    }
                    if tag == "vc.cov.axiom#infinity" {
                        require(
                            value == &infinity_axiom_value()?,
                            "only the exact infinity descriptor is admitted",
                        )?;
                    }
                }
                for (key, value) in fields {
                    if key != "meta" && Some(key.as_str()) != nominal_link {
                        self.value(value, depth + 1)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn allowed(tag: &str) -> bool {
    matches!(
        tag,
        "vc.cov.ty#bool"
            | "vc.cov.ty#var"
            | "vc.cov.ty#fun"
            | "vc.cov.ty#const"
            | "vc.cov.ty#app"
            | "vc.cov.tm#boolLit"
            | "vc.cov.tm#var"
            | "vc.cov.tm#all"
            | "vc.cov.tm#eq"
            | "vc.cov.tm#app"
            | "vc.cov.tm#forall"
            | "vc.cov.tm#lambda"
            | "vc.cov.tm#select"
            | "vc.cov.tm#const"
            | "vc.cov.def#term"
            | "vc.cov.def#schemeTerm"
            | "vc.cov.def#schemeDecl"
            | "vc.cov.def#typedef"
            | "vc.cov.typeOp#ind"
            | "vc.cov.axiom#infinity"
            | "vc.cov.judgment"
            | "vc.cov.proofs#index"
            | "vc.cov.proof#infinity"
            | "vc.cov.proof#defIntro"
            | "vc.cov.proof#typedefAbsRep"
            | "vc.cov.proof#typedefRepAbs"
            | "vc.cov.proof#truth"
            | "vc.cov.proof#weaken"
            | "vc.cov.proof#eqMp"
            | "vc.cov.proof#deductAntisym"
            | "vc.cov.proof#boolCases"
            | "vc.cov.proof#typeInst"
            | "vc.cov.proof#appCong"
            | "vc.cov.proof#id"
            | "vc.cov.proof#allIntro"
            | "vc.cov.proof#allElim"
            | "vc.cov.proof#forallIntro"
            | "vc.cov.proof#forallElim"
            | "vc.cov.proof#eqRefl"
            | "vc.cov.proof#eqSymm"
            | "vc.cov.proof#eqTrans"
            | "vc.cov.proof#eqRewrite"
            | "vc.cov.proof#choose"
            | "vc.cov.proof#lambdaCong"
            | "vc.cov.proof#eqSelect"
            | "vc.cov.proof#funExt"
            | "vc.cov.proof#termReduce"
            | "vc.cov.proof#beta"
            | "vc.cov.proof#betaReduce"
            | "vc.cov.proof#defElim"
    )
}
