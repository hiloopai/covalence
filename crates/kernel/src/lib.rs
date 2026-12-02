//! Certificate replay and an injected CAS facade around the stateless LCF TCB.
//!
//! Cache entries contain opaque theorems; membership in a map grants no logical
//! authority. Stored receipts and judgments are never accepted as premises.

#![deny(missing_docs)]

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Codec, Fact};
use covalence_lib_data::Bytes;
use covalence_tcb_kernel::ConstantCache;

mod foundation;
mod nat_evaluation;
mod totalized;
pub use covalence_tcb_kernel::foundation::{IND_TYPE_CID, INFINITY_AXIOM_CID};
pub use foundation::AdmissionPolicy;
pub use totalized::TotalSubtype;

pub use covalence_tcb_kernel::{
    CasError, Cid, CidError, DaslError, DecodeLimits, Definition, Error, JudgmentLimits, ListOp,
    Nat, ReductionLimits, Result, Sequent, SubtypeDefinition, Thm, Tm, TmKind, Ty, TyKind,
    TypeDefinition, TypeOp, Value, Var, new_basic_type_definition,
};

/// A reporting value, not an LCF theorem or an inference premise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// CID of the checked certificate.
    pub proof: Cid,
    /// Full inferred sequent with visible assumptions.
    pub judgment: Value,
}

/// Convenient stateful replay driver. Its store and dense cache are untrusted
/// bookkeeping; only the TCB can construct the cached theorem values.
///
/// A session also keeps a [`covalence_tcb_kernel::ConstantCache`] for the terms
/// it decodes. Constants that a refused certificate loaded stay cached, up to
/// the cache's bound on retained decoded nodes, and a cached constant is not
/// read from the store again.
pub struct KernelSession {
    cas: Arc<dyn Cas>,
    theorems: Vec<Thm>,
    checked: BTreeMap<Cid, usize>,
    limits: KernelLimits,
    admission: AdmissionPolicy,
    admission_checked: RefCell<BTreeSet<Cid>>,
    constants: RefCell<ConstantCache>,
}

/// Execution budgets for this untrusted replay driver. An exhausted budget is
/// an operation failure, never evidence for a proposition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelLimits {
    /// Bounds on typed syntax decoding and dependency loading.
    pub decode: DecodeLimits,
    /// Bounds on checked primitive computation.
    pub reduction: ReductionLimits,
    /// Bounds on the expanded judgment before materializing its reporting value.
    pub judgment: JudgmentLimits,
    /// Maximum recursive certificate depth (default 256).
    pub max_proof_depth: usize,
    /// Maximum uncached nodes visited per replay (default 100,000).
    pub max_proof_nodes: usize,
    /// Maximum authenticated block size before decoding (default 16 MiB).
    pub max_block_bytes: usize,
}

impl Default for KernelLimits {
    fn default() -> Self {
        Self {
            decode: DecodeLimits::default(),
            reduction: ReductionLimits::default(),
            judgment: JudgmentLimits::default(),
            max_proof_depth: 256,
            max_proof_nodes: 100_000,
            max_block_bytes: 16 * 1024 * 1024,
        }
    }
}

