use std::collections::BTreeMap;

use covalence_cas_trait::Cas;

use crate::wire::{intern, object};
use crate::{Cid, Error, ListOp, Nat, Result, Tm, TmKind, Ty, Value, Var, invalid, require};

/// Resource limits for checked computation. Reaching a limit is execution
/// failure and never establishes a proposition. Output-size estimates are
/// conservative, so a mathematically small answer may still exceed a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReductionLimits {
    /// Maximum visited reduction/affine-analysis nodes (default 50,000).
    pub max_work: usize,
    /// Maximum recursive normalization depth (default 128).
    pub max_depth: usize,
    /// Maximum numeral count for a recursor without affine acceleration
    /// (default 128). The work and depth budgets still apply.
    pub max_unaccelerated_recursions: usize,
    /// Maximum estimated natural result magnitude in bits (default 1,048,576).
    pub max_nat_bits: u64,
    /// Maximum elements in a constructed list/packed vector (default 1,000,000).
    pub max_list_elements: usize,
}

impl Default for ReductionLimits {
    fn default() -> Self {
        Self {
            max_work: 50_000,
            max_depth: 128,
            max_unaccelerated_recursions: 128,
            max_nat_bits: 1_048_576,
            max_list_elements: 1_000_000,
        }
    }
}

/// The complete proposition-with-assumptions proved by a theorem.
///
/// A sequent is inspectable data. Constructing one does not produce a [`Thm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequent {
    /// Explicit Boolean assumptions.
    pub lhs: Tm,
    /// Boolean conclusion.
    pub rhs: Tm,
}

impl Sequent {
    /// Check expanded syntax limits before constructing the canonical judgment.
    ///
    /// Shared subtrees count at each occurrence. Exceeding the node, payload,
    /// or DRISL container-depth limit returns [`Error::Limit`].
    pub fn value_with_limits(&self, limits: crate::JudgmentLimits) -> Result<Value> {
        crate::judgment::preflight(self, limits)?;
        Ok(self.value())
    }

    /// Check the limits [`Sequent::value_with_limits`] applies, without
    /// building the value.
    ///
    /// This succeeds exactly when `value_with_limits(limits)` succeeds, and the
    /// value then always encodes as DRISL. The check counts the depth of every
    /// map and list in the canonical value, and container depth is the only
    /// encoding failure for kernel syntax: its links are BDASL CIDs and
    /// canonical names keep each container's position.
    pub fn check_limits(&self, limits: crate::JudgmentLimits) -> Result<()> {
        crate::judgment::preflight(self, limits)
    }

    /// Canonical debugging value with capture-safe alpha-normalized term fields.
    pub fn value(&self) -> Value {
        object(
            "vc.cov.judgment",
            [("lhs", self.lhs.value()), ("rhs", self.rhs.value())],
        )
    }
}

/// Opaque LCF theorem. Its constructor and fields are private to the TCB.
///
/// ```compile_fail
/// use covalence_tcb_kernel::{Sequent, Thm, Tm};
/// let claim = Sequent { lhs: Tm::truth(), rhs: Tm::bool(false) };
/// let forged = Thm { seq: claim };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thm {
    seq: Sequent,
}

