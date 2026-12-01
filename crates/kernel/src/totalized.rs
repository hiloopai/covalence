//! Native convenience over the untrusted, shared HOL certificate writer.
//! There is no totalized-subtype inference rule: every law replays ordinary
//! choice, Boolean reasoning, and the existing conservative typedef rule.

use std::collections::BTreeMap;

use covalence_math_hol::Hol;

use crate::{
    Error, KernelSession, Receipt, Result, Tm, Ty, TyKind, TypeDefinition, Value, field, invalid,
    record, require,
};

/// A totalized type's checked metadata and independently replayed receipts.
/// Receipts and descriptor CIDs are reporting data; theorem authority remains
/// in the sealed values produced by ordinary checked inference.
#[derive(Clone, Debug)]
pub struct TotalSubtype {
    /// Inferred nominal type, constructor parameters, and abstraction/representation.
    pub definition: TypeDefinition,
    /// Exact assumption-free `T_P (epsilon P)` certificate and full judgment.
    pub nonempty: Receipt,
    /// Ordinary quantified `abs(rep a)=a` law.
    pub abs_rep: Receipt,
    /// Ordinary quantified membership/fixed-point characteristic law.
    pub rep_abs: Receipt,
    /// Named derived projection/image/empty/inhabited/pointwise laws, all replayed.
    pub laws: BTreeMap<String, Receipt>,
}

impl KernelSession {
    /// Totalize a closed typed predicate without caller-supplied evidence or
    /// an emptiness decision. The representation type and all constructor
    /// parameters are inferred from checked syntax; no duplicate source field
    /// is accepted by this native interface.
    ///
    /// `T_P(x)=P(x) or not(exists y.P(y))`. This defines a new nominal type;
    /// it does not replace an ordinary P-subtype or preserve that subtype's CID.
    /// Polymorphic predicate constants retain the ordinary explicit-scheme
    /// admission condition. Every result is ordinary replayable evidence.
    pub fn total_subtype(&mut self, name: &str, predicate: &Tm) -> Result<TotalSubtype> {
        require(!name.is_empty(), "totalized nominal name must not be empty")?;
        let TyKind::Fun(source, result) = predicate.ty().kind() else {
            return Err(invalid("totalized predicate must have type source -> Bool"));
        };
        require(
            result == &Ty::bool(),
            "totalized predicate must return Bool",
        )?;
        require(
            predicate.free_vars().is_empty(),
            "totalized predicate must be closed in term variables",
        )?;
        let source_syntax = syntax(&source.value())?;
        let predicate_syntax = syntax(&predicate.value())?;
        let proofs = {
            let mut infer = |certificate: &str| {
                self.submit_json(certificate)
                    .map(|receipt| receipt.proof.to_string())
            };
            Hol::new(&mut infer).total_subtype(name, &predicate_syntax, &source_syntax)?
        };
        let nonempty = self.replay(&proofs.nonempty.proof.parse()?)?;
        let definition = self.new_basic_type_definition(name, &nonempty.proof)?;
        let abs_rep = self.replay(&proofs.ordinary.abs_rep.parse()?)?;
        let rep_abs = self.replay(&proofs.ordinary.rep_abs.parse()?)?;
        // This checks reporting consistency; it never creates a theorem from
        // the comparison or from a receipt's claimed judgment.
        require(
            abs_rep.judgment == definition.abs_rep.seq().value()
                && rep_abs.judgment == definition.rep_abs.seq().value(),
            "totalized law receipts disagree with their checked definition",
        )?;
        let ty = syntax(&definition.ty.value())?;
        let abs = syntax(&definition.abs.value())?;
        let rep = syntax(&definition.rep.value())?;
        let derived = {
            let mut infer = |certificate: &str| {
                self.submit_json(certificate)
                    .map(|receipt| receipt.proof.to_string())
            };
            Hol::new(&mut infer).total_subtype_laws(&proofs, &source_syntax, &ty, &abs, &rep)?
        };
        let mut laws = BTreeMap::new();
        for (name, proof) in derived.named() {
            let receipt = self.replay(&proof.parse()?)?;
            require(
                laws.insert(name.to_owned(), receipt).is_none(),
                "duplicate totalized law name",
            )?;
        }
        Ok(TotalSubtype {
            definition,
            nonempty,
            abs_rep,
            rep_abs,
            laws,
        })
    }

    /// Convenience debugging request with exactly `name` and `predicate`, and
    /// no proof, source type, parameter, or claimed law field:
    /// `{"$type":"vc.cov.request#totalSubtype","name":"T","predicate":...}`.
    /// This request is an untrusted procedure invocation, not a proof tag.
    pub fn total_subtype_json(&mut self, request: &str) -> Result<TotalSubtype> {
        if request.len() > self.limits().max_block_bytes {
            return Err(Error::Limit);
        }
        let request = Value::from_json(request)?;
        let fields = record(
            &request,
            "vc.cov.request#totalSubtype",
            &["name", "predicate"],
        )?;
        let Value::String(name) = field(fields, "name")? else {
            return Err(invalid("totalized nominal name must be text"));
        };
        let predicate = self.term(field(fields, "predicate")?)?;
        self.total_subtype(name, &predicate)
    }
}

fn syntax(value: &Value) -> Result<serde_json::Value> {
    serde_json::from_str(&value.to_json()?)
        .map_err(|error| invalid(format!("invalid canonical syntax JSON: {error}")))
}
