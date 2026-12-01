//! Bounded, untrusted conversion planning by exact ordinary definition CID.
//!
//! Dispatch also checks the new nominal Nat, explicit constant instance types,
//! and the exact unary zero/successor representation. Counters choose ordinary
//! law-specialization/congruence/transitivity certificates; they authenticate
//! no equation. Replay requires no conversion registry or machine evaluator.

use super::arithmetic::{self, ConversionLaws};
use super::proof::{Proof, Writer};
use crate::Hol;
use serde_json::Value;

/// Addresses claimed to prove four assumption-free universal constructor laws.
/// A receiving kernel must replay and compare their complete sequents; neither
/// these strings nor the planner's bookkeeping establish the claimed laws.
#[derive(Clone, Debug)]
pub struct ConversionCertificates {
    pub add_zero_right: String,
    pub add_succ_right: String,
    pub mul_zero_right: String,
    pub mul_succ_right: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    Add,
    Mul,
}

/// A syntactically validated request; constructing one grants no theorem.
#[derive(Clone, Debug)]
pub struct ConversionPlan {
    source: Value,
    operator: Operator,
    left: usize,
    right: usize,
    result: usize,
}

/// An untrusted conversion result. Authenticate and replay `proof` before use.
#[derive(Clone, Debug)]
pub struct Conversion {
    pub proof: String,
    pub source: Value,
    pub result: Value,
}

/// Decode only exact, typed unary constructor syntax for the new Nat.
/// Packed bytes and the primitive Nat literal domain have no interpretation here.
pub fn constructor_number(term: &Value, maximum: usize) -> Option<usize> {
    let zero = super::zero();
    let successor = super::successor();
    let ty = super::nat_type();
    let mut current = term;
    let mut number = 0usize;
    while current != &zero {
        let fields = current.as_object()?;
        if fields.len() != 4
            || current["$type"] != "vc.cov.tm#app"
            || current["fn"] != successor
            || current["ty"] != ty
        {
            return None;
        }
        number = number.checked_add(1)?;
        if number > maximum {
            return None;
        }
        current = fields.get("arg")?;
    }
    Some(number)
}

impl ConversionPlan {
    /// Match the exact add/mul definition and all argument/result type domains.
    /// This checks syntax only; the receiving host authenticates linked blocks.
    /// Each argument and the output are bounded by `maximum`, capped at 256 to
    /// bound unary syntax and certificate planning.
    /// Unsupported or malformed requests produce no conversion certificate.
    pub fn new(source: &Value, maximum: usize) -> Option<Self> {
        let maximum = maximum.min(256);
        let left_term = &source["fn"]["arg"];
        let right_term = &source["arg"];
        let left = constructor_number(left_term, maximum)?;
        let right = constructor_number(right_term, maximum)?;
        let (operator, result) = if source == &arithmetic::add(left_term, right_term) {
            (Operator::Add, left.checked_add(right)?)
        } else if source == &arithmetic::mul(left_term, right_term) {
            (Operator::Mul, left.checked_mul(right)?)
        } else {
            return None;
        };
        if result > maximum {
            return None;
        }
        Some(Self {
            source: source.clone(),
            operator,
            left,
            right,
            result,
        })
    }

    /// Emit ordinary certificates using four universal arithmetic claims.
    /// A false callback, forged law, missing definition or wrong law context
    /// cannot establish a false Fact. The receiving host must replay and compare
    /// the complete claimed source/result equation before exposing the conversion.
    pub fn write<E>(
        &self,
        claims: &ConversionCertificates,
        mut infer: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<Conversion, E> {
        let mut hol = Hol::new(&mut infer);
        let mut writer = Writer { hol: &mut hol };
        let statements = arithmetic::expected_theorems();
        let claim = |cid: &str, name: &str| Proof {
            cid: cid.into(),
            term: statements
                .iter()
                .find(|(n, _)| n == name)
                .expect("fixed law name")
                .1
                .clone(),
            assumptions: vec![],
        };
        let laws = ConversionLaws {
            add_zero_right: claim(&claims.add_zero_right, "add_zero_right"),
            add_succ_right: claim(&claims.add_succ_right, "add_succ_right"),
            mul_zero_right: claim(&claims.mul_zero_right, "mul_zero_right"),
            mul_succ_right: claim(&claims.mul_succ_right, "mul_succ_right"),
        };
        let proof = match self.operator {
            Operator::Add => arithmetic::convert_add(
                &mut writer,
                &laws.add_zero_right,
                &laws.add_succ_right,
                self.left,
                self.right,
            )?,
            Operator::Mul => arithmetic::convert_mul(&mut writer, &laws, self.left, self.right)?,
        };
        Ok(Conversion {
            proof: proof.cid,
            source: self.source.clone(),
            result: arithmetic::numeral(self.result),
        })
    }
}