impl Thm {
    pub(crate) fn new(lhs: Tm, rhs: Tm) -> Result<Self> {
        require(
            lhs.ty() == &Ty::bool() && rhs.ty() == &Ty::bool(),
            "sequent sides must be Boolean",
        )?;
        Ok(Self {
            seq: Sequent { lhs, rhs },
        })
    }
    /// The theorem's immutable sequent; no receipt or cache membership is needed.
    pub fn seq(&self) -> &Sequent {
        &self.seq
    }
    /// Identity retains its explicit assumption.
    pub fn id(term: Tm) -> Result<Self> {
        Self::new(term.clone(), term)
    }
    /// Builtin Boolean truth, optionally under explicit assumptions. The true
    /// literal and the empty conjunction are distinct syntax; reduction proves
    /// their equality rather than silently treating them as identical.
    pub fn truth(lhs: Option<&Tm>) -> Result<Self> {
        Self::new(assumptions(lhs), Tm::bool(true))
    }
    /// Add exactly one assumption to the existing context. Contexts remain
    /// ordered, nested Boolean terms: this does not flatten or drop hypotheses.
    pub fn weaken(&self, assumption: &Tm) -> Result<Self> {
        Self::new(
            Tm::all(vec![self.seq.lhs.clone(), assumption.clone()])?,
            self.seq.rhs.clone(),
        )
    }
    /// Boolean equality modus ponens under common assumptions. The first and
    /// last members of the equality are its selected endpoints.
    pub fn eq_mp(&self, premise: &Self) -> Result<Self> {
        let args = equation(&self.seq.rhs)?;
        require(
            self.seq.lhs == premise.seq.lhs,
            "equality modus ponens contexts differ",
        )?;
        require(
            args[0].ty() == &Ty::bool(),
            "equality modus ponens needs Boolean endpoints",
        )?;
        require(
            args[0] == premise.seq.rhs,
            "equality modus ponens antecedent differs",
        )?;
        Self::new(
            self.seq.lhs.clone(),
            args.last().expect("checked equality").clone(),
        )
    }
    /// Deduction antisymmetry with explicit nesting:
    /// `all[Gamma,q] |- p`, `all[Gamma,p] |- q` yield `Gamma |- p = q`.
    pub fn deduct_antisym(left: &Self, right: &Self) -> Result<Self> {
        let TmKind::All(left_context) = left.seq.lhs.kind() else {
            return Err(invalid(
                "deduction antisymmetry needs a nested conjunction context",
            ));
        };
        let TmKind::All(right_context) = right.seq.lhs.kind() else {
            return Err(invalid(
                "deduction antisymmetry needs a nested conjunction context",
            ));
        };
        require(
            left_context.len() == 2 && right_context.len() == 2,
            "deduction contexts must have exactly two members",
        )?;
        require(
            left_context[0] == right_context[0],
            "deduction contexts have different bases",
        )?;
        require(
            left_context[1] == right.seq.rhs && right_context[1] == left.seq.rhs,
            "deduction assumptions do not match opposite conclusions",
        )?;
        Self::new(
            left_context[0].clone(),
            Tm::eq(vec![left.seq.rhs.clone(), right.seq.rhs.clone()])?,
        )
    }
    /// Builtin Bool exhaustiveness. The caller supplies a proposition, but both
    /// literal substitution instances must already be checked theorems. This is
    /// an explicit classical Boolean rule, not an unchecked truth-table oracle.
    pub fn bool_cases(
        var: &Var,
        proposition: &Tm,
        when_true: &Self,
        when_false: &Self,
    ) -> Result<Self> {
        require(
            var.ty() == &Ty::bool() && proposition.ty() == &Ty::bool(),
            "Boolean cases need a Boolean variable and proposition",
        )?;
        require(
            when_true.seq.lhs == when_false.seq.lhs,
            "Boolean cases contexts differ",
        )?;
        require(
            !when_true.seq.lhs.free_vars().contains(var),
            "Boolean cases variable occurs in assumptions",
        )?;
        require(
            when_true.seq.rhs == proposition.substitute(var, &Tm::bool(true))?,
            "true case proves a different proposition",
        )?;
        require(
            when_false.seq.rhs == proposition.substitute(var, &Tm::bool(false))?,
            "false case proves a different proposition",
        )?;
        Self::new(when_true.seq.lhs.clone(), proposition.clone())
    }
    /// Primitive induction for the builtin natural datatype. The step has the
    /// exact nested context `all[Gamma, P k]`; the eigenvariable k and target
    /// variable must be absent from Gamma, and k is fresh in P itself.
    pub fn nat_induct(
        var: &Var,
        index: &Var,
        proposition: &Tm,
        base: &Self,
        step: &Self,
    ) -> Result<Self> {
        require(
            var.ty() == &Ty::nat() && index.ty() == &Ty::nat(),
            "natural induction variables must be Nat",
        )?;
        require(
            var != index,
            "natural induction eigenvariable must differ from target",
        )?;
        require(
            proposition.ty() == &Ty::bool(),
            "induction predicate must be Boolean",
        )?;
        require(
            !proposition.free_vars().contains(index),
            "natural induction eigenvariable occurs in predicate",
        )?;
        require(
            !base.seq.lhs.free_vars().contains(var) && !base.seq.lhs.free_vars().contains(index),
            "natural induction variables occur in base context",
        )?;
        require(
            base.seq.rhs == proposition.substitute(var, &Tm::nat(0u8))?,
            "natural induction base proves a different proposition",
        )?;
        let hypothesis = proposition.substitute(var, &index.term())?;
        require(
            step.seq.lhs == Tm::all(vec![base.seq.lhs.clone(), hypothesis])?,
            "natural induction step has a different context",
        )?;
        require(
            step.seq.rhs == proposition.substitute(var, &Tm::succ(index.term())?)?,
            "natural induction step proves a different proposition",
        )?;
        Self::new(base.seq.lhs.clone(), proposition.clone())
    }
    /// Primitive finite-list induction. No descriptor or caller-asserted law
    /// supplies a theorem: both exact cases must already be checked. The step
    /// context is `all[Gamma, P tail]`, with head/tail fresh in Gamma and P.
    pub fn list_induct(
        var: &Var,
        head: &Var,
        tail: &Var,
        proposition: &Tm,
        base: &Self,
        step: &Self,
    ) -> Result<Self> {
        require(
            var.ty() == &Ty::list(head.ty().clone()) && tail.ty() == var.ty(),
            "list induction variables have incompatible types",
        )?;
        require(
            var != head && var != tail && head != tail,
            "list induction variables must be distinct",
        )?;
        require(
            proposition.ty() == &Ty::bool(),
            "induction predicate must be Boolean",
        )?;
        let free = proposition.free_vars();
        require(
            !free.contains(head) && !free.contains(tail),
            "list induction eigenvariables occur in predicate",
        )?;
        let context = base.seq.lhs.free_vars();
        require(
            !context.contains(var) && !context.contains(head) && !context.contains(tail),
            "list induction variables occur in base context",
        )?;
        let nil = Tm::list(head.ty().clone(), vec![])?;
        require(
            base.seq.rhs == proposition.substitute(var, &nil)?,
            "list induction base proves a different proposition",
        )?;
        let hypothesis = proposition.substitute(var, &tail.term())?;
        require(
            step.seq.lhs == Tm::all(vec![base.seq.lhs.clone(), hypothesis])?,
            "list induction step has a different context",
        )?;
        require(
            step.seq.rhs == proposition.substitute(var, &Tm::cons(head.term(), tail.term())?)?,
            "list induction step proves a different proposition",
        )?;
        Self::new(base.seq.lhs.clone(), proposition.clone())
    }
    /// Capture-avoiding type instantiation of both sequent sides. Unsupported
    /// polymorphic constant schemes remain an error rather than unchecked types.
    pub fn instantiate_types(&self, types: &BTreeMap<String, Ty>) -> Result<Self> {
        Self::new(
            self.seq.lhs.instantiate_types(types)?,
            self.seq.rhs.instantiate_types(types)?,
        )
    }
    /// Conjunction projection.
    pub fn all_elim(&self, index: usize) -> Result<Self> {
        let TmKind::All(args) = self.seq.rhs.kind() else {
            return Err(invalid("projection premise is not a conjunction"));
        };
        let rhs = args
            .get(index)
            .ok_or_else(|| invalid("projection index out of range"))?
            .clone();
        Self::new(self.seq.lhs.clone(), rhs)
    }
    /// Conjunction introduction, with a common alpha-equivalent LHS.
    pub fn all_intro(premises: &[Self]) -> Result<Self> {
        let first = premises
            .first()
            .ok_or_else(|| invalid("conjunction introduction needs a premise"))?;
        require(
            premises
                .iter()
                .all(|premise| premise.seq.lhs == first.seq.lhs),
            "premises have different LHS assumptions",
        )?;
        Self::new(
            first.seq.lhs.clone(),
            Tm::all(
                premises
                    .iter()
                    .map(|premise| premise.seq.rhs.clone())
                    .collect(),
            )?,
        )
    }
    /// Universal elimination by typed, capture-avoiding named substitution.
    pub fn forall_elim(&self, arg: &Tm) -> Result<Self> {
        let TmKind::Forall { var, body } = self.seq.rhs.kind() else {
            return Err(invalid("universal elimination premise is not a forall"));
        };
        Self::new(self.seq.lhs.clone(), body.substitute(var, arg)?)
    }
    /// Universal introduction requires that the variable is absent from assumptions.
    pub fn forall_intro(&self, var: Var) -> Result<Self> {
        require(
            !self.seq.lhs.free_vars().contains(&var),
            "universal introduction variable occurs in assumptions",
        )?;
        Self::new(self.seq.lhs.clone(), Tm::forall(var, self.seq.rhs.clone())?)
    }
    /// Reflexivity, optionally under a supplied Boolean assumption.
    pub fn refl(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        Self::new(assumptions(lhs), Tm::eq(vec![term.clone(), term.clone()])?)
    }
    /// Reverse an equality class.
    pub fn symm(&self) -> Result<Self> {
        let mut args = equation(&self.seq.rhs)?.to_vec();
        args.reverse();
        Self::new(self.seq.lhs.clone(), Tm::eq(args)?)
    }
    /// Select any two members of a proved equality class.
    pub fn eq_select(&self, left: usize, right: usize) -> Result<Self> {
        let args = equation(&self.seq.rhs)?;
        let get = |index| {
            args.get(index)
                .cloned()
                .ok_or_else(|| invalid("equality selection index out of range"))
        };
        Self::new(self.seq.lhs.clone(), Tm::eq(vec![get(left)?, get(right)?])?)
    }
    /// Application congruence from function and argument equalities under the
    /// same context. Application construction checks domain compatibility.
    pub fn app_cong(&self, argument: &Self) -> Result<Self> {
        require(
            self.seq.lhs == argument.seq.lhs,
            "application congruence contexts differ",
        )?;
        let functions = equation(&self.seq.rhs)?;
        let arguments = equation(&argument.seq.rhs)?;
        Self::new(
            self.seq.lhs.clone(),
            Tm::eq(vec![
                Tm::app(functions[0].clone(), arguments[0].clone())?,
                Tm::app(
                    functions.last().expect("checked equality").clone(),
                    arguments.last().expect("checked equality").clone(),
                )?,
            ])?,
        )
    }
    /// Lambda congruence. Binding a variable occurring in the context would
    /// change the assumptions' meaning and is rejected.
    pub fn lambda_cong(&self, var: Var) -> Result<Self> {
        require(
            !self.seq.lhs.free_vars().contains(&var),
            "lambda congruence variable occurs in assumptions",
        )?;
        let args = equation(&self.seq.rhs)?;
        Self::new(
            self.seq.lhs.clone(),
            Tm::eq(vec![
                Tm::lambda(var.clone(), args[0].clone()),
                Tm::lambda(var, args.last().expect("checked equality").clone()),
            ])?,
        )
    }
    /// Functional extensionality: `Gamma |- f x = g x` implies
    /// `Gamma |- f = g` only if `x` is absent from Gamma, f and g.
    /// This explicitly declares extensional equality in the HOL basis.
    pub fn fun_ext(&self, var: &Var) -> Result<Self> {
        let args = equation(&self.seq.rhs)?;
        let TmKind::App(left, left_arg) = args[0].kind() else {
            return Err(invalid("extensionality endpoint is not an application"));
        };
        let TmKind::App(right, right_arg) = args.last().expect("checked equality").kind() else {
            return Err(invalid("extensionality endpoint is not an application"));
        };
        require(
            left_arg == &var.term() && right_arg == &var.term(),
            "extensionality argument differs from its variable",
        )?;
        require(
            !self.seq.lhs.free_vars().contains(var)
                && !left.free_vars().contains(var)
                && !right.free_vars().contains(var),
            "extensionality variable is not fresh",
        )?;
        Self::new(
            self.seq.lhs.clone(),
            Tm::eq(vec![left.clone(), right.clone()])?,
        )
    }
    /// Hilbert epsilon/choice witness inference. From a checked
    /// `Gamma |- P[w/x]`, derive `Gamma |- P[(epsilon x. P)/x]`.
    /// This is the explicit choice principle; selection has no computational
    /// reduction and never proves a predicate without the checked witness.
    pub fn choose(&self, var: &Var, body: &Tm, witness: &Tm) -> Result<Self> {
        require(body.ty() == &Ty::bool(), "choice predicate must be Boolean")?;
        require(
            self.seq.rhs == body.substitute(var, witness)?,
            "choice premise does not prove the witness instance",
        )?;
        let selected = Tm::select(var.clone(), body.clone())?;
        Self::new(self.seq.lhs.clone(), body.substitute(var, &selected)?)
    }
    /// Compose the first/last endpoints of equality classes. Middle terms and
    /// assumptions compare alpha-equivalently; the left premise supplies syntax.
    pub fn trans(&self, right: &Self) -> Result<Self> {
        require(
            self.seq.lhs == right.seq.lhs,
            "transitivity premises have different LHS assumptions",
        )?;
        let left_args = equation(&self.seq.rhs)?;
        let right_args = equation(&right.seq.rhs)?;
        require(
            left_args.last() == right_args.first(),
            "transitivity middle terms differ",
        )?;
        Self::new(
            self.seq.lhs.clone(),
            Tm::eq(vec![
                left_args[0].clone(),
                right_args
                    .last()
                    .expect("checked nonempty equality")
                    .clone(),
            ])?,
        )
    }
    /// Replace an exact subterm using the proved equality's first/last endpoints.
    pub fn rewrite(&self, term: &Tm, path: &[Value]) -> Result<Self> {
        let args = equation(&self.seq.rhs)?;
        let result = term.replace(
            path,
            &args[0],
            args.last().expect("checked nonempty equality"),
        )?;
        Self::new(self.seq.lhs.clone(), Tm::eq(vec![term.clone(), result])?)
    }
    /// A single lambda beta redex.
    pub fn beta(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        let TmKind::App(function, arg) = term.kind() else {
            return Err(invalid("beta reduction needs an application"));
        };
        let TmKind::Lambda { var, body } = function.kind() else {
            return Err(invalid("beta reduction needs a lambda"));
        };
        Self::new(
            assumptions(lhs),
            Tm::eq(vec![term.clone(), body.substitute(var, arg)?])?,
        )
    }
    /// Unfold a validated closed term definition. Opaque declarations cannot unfold.
    pub fn delta(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        let body = match term.kind() {
            TmKind::Const {
                body: Some(body), ..
            }
            | TmKind::Scheme {
                body: Some(body), ..
            } => body,
            _ => return Err(invalid("constant has no checked term definition")),
        };
        Self::new(assumptions(lhs), Tm::eq(vec![term.clone(), body.clone()])?)
    }
    /// One primitive recursor equation, leaving the recursive call and step
    /// application visible for subsequent beta/definition inference.
    pub fn natrec_reduce(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        let TmKind::Natrec { base, step, count } = term.kind() else {
            return Err(invalid("recursor reduction needs a natrec"));
        };
        let predecessor = match count.kind() {
            TmKind::Nat(n) if n.is_zero() => None,
            TmKind::Nat(n) => Some(Tm::nat(
                n.checked_sub(&Nat::from(1u8))
                    .map_err(|error| invalid(error.to_string()))?,
            )),
            TmKind::Succ(n) => Some(n.clone()),
            _ => return Err(invalid("recursor reduction needs zero or a successor")),
        };
        let result = if let Some(predecessor) = predecessor {
            let recur = Tm::natrec(base.clone(), step.clone(), predecessor.clone())?;
            Tm::app(Tm::app(step.clone(), predecessor)?, recur)?
        } else {
            base.clone()
        };
        Self::new(assumptions(lhs), Tm::eq(vec![term.clone(), result])?)
    }
    /// Normalize beta, closed definitions, successor and primitive recursion.
    /// The result is computed here; callers cannot provide an asserted answer.
    pub fn reduce(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        Self::reduce_with_limits(term, lhs, ReductionLimits::default())
    }
    /// Normalize using an explicit execution profile. No caller-supplied result
    /// is accepted. The defaults are documented in [`ReductionLimits`].
    pub fn reduce_with_limits(
        term: &Tm,
        lhs: Option<&Tm>,
        limits: ReductionLimits,
    ) -> Result<Self> {
        let result = normalize(
            term,
            &mut ReductionState {
                limits,
                fuel: limits.max_work,
            },
            0,
        )?;
        require(term != &result, "term has no supported reduction")?;
        Self::new(assumptions(lhs), Tm::eq(vec![term.clone(), result])?)
    }
    /// Generic natural computation, not an arithmetic-name or CID whitelist.
    pub fn nat_reduce(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        require(
            term.ty() == &Ty::nat(),
            "natural reduction term must have type Nat",
        )?;
        Self::reduce(term, lhs)
    }
    /// One primitive list equation or compact literal operation. Symbolic
    /// recursor equations are explicit; no requested RHS is accepted.
    pub fn list_reduce(term: &Tm, lhs: Option<&Tm>) -> Result<Self> {
        Self::list_reduce_with_limits(term, lhs, ReductionLimits::default())
    }
    /// Primitive list equation using the caller's explicit execution profile.
    pub fn list_reduce_with_limits(
        term: &Tm,
        lhs: Option<&Tm>,
        limits: ReductionLimits,
    ) -> Result<Self> {
        let mut state = ReductionState {
            limits,
            fuel: limits.max_work,
        };
        let result =
            list_step(term, &mut state, 0)?.ok_or_else(|| invalid("no supported list equation"))?;
        require(term != &result, "term has no supported list equation")?;
        Self::new(assumptions(lhs), Tm::eq(vec![term.clone(), result])?)
    }
    /// Checked interpretation of a packed payload as the finite list of its
    /// explicitly typed abstraction images. This issues no subtype law.
    pub fn packed_expand(term: &Tm, lhs: Option<&Tm>, limits: ReductionLimits) -> Result<Self> {
        let TmKind::Bytes { abs, value } = term.kind() else {
            return Err(invalid("packed interpretation needs packed bytes"));
        };
        let mut state = ReductionState {
            limits,
            fuel: limits.max_work,
        };
        work(&mut state, 0)?;
        list_output(&state, value.len())?;
        let crate::TyKind::Fun(_, element) = abs.ty().kind() else {
            unreachable!("checked packed abstraction")
        };
        let items = value
            .iter()
            .map(|byte| {
                work(&mut state, 1)?;
                Tm::app(abs.clone(), Tm::nat(*byte))
            })
            .collect::<Result<Vec<_>>>()?;
        Self::new(
            assumptions(lhs),
            Tm::eq(vec![term.clone(), Tm::list(element.clone(), items)?])?,
        )
    }
}