impl KernelSession {
    /// Inject an untrusted CAS and begin with no cached derivations.
    pub fn new(cas: Arc<dyn Cas>) -> Self {
        Self::with_limits(cas, KernelLimits::default())
    }
    /// Begin a session with explicit execution budgets and no checked cache.
    pub fn with_limits(cas: Arc<dyn Cas>, limits: KernelLimits) -> Self {
        Self {
            cas,
            theorems: vec![],
            checked: BTreeMap::new(),
            limits,
            admission: AdmissionPolicy::Full,
            admission_checked: RefCell::new(BTreeSet::new()),
            constants: RefCell::new(ConstantCache::new()),
        }
    }
    /// Current execution profile. It does not affect theorem meaning.
    pub fn limits(&self) -> KernelLimits {
        self.limits
    }
    /// Backend handle; mutating it cannot mint an opaque theorem.
    pub fn cas(&self) -> &Arc<dyn Cas> {
        &self.cas
    }
    /// Dense theorem count, for application-side bookkeeping only.
    pub fn checked_len(&self) -> usize {
        self.theorems.len()
    }
    /// An immutable theorem at a dense cache index. Its authority resides in
    /// the opaque value, not in this index or this session.
    pub fn cached_theorem(&self, index: usize) -> Option<&Thm> {
        self.theorems.get(index)
    }
    /// Store arbitrary data. It acquires no theorem authority.
    pub fn intern(&mut self, value: Value) -> Result<Cid> {
        covalence_tcb_kernel::intern(self.cas.as_ref(), &value)
    }
    /// Store an ATProto-style debugging value.
    pub fn intern_json(&mut self, json: &str) -> Result<Cid> {
        self.intern(Value::from_json(json)?)
    }
    /// Check and store a closed term definition, returning its conservative identity.
    pub fn define(&mut self, body: Value) -> Result<Cid> {
        self.admit(&body)?;
        if tag(&body).is_ok_and(|tag| tag == "vc.cov.def#schemeTerm") {
            let fields = record(&body, "vc.cov.def#schemeTerm", &["params", "body"])?;
            let parameters = list(field(fields, "params")?)?
                .iter()
                .map(|value| {
                    let Value::String(name) = value else {
                        return Err(invalid("scheme parameters must be text"));
                    };
                    Ok(covalence_lib_data::Symbol::from(name.as_str()))
                })
                .collect::<Result<Vec<_>>>()?;
            let term = self.term(field(fields, "body")?)?;
            let value = Tm::scheme_definition(&parameters, &term)?;
            return self.intern(value);
        }
        let body = Tm::decode_with_limits(self.cas.as_ref(), &body, self.limits.decode)?;
        Ok(covalence_tcb_kernel::define(self.cas.as_ref(), &body)?.cid)
    }
    /// Define a closed term from its debugging JSON body.
    pub fn define_json(&mut self, json: &str) -> Result<Cid> {
        self.define(Value::from_json(json)?)
    }
    /// Conservatively introduce a parameterized nominal type from a replayed
    /// assumption-free theorem `P t`. The TCB infers the closed predicate,
    /// source type and ordered parameters; the witness may contain free variables.
    /// Returned laws are checked values, while their descriptor remains data.
    pub fn new_basic_type_definition(
        &mut self,
        name: &str,
        nonemptiness: &Cid,
    ) -> Result<TypeDefinition> {
        let witness = self.theorem(nonemptiness)?;
        covalence_tcb_kernel::new_basic_type_definition(self.cas.as_ref(), name, &witness)
    }
    /// Decode immutable typed syntax through this session's injected store.
    pub fn term(&self, value: &Value) -> Result<Tm> {
        self.admit(value)?;
        Tm::decode_with_cache(
            self.cas.as_ref(),
            value,
            self.limits.decode,
            &mut self.constants.borrow_mut(),
        )
    }
    /// Import authenticated canonical DRISL data, without checking a proof.
    pub fn insert_block(&mut self, cid: Cid, bytes: impl Into<Bytes>) -> Result<()> {
        let claim: Cid<Bdasl> = cid.try_into()?;
        require(cid.codec() == Codec::Drisl.code(), "expected a DRISL CID")?;
        let fact = Fact::new(claim, bytes.into())?;
        if fact.bytes().len() > self.limits.max_block_bytes {
            return Err(Error::Limit);
        }
        let value = Value::from_fact(&fact)?;
        require(
            value.encode()?.as_slice() == fact.bytes().as_ref(),
            "block is not canonical DRISL",
        )?;
        require(
            self.cas.put_fact(fact.widen())?.same_multihash(&cid),
            "store returned a different content key",
        )
    }
    /// Read owned authenticated bytes.
    pub fn block(&self, cid: &Cid) -> Result<Bytes> {
        Ok(covalence_tcb_kernel::read_with_limit(
            self.cas.as_ref(),
            *cid,
            self.limits.max_block_bytes,
        )?
        .0)
    }
    /// Store and check a certificate. Failed steps remain untrusted data.
    pub fn submit(&mut self, proof: Value) -> Result<Receipt> {
        let cid = self.intern(proof)?;
        self.replay(&cid)
    }
    /// Submit a JSON debugging certificate.
    pub fn submit_json(&mut self, json: &str) -> Result<Receipt> {
        self.submit(Value::from_json(json)?)
    }
    /// Replay a certificate DAG and report the full inferred sequent.
    pub fn replay(&mut self, proof: &Cid) -> Result<Receipt> {
        let theorem = self.theorem(proof)?;
        // Within these limits the judgment always encodes; see `check_limits`.
        let judgment = theorem.seq().value_with_limits(self.limits.judgment)?;
        Ok(Receipt {
            proof: *proof,
            judgment,
        })
    }
    /// Retrieve a theorem by checked replay. Reporting data never populates this cache.
    pub fn theorem(&mut self, proof: &Cid) -> Result<Thm> {
        if let Some(index) = self.checked.get(proof) {
            return Ok(self.theorems[*index].clone());
        }
        // Schedule authenticated premise certificates iteratively. Checking a
        // step then sees already checked premises, so certificate depth does
        // not consume the native thread stack. The same explicit depth/node
        // budgets and sealed inference checks still apply.
        let order = self.proof_order(*proof)?;
        for cid in order {
            let mut one = 1;
            self.derive(cid, &mut BTreeSet::new(), 0, &mut one)?;
        }
        let mut remaining = self.limits.max_proof_nodes;
        self.derive(*proof, &mut BTreeSet::new(), 0, &mut remaining)
    }
    fn proof_order(&self, root: Cid) -> Result<Vec<Cid>> {
        let mut stack = vec![(root, 0, false)];
        let mut active = BTreeSet::new();
        let mut complete = BTreeSet::new();
        let mut remaining = self.limits.max_proof_nodes;
        let mut order = Vec::new();
        while let Some((cid, depth, finish)) = stack.pop() {
            if finish {
                active.remove(&cid);
                complete.insert(cid);
                order.push(cid);
                continue;
            }
            if self.checked.contains_key(&cid) || complete.contains(&cid) {
                continue;
            }
            if depth >= self.limits.max_proof_depth {
                return Err(Error::Depth);
            }
            remaining = remaining.checked_sub(1).ok_or(Error::Limit)?;
            require(active.insert(cid), "cyclic proof references")?;
            let value = self.value(cid)?;
            let premises = proof_premises(&value)?;
            stack.push((cid, depth, true));
            stack.extend(
                premises
                    .into_iter()
                    .rev()
                    .map(|premise| (premise, depth + 1, false)),
            );
        }
        Ok(order)
    }
    fn value(&self, cid: Cid) -> Result<Value> {
        Ok(covalence_tcb_kernel::read_with_limit(
            self.cas.as_ref(),
            cid,
            self.limits.max_block_bytes,
        )?
        .1)
    }
    fn derive(
        &mut self,
        cid: Cid,
        visiting: &mut BTreeSet<Cid>,
        depth: usize,
        remaining: &mut usize,
    ) -> Result<Thm> {
        if let Some(index) = self.checked.get(&cid) {
            return Ok(self.theorems[*index].clone());
        }
        if depth >= self.limits.max_proof_depth {
            return Err(Error::Depth);
        }
        *remaining = remaining.checked_sub(1).ok_or(Error::Limit)?;
        require(visiting.insert(cid), "cyclic proof references")?;
        let result = self.check_step(cid, visiting, depth + 1, remaining);
        visiting.remove(&cid);
        if let Ok(theorem) = &result {
            // Equivalent to materializing and encoding the judgment, which
            // only the reported root needs.
            theorem.seq().check_limits(self.limits.judgment)?;
            self.checked.insert(cid, self.theorems.len());
            self.theorems.push(theorem.clone());
        }
        result
    }
    fn assumptions(&self, fields: &BTreeMap<String, Value>) -> Result<Option<Tm>> {
        fields.get("lhs").map(|value| self.term(value)).transpose()
    }
    fn variable(&self, value: &Value) -> Result<Var> {
        let term = self.term(value)?;
        let TmKind::Var(var) = term.kind() else {
            return Err(invalid("rule needs a typed named variable"));
        };
        Ok(var.clone())
    }
    fn check_step(
        &mut self,
        cid: Cid,
        visiting: &mut BTreeSet<Cid>,
        depth: usize,
        remaining: &mut usize,
    ) -> Result<Thm> {
        let value = self.value(cid)?;
        self.admit(&value)?;
        let name = tag(&value)?;
        match name {
            "vc.cov.proof#infinity" => {
                let fields = record(&value, name, &["axiom"])?;
                Thm::infinity(self.cas.as_ref(), link(field(fields, "axiom")?)?)
            }
            "vc.cov.proof#defIntro" => {
                let fields = record(&value, name, &["body", "params"])?;
                let parameters = list(field(fields, "params")?)?
                    .iter()
                    .map(|value| match value {
                        Value::String(name) => Ok(covalence_lib_data::Symbol::from(name.as_str())),
                        _ => Err(invalid("definition parameters must be text")),
                    })
                    .collect::<Result<Vec<_>>>()?;
                let body = self.term(field(fields, "body")?)?;
                let declaration = Tm::scheme_definition(&parameters, &body)?;
                let definition = self.intern(declaration)?;
                let arguments = parameters
                    .iter()
                    .map(|name| Ty::variable(name.as_str()))
                    .collect::<Result<Vec<_>>>()?;
                let constant = Tm::scheme(self.cas.as_ref(), definition, arguments)?;
                Thm::delta(&constant, None)
            }
            "vc.cov.proof#listInd" => {
                let fields = record(
                    &value,
                    name,
                    &["var", "head", "tail", "predicate", "base", "step"],
                )?;
                let base =
                    self.derive(link(field(fields, "base")?)?, visiting, depth, remaining)?;
                let step =
                    self.derive(link(field(fields, "step")?)?, visiting, depth, remaining)?;
                Thm::list_induct(
                    &self.variable(field(fields, "var")?)?,
                    &self.variable(field(fields, "head")?)?,
                    &self.variable(field(fields, "tail")?)?,
                    &self.term(field(fields, "predicate")?)?,
                    &base,
                    &step,
                )
            }
            "vc.cov.proof#natInd" => {
                let fields = record(&value, name, &["var", "index", "predicate", "base", "step"])?;
                let base =
                    self.derive(link(field(fields, "base")?)?, visiting, depth, remaining)?;
                let step =
                    self.derive(link(field(fields, "step")?)?, visiting, depth, remaining)?;
                Thm::nat_induct(
                    &self.variable(field(fields, "var")?)?,
                    &self.variable(field(fields, "index")?)?,
                    &self.term(field(fields, "predicate")?)?,
                    &base,
                    &step,
                )
            }
            "vc.cov.proof#typedefAbsRep" | "vc.cov.proof#typedefRepAbs" => {
                let fields = record(&value, name, &["name", "premise"])?;
                let Value::String(declaration) = field(fields, "name")? else {
                    return Err(invalid("typedef declaration name must be text"));
                };
                let witness =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                let definition = covalence_tcb_kernel::new_basic_type_definition(
                    self.cas.as_ref(),
                    declaration,
                    &witness,
                )?;
                if name == "vc.cov.proof#typedefAbsRep" {
                    Ok(definition.abs_rep)
                } else {
                    Ok(definition.rep_abs)
                }
            }
            "vc.cov.proof#subtypeAbsRep" | "vc.cov.proof#subtypeRepAbs" => {
                let fields = record(&value, name, &["premise", "predicate", "witness"])?;
                let witness =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                let subtype = covalence_tcb_kernel::define_subtype(
                    self.cas.as_ref(),
                    &self.term(field(fields, "predicate")?)?,
                    &self.term(field(fields, "witness")?)?,
                    &witness,
                )?;
                if name == "vc.cov.proof#subtypeAbsRep" {
                    Ok(subtype.abs_rep)
                } else {
                    Ok(subtype.rep_abs)
                }
            }
            "vc.cov.proof#truth" => {
                let fields = record(&value, name, &["lhs"])?;
                Thm::truth(self.assumptions(fields)?.as_ref())
            }
            "vc.cov.proof#weaken" => {
                let fields = record(&value, name, &["premise", "assumption"])?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                premise.weaken(&self.term(field(fields, "assumption")?)?)
            }
            "vc.cov.proof#eqMp" => {
                let fields = record(&value, name, &["equation", "premise"])?;
                let equation = self.derive(
                    link(field(fields, "equation")?)?,
                    visiting,
                    depth,
                    remaining,
                )?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                equation.eq_mp(&premise)
            }
            "vc.cov.proof#deductAntisym" => {
                let fields = record(&value, name, &["left", "right"])?;
                let left =
                    self.derive(link(field(fields, "left")?)?, visiting, depth, remaining)?;
                let right =
                    self.derive(link(field(fields, "right")?)?, visiting, depth, remaining)?;
                Thm::deduct_antisym(&left, &right)
            }
            "vc.cov.proof#boolCases" => {
                let fields = record(&value, name, &["var", "term", "whenTrue", "whenFalse"])?;
                let when_true = self.derive(
                    link(field(fields, "whenTrue")?)?,
                    visiting,
                    depth,
                    remaining,
                )?;
                let when_false = self.derive(
                    link(field(fields, "whenFalse")?)?,
                    visiting,
                    depth,
                    remaining,
                )?;
                Thm::bool_cases(
                    &self.variable(field(fields, "var")?)?,
                    &self.term(field(fields, "term")?)?,
                    &when_true,
                    &when_false,
                )
            }
            "vc.cov.proof#typeInst" => {
                let fields = record(&value, name, &["premise", "types"])?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                let Value::Map(types) = field(fields, "types")? else {
                    return Err(invalid("type instantiation needs a map"));
                };
                let types = types
                    .iter()
                    .map(|(name, value)| {
                        Ok((
                            name.clone(),
                            Ty::decode_with_limits(self.cas.as_ref(), value, self.limits.decode)?,
                        ))
                    })
                    .collect::<Result<_>>()?;
                premise.instantiate_types(&types)
            }
            "vc.cov.proof#appCong" => {
                let fields = record(&value, name, &["function", "argument"])?;
                let function = self.derive(
                    link(field(fields, "function")?)?,
                    visiting,
                    depth,
                    remaining,
                )?;
                let argument = self.derive(
                    link(field(fields, "argument")?)?,
                    visiting,
                    depth,
                    remaining,
                )?;
                function.app_cong(&argument)
            }
            "vc.cov.proof#lambdaCong" | "vc.cov.proof#funExt" => {
                let fields = record(&value, name, &["premise", "var"])?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                let var = self.variable(field(fields, "var")?)?;
                if name == "vc.cov.proof#lambdaCong" {
                    premise.lambda_cong(var)
                } else {
                    premise.fun_ext(&var)
                }
            }
            "vc.cov.proof#choose" => {
                let fields = record(&value, name, &["premise", "var", "body", "witness"])?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                premise.choose(
                    &self.variable(field(fields, "var")?)?,
                    &self.term(field(fields, "body")?)?,
                    &self.term(field(fields, "witness")?)?,
                )
            }
            "vc.cov.proof#id" => {
                let fields = record(&value, name, &["term"])?;
                Thm::id(self.term(field(fields, "term")?)?)
            }
            "vc.cov.proof#eqRefl" => {
                let fields = record(&value, name, &["term", "lhs"])?;
                Thm::refl(
                    &self.term(field(fields, "term")?)?,
                    self.assumptions(fields)?.as_ref(),
                )
            }
            "vc.cov.proof#allElim" => {
                let fields = record(&value, name, &["premise", "index"])?;
                self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?
                    .all_elim(index(field(fields, "index")?)?)
            }
            "vc.cov.proof#allIntro" => {
                let fields = record(&value, name, &["premises"])?;
                let mut premises = vec![];
                for premise in list(field(fields, "premises")?)? {
                    premises.push(self.derive(link(premise)?, visiting, depth, remaining)?);
                }
                Thm::all_intro(&premises)
            }
            "vc.cov.proof#forallElim" => {
                let fields = record(&value, name, &["premise", "arg"])?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                premise.forall_elim(&self.term(field(fields, "arg")?)?)
            }
            "vc.cov.proof#forallIntro" => {
                let fields = record(&value, name, &["premise", "var"])?;
                let premise =
                    self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?;
                let variable = self.term(field(fields, "var")?)?;
                let TmKind::Var(var) = variable.kind() else {
                    return Err(invalid("universal introduction needs a variable"));
                };
                premise.forall_intro(var.clone())
            }
            "vc.cov.proof#eqSymm" => {
                let fields = record(&value, name, &["premise"])?;
                self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?
                    .symm()
            }
            "vc.cov.proof#eqSelect" => {
                let fields = record(&value, name, &["premise", "left", "right"])?;
                self.derive(link(field(fields, "premise")?)?, visiting, depth, remaining)?
                    .eq_select(
                        index(field(fields, "left")?)?,
                        index(field(fields, "right")?)?,
                    )
            }
            "vc.cov.proof#eqTrans" => {
                let fields = record(&value, name, &["left", "right"])?;
                let left =
                    self.derive(link(field(fields, "left")?)?, visiting, depth, remaining)?;
                let right =
                    self.derive(link(field(fields, "right")?)?, visiting, depth, remaining)?;
                left.trans(&right)
            }
            "vc.cov.proof#eqRewrite" => {
                let fields = record(&value, name, &["equation", "term", "path"])?;
                let equation = self.derive(
                    link(field(fields, "equation")?)?,
                    visiting,
                    depth,
                    remaining,
                )?;
                equation.rewrite(
                    &self.term(field(fields, "term")?)?,
                    list(field(fields, "path")?)?,
                )
            }
            "vc.cov.proof#natReduce"
            | "vc.cov.proof#termReduce"
            | "vc.cov.proof#beta"
            | "vc.cov.proof#betaReduce"
            | "vc.cov.proof#natrecReduce"
            | "vc.cov.proof#listReduce"
            | "vc.cov.proof#packedExpand"
            | "vc.cov.proof#defElim" => {
                let fields = record(&value, name, &["term", "lhs"])?;
                let term = self.term(field(fields, "term")?)?;
                let lhs = self.assumptions(fields)?;
                if name == "vc.cov.proof#natReduce" {
                    require(
                        term.ty() == &Ty::nat(),
                        "natural reduction term must have type Nat",
                    )?;
                }
                match name {
                    "vc.cov.proof#natReduce" => {
                        Thm::reduce_with_limits(&term, lhs.as_ref(), self.limits.reduction)
                    }
                    "vc.cov.proof#termReduce" => {
                        Thm::reduce_with_limits(&term, lhs.as_ref(), self.limits.reduction)
                    }
                    "vc.cov.proof#beta" | "vc.cov.proof#betaReduce" => {
                        Thm::beta(&term, lhs.as_ref())
                    }
                    "vc.cov.proof#natrecReduce" => Thm::natrec_reduce(&term, lhs.as_ref()),
                    "vc.cov.proof#listReduce" => {
                        Thm::list_reduce_with_limits(&term, lhs.as_ref(), self.limits.reduction)
                    }
                    "vc.cov.proof#packedExpand" => {
                        Thm::packed_expand(&term, lhs.as_ref(), self.limits.reduction)
                    }
                    _ => Thm::delta(&term, lhs.as_ref()),
                }
            }
            _ => Err(invalid(format!("unsupported proof record {name}"))),
        }
    }
}

