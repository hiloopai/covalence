use covalence_cas_trait::Cas;
use covalence_lib_data::Symbol;

use crate::wire::{intern, object};
use crate::{Cid, Result, Thm, Tm, TmKind, Ty, TyKind, TypeOp, Value, Var, invalid, require};

/// A conservative HOL type definition, uniformly parameterized by every type
/// variable in its closed predicate, including hidden definition bodies.
///
/// Descriptor and declaration addresses authenticate syntax, not the laws.
/// The laws are produced only by checking an actual nonemptiness theorem.
#[derive(Clone, Debug)]
pub struct TypeDefinition {
    /// Nominal descriptor address, independent of the witness and its proof.
    pub cid: Cid,
    /// Opaque type constructor with the inferred arity.
    pub operator: TypeOp,
    /// Deterministically sorted predicate type variables.
    pub parameters: Vec<Symbol>,
    /// Constructor applied to its own parameter variables.
    pub ty: Ty,
    /// Closed predicate from the checked nonemptiness theorem.
    pub predicate: Tm,
    /// Polymorphic abstraction function `source -> new type`.
    pub abs: Tm,
    /// Polymorphic representation function `new type -> source`.
    pub rep: Tm,
    /// Assumption-free `forall x. abs (rep x) = x`.
    pub abs_rep: Thm,
    /// Assumption-free `forall y. P y = (rep (abs y) = y)`.
    pub rep_abs: Thm,
}

/// HOL's conservative type-definition rule from an assumption-free `|- P t`.
///
/// The predicate must be closed in term variables and have type `source -> Bool`.
/// The witness term may have free term variables and extra type variables: only
/// type variables of the predicate become constructor parameters. Predicate
/// syntax uses explicit schemes for polymorphic constants; legacy
/// fixed-CID constants in the predicate must be fully monomorphic. This admission
/// check does not apply to the witness term, which disappears from the laws.
/// The explicit `name` is part of nominal identity, rather than display-only
/// metadata. The same name and exact predicate syntax determine the same
/// descriptor regardless of the witness or proof history; another name determines
/// another nominal type.
///
/// Both representation laws are checked conservative-extension consequences.
/// Representation after abstraction fixes a source value exactly when the
/// predicate holds; it is not asserted to be an unconditional identity.
/// An arbitrary opaque constructor or an authenticated descriptor grants no law.
pub fn new_basic_type_definition(
    cas: &dyn Cas,
    name: &str,
    witness: &Thm,
) -> Result<TypeDefinition> {
    require(!name.is_empty(), "typedef nominal name must not be empty")?;
    require(
        witness.seq().lhs == Tm::truth(),
        "typedef witness theorem must be assumption-free",
    )?;
    let TmKind::App(predicate, witness_term) = witness.seq().rhs.kind() else {
        return Err(invalid(
            "typedef theorem must prove a predicate application",
        ));
    };
    let TyKind::Fun(source, result) = predicate.ty().kind() else {
        return Err(invalid("typedef predicate must have type source -> Bool"));
    };
    require(result == &Ty::bool(), "typedef predicate must return Bool")?;
    require(
        predicate.free_vars().is_empty(),
        "typedef predicate must be closed in term variables",
    )?;
    require(
        witness_term.ty() == source,
        "typedef witness has the wrong source type",
    )?;
    validate_uniform_symbols(predicate)?;
    let parameters = predicate.type_variables().into_iter().collect::<Vec<_>>();
    require(
        parameters.len() <= 1024,
        "typedef parameter arity exceeds 1024",
    )?;

    // The descriptor precedes its operator and declarations. Neither witness
    // names nor witness-only types can contaminate the new type's identity.
    let cid = intern(
        cas,
        &object(
            "vc.cov.def#typedef",
            [
                ("name", Value::String(name.into())),
                (
                    "params",
                    Value::List(
                        parameters
                            .iter()
                            .map(|name| Value::String(name.to_string()))
                            .collect(),
                    ),
                ),
                ("predicate", predicate.value()),
            ],
        ),
    )?;
    let operator = TypeOp::new(cid, parameters.len())?;
    let arguments = parameters
        .iter()
        .map(|name| Ty::variable(name.as_str()))
        .collect::<Result<Vec<_>>>()?;
    let ty = Ty::application(operator.clone(), arguments.clone())?;
    let declaration = |role: &str, domain: Ty, codomain: Ty| -> Result<Tm> {
        let declaration_cid = intern(
            cas,
            &Tm::scheme_declaration(
                &format!("typedef:{cid}:{role}"),
                &parameters,
                &Ty::function(domain, codomain),
            )?,
        )?;
        Tm::scheme(cas, declaration_cid, arguments.clone())
    };
    let abs = declaration("abs", source.clone(), ty.clone())?;
    let rep = declaration("rep", ty.clone(), source.clone())?;

    // Closed predicates and declaration schemes have no free term variables.
    // Their own bound names do not prevent these fixed outer binders being fresh.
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
    Ok(TypeDefinition {
        cid,
        operator,
        parameters,
        ty,
        predicate: predicate.clone(),
        abs,
        rep,
        abs_rep,
        rep_abs,
    })
}

// Legacy Const has a fixed identity and cannot uniformly change its type. A
// general typedef's predicate must support every instance of its parameters.
// Ordinary type variables are allowed everywhere; only these compatibility
// constants require the fully monomorphic check. Check P, never its witness.
fn validate_uniform_symbols(term: &Tm) -> Result<()> {
    match term.kind() {
        TmKind::Const { .. } => require(
            term.type_variables().is_empty(),
            "typedef polymorphic constants require an explicit scheme",
        ),
        TmKind::Scheme { body, .. } => match body {
            Some(body) => validate_uniform_symbols(body),
            None => Ok(()),
        },
        TmKind::List { items, .. } | TmKind::All(items) | TmKind::Eq(items) => {
            items.iter().try_for_each(validate_uniform_symbols)
        }
        TmKind::Bytes { abs, .. } => validate_uniform_symbols(abs),
        TmKind::Cons { head, tail } | TmKind::App(head, tail) => {
            validate_uniform_symbols(head)?;
            validate_uniform_symbols(tail)
        }
        TmKind::Forall { body, .. }
        | TmKind::Lambda { body, .. }
        | TmKind::Select { body, .. }
        | TmKind::Succ(body) => validate_uniform_symbols(body),
        TmKind::Natrec { base, step, count } => {
            validate_uniform_symbols(base)?;
            validate_uniform_symbols(step)?;
            validate_uniform_symbols(count)
        }
        TmKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            validate_uniform_symbols(condition)?;
            validate_uniform_symbols(then_branch)?;
            validate_uniform_symbols(else_branch)
        }
        TmKind::Bool(_) | TmKind::Nat(_) | TmKind::Var(_) | TmKind::ListOp { .. } => Ok(()),
    }
}