/// A closed definition, its authenticated constant and its derived equation.
#[derive(Clone, Debug)]
pub struct Definition {
    /// CID of the closed definition record.
    pub cid: Cid,
    /// Typed constant referring to that record.
    pub constant: Tm,
    /// Assumption-free equation connecting the constant to its body.
    pub equation: Thm,
}

/// Store a closed definition and derive its conservative defining equation.
/// Every type variable in the complete body must occur in its exposed result
/// type; hidden type parameters are not a checked constant scheme.
/// The CAS is used only for this operation, not retained by the theorem.
pub fn define(cas: &dyn Cas, body: &Tm) -> Result<Definition> {
    body.validate_definition()?;
    let cid = intern(cas, &object("vc.cov.def#term", [("body", body.value())]))?;
    let constant = Tm::constant(cas, cid)?;
    let equation = Thm::delta(&constant, None)?;
    Ok(Definition {
        cid,
        constant,
        equation,
    })
}

fn equation(term: &Tm) -> Result<&[Tm]> {
    let TmKind::Eq(args) = term.kind() else {
        return Err(invalid("premise is not an equality"));
    };
    Ok(args)
}
fn assumptions(lhs: Option<&Tm>) -> Tm {
    lhs.cloned().unwrap_or_else(Tm::truth)
}