// Only the certificate fields consumed as inference premises are scheduled.
// Term/type/definition links remain authenticated by checked syntax decoding;
// metadata and reporting values can never become premise theorems.
fn proof_premises(value: &Value) -> Result<Vec<Cid>> {
    let name = tag(value)?;
    let Value::Map(fields) = value else {
        unreachable!("tag checked map")
    };
    let keys: &[&str] = match name {
        "vc.cov.proof#listInd" | "vc.cov.proof#natInd" => &["base", "step"],
        "vc.cov.proof#eqMp" => &["equation", "premise"],
        "vc.cov.proof#deductAntisym" | "vc.cov.proof#eqTrans" => &["left", "right"],
        "vc.cov.proof#boolCases" => &["whenTrue", "whenFalse"],
        "vc.cov.proof#appCong" => &["function", "argument"],
        "vc.cov.proof#eqRewrite" => &["equation"],
        "vc.cov.proof#typedefAbsRep"
        | "vc.cov.proof#typedefRepAbs"
        | "vc.cov.proof#subtypeAbsRep"
        | "vc.cov.proof#subtypeRepAbs"
        | "vc.cov.proof#weaken"
        | "vc.cov.proof#typeInst"
        | "vc.cov.proof#lambdaCong"
        | "vc.cov.proof#funExt"
        | "vc.cov.proof#choose"
        | "vc.cov.proof#allElim"
        | "vc.cov.proof#forallElim"
        | "vc.cov.proof#forallIntro"
        | "vc.cov.proof#eqSymm"
        | "vc.cov.proof#eqSelect" => &["premise"],
        "vc.cov.proof#allIntro" => {
            return list(field(fields, "premises")?)?.iter().map(link).collect();
        }
        _ => &[],
    };
    keys.iter().map(|key| link(field(fields, key)?)).collect()
}

