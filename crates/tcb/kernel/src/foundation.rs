//! The fixed infinite type and the single, sealed axiom of infinity.
//!
//! This module admits one exact proposition, never a caller-supplied axiom.
//! Its authenticated descriptor and type descriptor remain explicit replay
//! dependencies. All later Nat construction belongs to untrusted proof writers.

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Codec, HashFn};

use crate::wire::{cid_value, object, read};
use crate::{Cid, Result, Thm, Tm, Ty, TypeOp, Value, Var, require};

/// Fixed address of the zero-arity Ind descriptor, pinned by canonical tests.
pub const IND_TYPE_CID: Cid<Bdasl> =
    Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\xb5\x87\x60\x85\xe7\x01\x9d\x5a\x44\xab\xa1\x77\x96\x32\x03\xb2\x2d\xa5\xe5\x20\x92\x38\xc5\xde\x00\x7c\xec\x5e\xd0\x97\x3a\x16");
/// Fixed address of the exact axiom descriptor, pinned by canonical tests.
pub const INFINITY_AXIOM_CID: Cid<Bdasl> =
    Cid::from_digest(Codec::Drisl, HashFn::Blake3, *b"\xf3\xea\xd3\x70\x17\x8f\x36\x1c\x5f\xd0\xae\x65\xfc\xca\x60\xfb\x5e\xae\x5d\x48\x40\x84\xd0\x09\x26\xef\xcd\xa1\x8f\x3c\x86\xc3");

/// Canonical descriptor of the inhabited infinite base type.
pub fn ind_descriptor() -> Value {
    object("vc.cov.typeOp#ind", [("arity", Value::Integer(0))])
}

impl TypeOp {
    /// The fixed zero-arity infinite type operator.
    pub fn ind() -> Self {
        Self::new(IND_TYPE_CID.into(), 0).expect("fixed zero-arity Ind operator")
    }
}

impl Ty {
    /// The authenticated foundation's infinite base type.
    pub fn ind() -> Self {
        Self::application(TypeOp::ind(), vec![]).expect("fixed Ind arity")
    }
}

fn implication(p: Tm, q: Tm) -> Result<Tm> {
    Tm::eq(vec![Tm::all(vec![p.clone(), q])?, p])
}

fn negation(p: Tm) -> Result<Tm> {
    implication(p, Tm::bool(false))
}

fn exists(var: Var, body: Tm) -> Result<Tm> {
    negation(Tm::forall(var, negation(body)?)?)
}

/// Exact statement: an injective Ind endomap with a point outside its image.
/// Existentials and implication use ordinary classical HOL Boolean syntax.
pub fn infinity_statement() -> Result<Tm> {
    let ind = Ty::ind();
    let f = Var::new("f", Ty::function(ind.clone(), ind.clone()))?;
    let x = Var::new("x", ind.clone())?;
    let y = Var::new("y", ind.clone())?;
    let z = Var::new("z", ind)?;
    let fx = Tm::app(f.term(), x.term())?;
    let fy = Tm::app(f.term(), y.term())?;
    let injective = Tm::forall(
        x.clone(),
        Tm::forall(
            y.clone(),
            implication(
                Tm::eq(vec![fx.clone(), fy])?,
                Tm::eq(vec![x.term(), y.term()])?,
            )?,
        )?,
    )?;
    let omitted = exists(
        z.clone(),
        Tm::forall(x, negation(Tm::eq(vec![fx, z.term()])?)?)?,
    )?;
    exists(f, Tm::all(vec![injective, omitted])?)
}

/// Authenticated semantic-basis descriptor, including the full exact statement.
pub fn infinity_axiom_value() -> Result<Value> {
    Ok(object(
        "vc.cov.axiom#infinity",
        [
            ("ind", cid_value(IND_TYPE_CID.into())),
            ("statement", infinity_statement()?.value()),
        ],
    ))
}

impl Thm {
    /// Admit only the pinned infinity axiom after authenticating both required
    /// descriptors. Hashes, data and statement/index CIDs alone grant no truth.
    pub fn infinity(cas: &dyn Cas, axiom: Cid) -> Result<Self> {
        require(
            axiom == INFINITY_AXIOM_CID.into(),
            "unrecognized infinity axiom",
        )?;
        let expected = infinity_axiom_value()?;
        require(
            read(cas, axiom)?.1 == expected,
            "infinity descriptor differs",
        )?;
        require(
            read(cas, IND_TYPE_CID.into())?.1 == ind_descriptor(),
            "Ind descriptor differs",
        )?;
        Self::new(Tm::truth(), infinity_statement()?)
    }
}