struct ReductionState {
    limits: ReductionLimits,
    fuel: usize,
}

fn work(state: &mut ReductionState, depth: usize) -> Result<()> {
    if state.fuel == 0 || depth >= state.limits.max_depth {
        return Err(Error::Limit);
    }
    state.fuel -= 1;
    Ok(())
}

fn normalize(term: &Tm, state: &mut ReductionState, depth: usize) -> Result<Tm> {
    work(state, depth)?;
    let next = depth + 1;
    if let Some(result) = list_step(term, state, depth)? {
        return match result.kind() {
            TmKind::List { .. } | TmKind::Bytes { .. } => Ok(result),
            _ => normalize(&result, state, next),
        };
    }
    Ok(match term.kind() {
        TmKind::Const {
            body: Some(body), ..
        }
        | TmKind::Scheme {
            body: Some(body), ..
        } => normalize(body, state, next)?,
        TmKind::App(function, arg) => {
            // Reveal a curried function's lambda before reducing its body. A
            // strong function reduction would enter still-symbolic branches
            // before the argument that chooses them has been substituted.
            let function = normalize_head(function, state, next)?;
            if let TmKind::Lambda { var, body } = function.kind()
                && !body.free_vars().contains(var)
            {
                return normalize(body, state, next);
            }
            let arg = normalize(arg, state, next)?;
            if let TmKind::Lambda { var, body } = function.kind() {
                normalize(&body.substitute(var, &arg)?, state, next)?
            } else {
                let function = normalize(&function, state, next)?;
                if let TmKind::Lambda { var, body } = function.kind() {
                    normalize(&body.substitute(var, &arg)?, state, next)?
                } else {
                    let application = Tm::app(function, arg)?;
                    if let Some(result) = list_step(&application, state, depth)? {
                        match result.kind() {
                            TmKind::List { .. } | TmKind::Bytes { .. } => result,
                            _ => normalize(&result, state, next)?,
                        }
                    } else {
                        application
                    }
                }
            }
        }
        TmKind::Lambda { var, body } => Tm::lambda(var.clone(), normalize(body, state, next)?),
        TmKind::Forall { var, body } => Tm::forall(var.clone(), normalize(body, state, next)?)?,
        TmKind::Select { var, body } => Tm::select(var.clone(), normalize(body, state, next)?)?,
        TmKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let condition = normalize(condition, state, next)?;
            // Reducing only the selected branch permits total computations whose
            // unused branch would exceed the execution profile.
            match condition.kind() {
                TmKind::Bool(true) => normalize(then_branch, state, next)?,
                TmKind::Bool(false) => normalize(else_branch, state, next)?,
                _ => Tm::if_then_else(condition, then_branch.clone(), else_branch.clone())?,
            }
        }
        TmKind::All(args) => {
            let args = args
                .iter()
                .map(|arg| normalize(arg, state, next))
                .collect::<Result<Vec<_>>>()?;
            if args
                .iter()
                .any(|arg| matches!(arg.kind(), TmKind::Bool(false)))
            {
                Tm::bool(false)
            } else if args
                .iter()
                .all(|arg| matches!(arg.kind(), TmKind::Bool(true)))
            {
                Tm::bool(true)
            } else {
                Tm::all(args)?
            }
        }
        TmKind::Eq(args) => {
            let args = args
                .iter()
                .map(|arg| normalize(arg, state, next))
                .collect::<Result<Vec<_>>>()?;
            // Decide only equality of builtin Boolean/natural literals. Unequal
            // syntax, free variables and opaque functions never mean false.
            if args.iter().all(|arg| matches!(arg.kind(), TmKind::Bool(_)))
                || args.iter().all(|arg| matches!(arg.kind(), TmKind::Nat(_)))
            {
                Tm::bool(args.iter().all(|arg| arg == &args[0]))
            } else {
                Tm::eq(args)?
            }
        }
        TmKind::Succ(arg) => {
            let arg = normalize(arg, state, next)?;
            if let TmKind::Nat(value) = arg.kind() {
                Tm::nat(bounded_add(
                    value,
                    &Nat::from(1u8),
                    state.limits.max_nat_bits,
                )?)
            } else {
                Tm::succ(arg)?
            }
        }
        TmKind::Cons { head, tail } => {
            let head = normalize(head, state, next)?;
            let tail = normalize(tail, state, next)?;
            if let TmKind::List { element, items } = tail.kind() {
                list_output(state, items.len().checked_add(1).ok_or(Error::Limit)?)?;
                let mut output = Vec::with_capacity(items.len() + 1);
                output.push(head.clone());
                output.extend(items.iter().cloned());
                Tm::list(element.clone(), output)?
            } else {
                Tm::cons(head, tail)?
            }
        }
        TmKind::Natrec { base, step, count } => {
            let base = normalize(base, state, next)?;
            let step = normalize(step, state, next)?;
            let count = normalize(count, state, next)?;
            if let TmKind::Nat(n) = count.kind() {
                if n.is_zero() {
                    base
                } else if let TmKind::Nat(b) = base.kind()
                    && step_saturating_pred(&step)
                {
                    let value = b.checked_sub(n).unwrap_or(Nat::ZERO);
                    if value.bits() > state.limits.max_nat_bits {
                        return Err(Error::Limit);
                    }
                    Tm::nat(value)
                } else if step_discards_accumulator(&step) {
                    // The exact successor equation drops its recursive argument;
                    // evaluating that argument would waste the entire recursion.
                    let predecessor = n
                        .checked_sub(&Nat::from(1u8))
                        .map_err(|error| invalid(error.to_string()))?;
                    if let TmKind::Lambda { var, body } = step.kind()
                        && body.free_vars().contains(var)
                        && predecessor.bits() > state.limits.max_nat_bits
                    {
                        return Err(Error::Limit);
                    }
                    let recurse = Tm::natrec(base, step.clone(), Tm::nat(predecessor.clone()))?;
                    normalize(
                        &Tm::app(Tm::app(step, Tm::nat(predecessor))?, recurse)?,
                        state,
                        next,
                    )?
                } else if let TmKind::Nat(b) = base.kind()
                    && let Some((a, offset)) = step_affine(&step, state, next)?
                {
                    Tm::nat(iterate_affine(
                        b,
                        &a,
                        &offset,
                        n,
                        state.limits.max_nat_bits,
                    )?)
                } else {
                    let count_value = usize::try_from(n).map_err(|_| Error::Limit)?;
                    if count_value > state.fuel
                        || count_value > state.limits.max_unaccelerated_recursions
                    {
                        return Err(Error::Limit);
                    }
                    let predecessor = n
                        .checked_sub(&Nat::from(1u8))
                        .map_err(|error| invalid(error.to_string()))?;
                    let recurse = Tm::natrec(base, step.clone(), Tm::nat(predecessor.clone()))?;
                    let application = Tm::app(Tm::app(step, Tm::nat(predecessor))?, recurse)?;
                    normalize(&application, state, next)?
                }
            } else if let TmKind::Succ(predecessor) = count.kind() {
                let recurse = Tm::natrec(base, step.clone(), predecessor.clone())?;
                let application = Tm::app(Tm::app(step, predecessor.clone())?, recurse)?;
                normalize(&application, state, next)?
            } else {
                Tm::natrec(base, step, count)?
            }
        }
        _ => term.clone(),
    })
}

