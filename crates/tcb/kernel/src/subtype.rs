use covalence_cas_trait::Cas;

use crate::wire::{intern, object};
use crate::{Cid, Result, Thm, Tm, Ty, TyKind, Value, Var, invalid, require};

/// A conservatively defined nonempty subtype and its checked representation
/// laws. Descriptor and constant CIDs are syntax identities; the law theorems
/// exist only because [`define_subtype`] checked an actual nonemptiness proof.
#[derive(Clone, Debug)]
pub struct SubtypeDefinition {
    /// Acyclic descriptor CID. It depends on the predicate and witness term,
    /// never on an abs/rep record or on the particular proof of nonemptiness.
    pub cid: Cid,
    /// New nominal subtype identified by the descriptor.
    pub ty: Ty,
    /// Abstraction function `source -> subtype`.
    pub abs: Tm,
    /// Representation function `subtype -> source`.
    pub rep: Tm,
    /// Assumption-free `forall x. abs (rep x) = x`.
    pub abs_rep: Thm,
    /// Assumption-free `forall y. P y = (rep (abs y) = y)`.
    pub rep_abs: Thm,
}

/// Introduce a nonempty subtype from the checked closed theorem `|- P w`.
///
/// `P : A -> Bool` and `w : A` must be closed and fully monomorphic, including
/// internal binder types and transitive constant definition bodies.
/// Both laws are a conservative type-definition extension of the HOL basis.
/// In particular, representation after abstraction is the identity only on
/// values satisfying `P`; no unconditional `rep (abs y) = y` is issued.
/// The CAS authenticates bytes, and cannot replace the checked witness theorem.
pub fn define_subtype(
    cas: &dyn Cas,
    predicate: &Tm,
    witness_term: &Tm,
    witness: &Thm,
) -> Result<SubtypeDefinition> {
    let TyKind::Fun(source, result) = predicate.ty().kind() else {
        return Err(invalid("subtype predicate must have type A -> Bool"));
    };
    require(result == &Ty::bool(), "subtype predicate must return Bool")?;
    require(
        monomorphic(source),
        "subtype source type must be monomorphic",
    )?;
    require(
        predicate.free_vars().is_empty(),
        "subtype predicate must be closed",
    )?;
    require(
        witness_term.free_vars().is_empty(),
        "subtype witness term must be closed",
    )?;
    require(
        witness_term.ty() == source,
        "subtype witness has the wrong source type",
    )?;
    require(
        predicate.type_variables().is_empty() && witness_term.type_variables().is_empty(),
        "subtype predicate and witness syntax must be fully monomorphic",
    )?;
    require(
        witness.seq().lhs == Tm::truth(),
        "subtype witness theorem must be assumption-free",
    )?;
    require(
        witness.seq().rhs.free_vars().is_empty(),
        "subtype witness theorem must be closed",
    )?;
    require(
        witness.seq().rhs == Tm::app(predicate.clone(), witness_term.clone())?,
        "subtype theorem must prove the exact predicate witness instance",
    )?;

    // The descriptor precedes the nominal type and both declarations: no
    // record hashes a reference to its own identity or to its descendants.
    let cid = intern(
        cas,
        &object(
            "vc.cov.def#subtype",
            [
                ("source", source.value()),
                ("predicate", predicate.value()),
                ("witness", witness_term.value()),
            ],
        ),
    )?;
    let ty = Ty::constant(cid)?;
    let declaration = |role: &str, domain: Ty, codomain: Ty| -> Result<Tm> {
        let declaration_cid = intern(
            cas,
            &object(
                "vc.cov.def#decl",
                [
                    ("name", Value::String(format!("subtype:{cid}:{role}"))),
                    ("params", Value::Integer(0)),
                    ("ty", Ty::function(domain, codomain).value()),
                ],
            ),
        )?;
        Tm::constant(cas, declaration_cid)
    };
    let abs = declaration("abs", source.clone(), ty.clone())?;
    let rep = declaration("rep", ty.clone(), source.clone())?;

    // Closed predicates and constants make these pinned binder names fresh.
    let x = Var::new("x", ty.clone())?;
    let abs_rep = Thm::new(
        Tm::truth(),
        Tm::forall(
            x.clone(),
            Tm::eq(vec![
                Tm::app(abs.clone(), Tm::app(rep.clone(), x.term())?)?,
                x.term(),
            ])?,
        )?,
    )?;
    let y = Var::new("y", source.clone())?;
    let rep_abs = Thm::new(
        Tm::truth(),
        Tm::forall(
            y.clone(),
            Tm::eq(vec![
                Tm::app(predicate.clone(), y.term())?,
                Tm::eq(vec![
                    Tm::app(rep.clone(), Tm::app(abs.clone(), y.term())?)?,
                    y.term(),
                ])?,
            ])?,
        )?,
    )?;
    Ok(SubtypeDefinition {
        cid,
        ty,
        abs,
        rep,
        abs_rep,
        rep_abs,
    })
}

fn monomorphic(ty: &Ty) -> bool {
    match ty.kind() {
        TyKind::Var(_) => false,
        TyKind::Fun(domain, codomain) => monomorphic(domain) && monomorphic(codomain),
        TyKind::App { arguments, .. } => arguments.iter().all(monomorphic),
        _ => true,
    }
}