fn tag(value: &Value) -> Result<&str> {
    match value {
        Value::Map(map) => match map.get("$type") {
            Some(Value::String(tag)) => Ok(tag),
            _ => Err(invalid("record needs a text $type")),
        },
        _ => Err(invalid("expected a record")),
    }
}

fn record<'a>(
    value: &'a Value,
    expected: &str,
    allowed: &[&str],
) -> Result<&'a BTreeMap<String, Value>> {
    require(tag(value)? == expected, format!("expected {expected}"))?;
    let Value::Map(fields) = value else {
        unreachable!("tag checked the map")
    };
    require(
        fields
            .keys()
            .all(|key| key == "$type" || key == "meta" || allowed.contains(&key.as_str())),
        "record has an unknown field",
    )?;
    Ok(fields)
}

fn field<'a>(fields: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value> {
    fields
        .get(key)
        .ok_or_else(|| invalid(format!("missing field {key}")))
}

fn list(value: &Value) -> Result<&[Value]> {
    match value {
        Value::List(values) => Ok(values),
        _ => Err(invalid("expected a list")),
    }
}

fn link(value: &Value) -> Result<Cid> {
    match value {
        Value::Link(cid) if cid.codec() == Codec::Drisl.code() => Ok((*cid).into()),
        _ => Err(invalid("expected a DRISL CID link")),
    }
}

fn index(value: &Value) -> Result<usize> {
    match value {
        Value::Integer(index) => usize::try_from(*index)
            .map_err(|_| invalid("index must be a nonnegative machine integer")),
        _ => Err(invalid("expected an integer index")),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid {
        message: message.into(),
    }
}
fn require(condition: bool, message: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}