// Beta/delta reduction at the function head does not enter lambda bodies or
// unselected branches. Every step is still a checked structural computation;
// no arithmetic name, CID or caller-supplied output participates.
fn normalize_head(term: &Tm, state: &mut ReductionState, depth: usize) -> Result<Tm> {
    work(state, depth)?;
    let next = depth + 1;
    match term.kind() {
        TmKind::Const {
            body: Some(body), ..
        }
        | TmKind::Scheme {
            body: Some(body), ..
        } => normalize_head(body, state, next),
        TmKind::App(function, argument) => {
            let function = normalize_head(function, state, next)?;
            if let TmKind::Lambda { var, body } = function.kind() {
                normalize_head(&body.substitute(var, argument)?, state, next)
            } else {
                Tm::app(function, argument.clone())
            }
        }
        TmKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let condition = normalize(condition, state, next)?;
            match condition.kind() {
                TmKind::Bool(true) => normalize_head(then_branch, state, next),
                TmKind::Bool(false) => normalize_head(else_branch, state, next),
                _ => Tm::if_then_else(condition, then_branch.clone(), else_branch.clone()),
            }
        }
        _ => Ok(term.clone()),
    }
}

fn list_output(state: &ReductionState, count: usize) -> Result<()> {
    if count > state.limits.max_list_elements {
        return Err(Error::Limit);
    }
    Ok(())
}

fn computed_length(count: usize, state: &ReductionState) -> Result<Tm> {
    let length = Nat::from(count);
    if length.bits() > state.limits.max_nat_bits {
        return Err(Error::Limit);
    }
    Ok(Tm::nat(length))
}

fn step_discards_accumulator(step: &Tm) -> bool {
    let TmKind::Lambda { body, .. } = step.kind() else {
        return false;
    };
    let TmKind::Lambda { var, body } = body.kind() else {
        return false;
    };
    !body.free_vars().contains(var)
}

// Exact structural predecessor iteration: r ↦ natrec 0 (λi. λs. i) r.
// This matches typed recursion syntax, including distinct inner binders, and
// never trusts a pred/sub symbol or CID. Its n-fold action is max(r - n, 0).
fn step_saturating_pred(step: &Tm) -> bool {
    let TmKind::Lambda {
        var: outer_index,
        body,
    } = step.kind()
    else {
        return false;
    };
    let TmKind::Lambda {
        var: accumulator,
        body,
    } = body.kind()
    else {
        return false;
    };
    if body.free_vars().contains(outer_index) {
        return false;
    }
    let TmKind::Natrec { base, step, count } = body.kind() else {
        return false;
    };
    if !matches!(base.kind(), TmKind::Nat(n) if n.is_zero())
        || !matches!(count.kind(), TmKind::Var(var) if var == accumulator)
    {
        return false;
    }
    let TmKind::Lambda { var: index, body } = step.kind() else {
        return false;
    };
    let TmKind::Lambda {
        var: inner_accumulator,
        body,
    } = body.kind()
    else {
        return false;
    };
    index != inner_accumulator && matches!(body.kind(), TmKind::Var(var) if var == index)
}

fn list_application(term: &Tm) -> Option<(ListOp, Ty, Option<Ty>, Vec<Tm>)> {
    let mut head = term;
    let mut args = vec![];
    while let TmKind::App(function, argument) = head.kind() {
        args.push(argument.clone());
        head = function;
    }
    args.reverse();
    let TmKind::ListOp {
        op,
        element,
        accumulator,
    } = head.kind()
    else {
        return None;
    };
    let arity = match op {
        ListOp::Len | ListOp::Flatten => 1,
        ListOp::At | ListOp::Cat => 2,
        ListOp::Foldl | ListOp::Foldr => 3,
    };
    (args.len() == arity).then(|| (*op, element.clone(), accumulator.clone(), args))
}

fn list_apply(op: ListOp, element: &Ty, accumulator: Option<&Ty>, args: &[Tm]) -> Result<Tm> {
    let mut result = Tm::list_op(op, element.clone(), accumulator.cloned())?;
    for arg in args {
        result = Tm::app(result, arg.clone())?;
    }
    Ok(result)
}

// These are the primitive finite-sequence recursion equations. Literal fast
// paths compute exactly those equations without allocating a cons proof tree.
fn list_step(term: &Tm, state: &mut ReductionState, depth: usize) -> Result<Option<Tm>> {
    let Some((op, element, accumulator, args)) = list_application(term) else {
        return Ok(None);
    };
    work(state, depth)?;
    let next = depth + 1;
    let result = match op {
        ListOp::Len => match args[0].kind() {
            TmKind::List { items, .. } => computed_length(items.len(), state)?,
            TmKind::Bytes { value, .. } => computed_length(value.len(), state)?,
            TmKind::Cons { tail, .. } => Tm::succ(list_apply(
                ListOp::Len,
                &element,
                None,
                std::slice::from_ref(tail),
            )?)?,
            _ => return Ok(None),
        },
        ListOp::At => {
            let TmKind::Nat(index) = args[1].kind() else {
                return Ok(None);
            };
            match args[0].kind() {
                TmKind::List { items, .. } => {
                    let index = usize::try_from(index)
                        .map_err(|_| invalid("list index is out of bounds"))?;
                    items
                        .get(index)
                        .cloned()
                        .ok_or_else(|| invalid("list index is out of bounds"))?
                }
                TmKind::Bytes { abs, value } => {
                    let index = usize::try_from(index)
                        .map_err(|_| invalid("byte index is out of bounds"))?;
                    let byte = value
                        .get(index)
                        .ok_or_else(|| invalid("byte index is out of bounds"))?;
                    Tm::app(abs.clone(), Tm::nat(*byte))?
                }
                TmKind::Cons { head, tail } => {
                    if index.is_zero() {
                        head.clone()
                    } else {
                        let predecessor = index
                            .checked_sub(&Nat::from(1u8))
                            .map_err(|e| invalid(e.to_string()))?;
                        list_apply(
                            ListOp::At,
                            &element,
                            None,
                            &[tail.clone(), Tm::nat(predecessor)],
                        )?
                    }
                }
                _ => return Ok(None),
            }
        }
        ListOp::Cat => match (args[0].kind(), args[1].kind()) {
            (TmKind::List { items: left, .. }, _) if left.is_empty() => args[1].clone(),
            (TmKind::Bytes { value, .. }, _) if value.is_empty() => args[1].clone(),
            (_, TmKind::List { items: right, .. })
                if right.is_empty()
                    && matches!(args[0].kind(), TmKind::List { .. } | TmKind::Bytes { .. }) =>
            {
                args[0].clone()
            }
            (
                TmKind::Bytes {
                    abs: a,
                    value: left,
                },
                TmKind::Bytes {
                    abs: b,
                    value: right,
                },
            ) if a == b => {
                let count = left.len().checked_add(right.len()).ok_or(Error::Limit)?;
                list_output(state, count)?;
                let mut output = Vec::with_capacity(count);
                output.extend_from_slice(left);
                output.extend_from_slice(right);
                Tm::packed_bytes(a.clone(), output.into())?
            }
            (TmKind::List { items: left, .. }, TmKind::List { items: right, .. }) => {
                let count = left.len().checked_add(right.len()).ok_or(Error::Limit)?;
                list_output(state, count)?;
                Tm::list(element.clone(), left.iter().chain(right).cloned().collect())?
            }
            (TmKind::Cons { head, tail }, _) => Tm::cons(
                head.clone(),
                list_apply(
                    ListOp::Cat,
                    &element,
                    None,
                    &[tail.clone(), args[1].clone()],
                )?,
            )?,
            (TmKind::List { items, .. }, _) => {
                list_output(state, items.len() - 1)?;
                let tail = Tm::list(element.clone(), items[1..].to_vec())?;
                Tm::cons(
                    items[0].clone(),
                    list_apply(ListOp::Cat, &element, None, &[tail, args[1].clone()])?,
                )?
            }
            (TmKind::Bytes { abs, value }, _) => {
                list_output(state, value.len() - 1)?;
                let head = Tm::app(abs.clone(), Tm::nat(value[0]))?;
                let tail = Tm::packed_bytes(abs.clone(), value.slice(1..))?;
                Tm::cons(
                    head,
                    list_apply(ListOp::Cat, &element, None, &[tail, args[1].clone()])?,
                )?
            }
            _ => return Ok(None),
        },
        ListOp::Flatten => {
            match args[0].kind() {
                TmKind::List { items, .. } if items.is_empty() => {
                    Tm::list(element.clone(), vec![])?
                }
                TmKind::List { items, .. }
                    if items
                        .iter()
                        .all(|item| matches!(item.kind(), TmKind::List { .. })) =>
                {
                    let count = items.iter().try_fold(0usize, |count, item| {
                        let TmKind::List { items, .. } = item.kind() else {
                            unreachable!()
                        };
                        count.checked_add(items.len()).ok_or(Error::Limit)
                    })?;
                    list_output(state, count)?;
                    let mut output = Vec::with_capacity(count);
                    for item in items {
                        work(state, next)?;
                        let TmKind::List { items, .. } = item.kind() else {
                            unreachable!()
                        };
                        output.extend(items.iter().cloned());
                    }
                    Tm::list(element.clone(), output)?
                }
                TmKind::List { items, .. }
                    if items
                        .iter()
                        .all(|item| matches!(item.kind(), TmKind::Bytes { .. })) =>
                {
                    let TmKind::Bytes { abs, .. } = items[0].kind() else {
                        unreachable!()
                    };
                    if !items.iter().all(|item| matches!(item.kind(), TmKind::Bytes { abs: other, .. } if other == abs)) { return Ok(None); }
                    let count = items.iter().try_fold(0usize, |count, item| {
                        let TmKind::Bytes { value, .. } = item.kind() else {
                            unreachable!()
                        };
                        count.checked_add(value.len()).ok_or(Error::Limit)
                    })?;
                    list_output(state, count)?;
                    let mut output = Vec::with_capacity(count);
                    for item in items {
                        work(state, next)?;
                        let TmKind::Bytes { value, .. } = item.kind() else {
                            unreachable!()
                        };
                        output.extend_from_slice(value);
                    }
                    Tm::packed_bytes(abs.clone(), output.into())?
                }
                TmKind::Cons { head, tail } => list_apply(
                    ListOp::Cat,
                    &element,
                    None,
                    &[
                        head.clone(),
                        list_apply(ListOp::Flatten, &element, None, std::slice::from_ref(tail))?,
                    ],
                )?,
                TmKind::List { items, .. } => {
                    list_output(state, items.len() - 1)?;
                    let tail = Tm::list(Ty::list(element.clone()), items[1..].to_vec())?;
                    list_apply(
                        ListOp::Cat,
                        &element,
                        None,
                        &[
                            items[0].clone(),
                            list_apply(ListOp::Flatten, &element, None, &[tail])?,
                        ],
                    )?
                }
                _ => return Ok(None),
            }
        }
        ListOp::Foldl | ListOp::Foldr => {
            let accumulator = accumulator.as_ref().expect("checked fold accumulator type");
            let apply = |acc: Tm, item: Tm| -> Result<Tm> {
                if op == ListOp::Foldl {
                    Tm::app(Tm::app(args[0].clone(), acc)?, item)
                } else {
                    Tm::app(Tm::app(args[0].clone(), item)?, acc)
                }
            };
            match args[2].kind() {
                TmKind::List { items, .. } => {
                    list_output(state, items.len())?;
                    let mut acc = args[1].clone();
                    if op == ListOp::Foldl {
                        for item in items {
                            work(state, next)?;
                            acc = normalize(&apply(acc, item.clone())?, state, next)?;
                        }
                    } else {
                        for item in items.iter().rev() {
                            work(state, next)?;
                            acc = normalize(&apply(acc, item.clone())?, state, next)?;
                        }
                    }
                    acc
                }
                TmKind::Bytes { abs, value } => {
                    list_output(state, value.len())?;
                    let mut acc = args[1].clone();
                    if op == ListOp::Foldl {
                        for byte in value {
                            work(state, next)?;
                            acc = normalize(
                                &apply(acc, Tm::app(abs.clone(), Tm::nat(*byte))?)?,
                                state,
                                next,
                            )?;
                        }
                    } else {
                        for byte in value.iter().rev() {
                            work(state, next)?;
                            acc = normalize(
                                &apply(acc, Tm::app(abs.clone(), Tm::nat(*byte))?)?,
                                state,
                                next,
                            )?;
                        }
                    }
                    acc
                }
                TmKind::Cons { head, tail } => {
                    if op == ListOp::Foldl {
                        list_apply(
                            op,
                            &element,
                            Some(accumulator),
                            &[
                                args[0].clone(),
                                apply(args[1].clone(), head.clone())?,
                                tail.clone(),
                            ],
                        )?
                    } else {
                        let recur = list_apply(
                            op,
                            &element,
                            Some(accumulator),
                            &[args[0].clone(), args[1].clone(), tail.clone()],
                        )?;
                        apply(recur, head.clone())?
                    }
                }
                _ => return Ok(None),
            }
        }
    };
    Ok(Some(result))
}

// Structural affine acceleration of primitive recursion. This matches exact
// typed lambda/recursor syntax; it never samples outputs or trusts names/CIDs.
fn step_affine(step: &Tm, state: &mut ReductionState, depth: usize) -> Result<Option<(Nat, Nat)>> {
    let TmKind::Lambda { var: index, body } = step.kind() else {
        return Ok(None);
    };
    let TmKind::Lambda {
        var: accumulator,
        body,
    } = body.kind()
    else {
        return Ok(None);
    };
    if body.free_vars().contains(index) {
        return Ok(None);
    }
    affine(body, accumulator, state, depth)
}

fn affine(
    term: &Tm,
    variable: &Var,
    state: &mut ReductionState,
    depth: usize,
) -> Result<Option<(Nat, Nat)>> {
    work(state, depth)?;
    let next = depth + 1;
    Ok(match term.kind() {
        TmKind::Var(var) if var == variable => Some((Nat::from(1u8), Nat::ZERO)),
        TmKind::Nat(value) => Some((Nat::ZERO, value.clone())),
        TmKind::Succ(arg) => affine(arg, variable, state, next)?
            .map(|(a, b)| {
                bounded_add(&b, &Nat::from(1u8), state.limits.max_nat_bits)
                    .map(|offset| (a, offset))
            })
            .transpose()?,
        TmKind::Natrec { base, step, count } => {
            let Some((step_a, step_b)) = step_affine(step, state, next)? else {
                return Ok(None);
            };
            let Some((base_a, base_b)) = affine(base, variable, state, next)? else {
                return Ok(None);
            };
            if step_a == Nat::from(1u8) {
                let Some((count_a, count_b)) = affine(count, variable, state, next)? else {
                    return Ok(None);
                };
                Some((
                    bounded_add(
                        &base_a,
                        &bounded_mul(&count_a, &step_b, state.limits.max_nat_bits)?,
                        state.limits.max_nat_bits,
                    )?,
                    bounded_add(
                        &base_b,
                        &bounded_mul(&count_b, &step_b, state.limits.max_nat_bits)?,
                        state.limits.max_nat_bits,
                    )?,
                ))
            } else if let TmKind::Nat(n) = count.kind() {
                let scale = iterate_affine(
                    &Nat::from(1u8),
                    &step_a,
                    &Nat::ZERO,
                    n,
                    state.limits.max_nat_bits,
                )?;
                let offset =
                    iterate_affine(&base_b, &step_a, &step_b, n, state.limits.max_nat_bits)?;
                Some((
                    bounded_mul(&base_a, &scale, state.limits.max_nat_bits)?,
                    offset,
                ))
            } else {
                None
            }
        }
        _ => None,
    })
}

fn iterate_affine(
    base: &Nat,
    multiplier: &Nat,
    increment: &Nat,
    count: &Nat,
    max_bits: u64,
) -> Result<Nat> {
    let one = Nat::from(1u8);
    if count.is_zero() {
        return Ok(base.clone());
    }
    if multiplier == &one {
        return bounded_add(base, &bounded_mul(count, increment, max_bits)?, max_bits);
    }
    if multiplier.is_zero() {
        return Ok(increment.clone());
    }
    let exponent = u32::try_from(count).map_err(|_| Error::Limit)?;
    // Bound output allocation before arbitrary-precision exponentiation.
    if multiplier
        .bits()
        .saturating_mul(u64::from(exponent))
        .saturating_add(base.bits().max(increment.bits()))
        > max_bits
    {
        return Err(Error::Limit);
    }
    let power = multiplier.pow(exponent);
    if increment.is_zero() {
        return bounded_mul(base, &power, max_bits);
    }
    let numerator = power
        .checked_sub(&one)
        .map_err(|error| invalid(error.to_string()))?;
    let denominator = multiplier
        .checked_sub(&one)
        .map_err(|error| invalid(error.to_string()))?;
    let (series, remainder) = numerator
        .div_rem(&denominator)
        .map_err(|error| invalid(error.to_string()))?;
    require(
        remainder.is_zero(),
        "geometric recursor quotient must be exact",
    )?;
    bounded_add(
        &bounded_mul(base, &power, max_bits)?,
        &bounded_mul(increment, &series, max_bits)?,
        max_bits,
    )
}

fn bounded_add(left: &Nat, right: &Nat, max_bits: u64) -> Result<Nat> {
    let estimate = left
        .bits()
        .max(right.bits())
        .saturating_add(u64::from(!left.is_zero() && !right.is_zero()));
    if estimate > max_bits {
        return Err(Error::Limit);
    }
    Ok(left + right)
}

fn bounded_mul(left: &Nat, right: &Nat, max_bits: u64) -> Result<Nat> {
    let estimate = if left.is_zero() || right.is_zero() {
        0
    } else {
        left.bits().saturating_add(right.bits())
    };
    if estimate > max_bits {
        return Err(Error::Limit);
    }
    Ok(left * right)
}
