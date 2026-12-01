//! Untrusted, content-addressed standard definitions and term builders.
//!
//! Names and precomputed identities authenticate ordinary DASL values, never
//! theorem truth. Checked inference remains in the kernel. The same builders
//! and proof procedures can run in native callers and Rust WASM guests.

use std::fmt;

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
pub use covalence_lib_num::Nat;
use serde_json::{Value, json};

pub mod bodies;
pub mod special;

/// An installation callback failed, or returned a different definition identity.
#[derive(Debug)]
pub enum InstallError<E> {
    /// Error returned by the checking/storage callback.
    Source(E),
    /// The callback returned an invalid or unexpected definition CID.
    Identity {
        /// The precomputed identity of the exact closed body.
        expected: special::Cid,
        /// The untrusted callback result.
        actual: String,
    },
}

impl<E: fmt::Display> fmt::Display for InstallError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => error.fmt(f),
            Self::Identity { expected, actual } => {
                write!(
                    f,
                    "definition CID mismatch: expected {expected}, received {actual}"
                )
            }
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for InstallError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::Identity { .. } => None,
        }
    }
}

fn install_body<E>(
    define: &mut impl FnMut(&str) -> Result<String, E>,
    body: Value,
    expected: special::Cid,
    ty: Value,
) -> Result<Value, InstallError<E>> {
    let actual = define(&body.to_string()).map_err(InstallError::Source)?;
    if actual.parse::<special::Cid>().ok() != Some(expected) {
        return Err(InstallError::Identity { expected, actual });
    }
    Ok(typed_symbol(expected.to_string(), ty))
}

/// JSON syntax referring to the standard three arithmetic definitions.
///
/// Public syntax remains untrusted; altering a symbol changes what is checked.
#[derive(Clone, Debug)]
pub struct NatDefinitions {
    /// Constant syntax for addition, annotated Nat → Nat → Nat.
    pub add_symbol: Value,
    /// Constant syntax for multiplication.
    pub mul_symbol: Value,
    /// Constant syntax for exponentiation; `pow` and `exp` name the same CID.
    pub pow_symbol: Value,
}

impl NatDefinitions {
    /// Installs addition, multiplication, then exponentiation.
    ///
    /// The callback checks each serialized closed body and returns its definition
    /// CID. Every returned identity is compared with its precomputed constant;
    /// neither a name nor a changed callback identity silently selects a body.
    ///
    /// # Errors
    ///
    /// Stops at the first callback error or mismatched identity.
    pub fn install<E>(
        mut define: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<Self, InstallError<E>> {
        let add_symbol = install_body(
            &mut define,
            bodies::add(),
            special::ADD_DEF_CID,
            binary_type(),
        )?;
        let mul_symbol = install_body(
            &mut define,
            bodies::mul(&add_symbol),
            special::MUL_DEF_CID,
            binary_type(),
        )?;
        let pow_symbol = install_body(
            &mut define,
            bodies::exp(&mul_symbol),
            special::EXP_DEF_CID,
            binary_type(),
        )?;
        Ok(Self {
            add_symbol,
            mul_symbol,
            pow_symbol,
        })
    }

    /// Builds the typed, curried application `add lhs rhs`.
    #[must_use]
    pub fn add(&self, lhs: &Value, rhs: &Value) -> Value {
        binary(&self.add_symbol, lhs, rhs)
    }

    /// Builds the typed, curried application `mul lhs rhs`.
    #[must_use]
    pub fn mul(&self, lhs: &Value, rhs: &Value) -> Value {
        binary(&self.mul_symbol, lhs, rhs)
    }

    /// Builds `exp base exponent`. In particular, `exp 0 0 = 1`.
    #[must_use]
    pub fn exp(&self, base: &Value, exponent: &Value) -> Value {
        binary(&self.pow_symbol, base, exponent)
    }

    /// Ergonomic alias for [`Self::exp`], with the identical definition CID.
    #[must_use]
    pub fn pow(&self, base: &Value, exponent: &Value) -> Value {
        self.exp(base, exponent)
    }

    /// Proves `∀n. add n 0 = n` by checked reduction and universal introduction.
    ///
    /// # Errors
    /// Propagates the first inference error without submitting later steps.
    pub fn prove_add_zero<E>(
        &self,
        infer: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<String, E> {
        prove_zero_law(self.add(&variable("n"), &literal(&Nat::ZERO)), infer)
    }

    /// Proves `∀n. mul n 0 = 0` using the same checked inference callback.
    ///
    /// # Errors
    /// Propagates the first inference error without submitting later steps.
    pub fn prove_mul_zero<E>(
        &self,
        infer: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<String, E> {
        prove_zero_law(self.mul(&variable("n"), &literal(&Nat::ZERO)), infer)
    }

    /// Proves `∀n. exp n 0 = 1`; `pow` is the same operation.
    ///
    /// # Errors
    /// Propagates the first inference error without submitting later steps.
    pub fn prove_pow_zero<E>(
        &self,
        infer: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<String, E> {
        prove_zero_law(self.pow(&variable("n"), &literal(&Nat::ZERO)), infer)
    }
}

/// Closed Boolean functions and honest monomorphic conditional definitions.
#[derive(Clone, Debug)]
pub struct BoolDefinitions {
    pub and_symbol: Value,
    pub imp_symbol: Value,
    pub not_symbol: Value,
    pub or_symbol: Value,
    pub if_bool_symbol: Value,
    pub if_nat_symbol: Value,
}

impl BoolDefinitions {
    /// Installs the fixed Boolean definitions and Bool/Nat conditionals.
    ///
    /// Implication is `((p ∧ q) = p)`, matching the userspace HOL discharge API.
    /// The primitive conditional checks its condition and branch types; these
    /// two closed constants are monomorphic, with distinct precomputed CIDs.
    ///
    /// # Errors
    /// Stops at the first callback error or mismatched definition identity.
    pub fn install<E>(
        mut define: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<Self, InstallError<E>> {
        let bool_binary = arrow(bool_type(), arrow(bool_type(), bool_type()));
        let and_symbol = install_body(
            &mut define,
            bodies::and(),
            special::AND_DEF_CID,
            bool_binary.clone(),
        )?;
        let imp_symbol = install_body(
            &mut define,
            bodies::imp(),
            special::IMP_DEF_CID,
            bool_binary.clone(),
        )?;
        let not_symbol = install_body(
            &mut define,
            bodies::not(&imp_symbol),
            special::NOT_DEF_CID,
            arrow(bool_type(), bool_type()),
        )?;
        let or_symbol = install_body(
            &mut define,
            bodies::or(&and_symbol, &not_symbol),
            special::OR_DEF_CID,
            bool_binary,
        )?;
        let if_bool_symbol = install_body(
            &mut define,
            bodies::conditional(bool_type()),
            special::IF_BOOL_DEF_CID,
            conditional_type(bool_type()),
        )?;
        let if_nat_symbol = install_body(
            &mut define,
            bodies::conditional(nat_type()),
            special::IF_NAT_DEF_CID,
            conditional_type(nat_type()),
        )?;
        Ok(Self {
            and_symbol,
            imp_symbol,
            not_symbol,
            or_symbol,
            if_bool_symbol,
            if_nat_symbol,
        })
    }

    #[must_use]
    pub fn and(&self, lhs: &Value, rhs: &Value) -> Value {
        typed_binary(&self.and_symbol, lhs, rhs, bool_type(), bool_type())
    }
    #[must_use]
    pub fn imp(&self, lhs: &Value, rhs: &Value) -> Value {
        typed_binary(&self.imp_symbol, lhs, rhs, bool_type(), bool_type())
    }
    #[must_use]
    pub fn not(&self, arg: &Value) -> Value {
        application(&self.not_symbol, arg, bool_type())
    }
    #[must_use]
    pub fn or(&self, lhs: &Value, rhs: &Value) -> Value {
        typed_binary(&self.or_symbol, lhs, rhs, bool_type(), bool_type())
    }
    #[must_use]
    pub fn if_bool(&self, condition: &Value, yes: &Value, no: &Value) -> Value {
        conditional_application(&self.if_bool_symbol, condition, yes, no, bool_type())
    }
    #[must_use]
    pub fn if_nat(&self, condition: &Value, yes: &Value, no: &Value) -> Value {
        conditional_application(&self.if_nat_symbol, condition, yes, no, nat_type())
    }
}

/// Expanded total arithmetic built only from checked ordinary definitions.
#[derive(Clone, Debug)]
pub struct StandardDefinitions {
    pub naturals: NatDefinitions,
    pub booleans: BoolDefinitions,
    pub pred_symbol: Value,
    pub sub_symbol: Value,
    pub zero_symbol: Value,
    pub div_symbol: Value,
}

/// Replayable certificate IDs produced by the nonzero-natural subtype procedure.
///
/// These strings name checked inference only through the supplied callback;
/// receipt data or a name alone cannot reconstruct any kernel theorem.
#[derive(Clone, Debug)]
pub struct NonzeroSubtypeProofs {
    /// Closed nonemptiness proof `|- (λn. zero?(n) = false) 1`.
    pub nonempty: String,
    /// Representation law `|- ∀x. abs (rep x) = x` on the new subtype.
    pub abs_rep: String,
    /// Membership law `|- ∀n. P n = (rep (abs n) = n)` on builtin Nat.
    pub rep_abs: String,
}

impl StandardDefinitions {
    /// Installs the base arithmetic, Boolean, predecessor, subtraction,
    /// zero-test and bounded-search division definitions in dependency order.
    ///
    /// Subtraction saturates at zero; `div n 0 = 0`; `exp 0 0 = 1`.
    /// Division deliberately uses a slow bounded search rather than any trusted
    /// arithmetic oracle. Kernel execution limits may reject large evaluations.
    ///
    /// # Errors
    /// Stops at the first callback error or mismatched identity.
    pub fn install<E>(
        mut define: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<Self, InstallError<E>> {
        let naturals = NatDefinitions::install(&mut define)?;
        let booleans = BoolDefinitions::install(&mut define)?;
        let pred_symbol = install_body(
            &mut define,
            bodies::pred(),
            special::PRED_DEF_CID,
            function_type(),
        )?;
        let sub_symbol = install_body(
            &mut define,
            bodies::sub(&pred_symbol),
            special::SUB_DEF_CID,
            binary_type(),
        )?;
        let zero_symbol = install_body(
            &mut define,
            bodies::zero(),
            special::ZERO_TEST_DEF_CID,
            arrow(nat_type(), bool_type()),
        )?;
        let div_symbol = install_body(
            &mut define,
            bodies::div(&naturals.mul_symbol, &sub_symbol, &zero_symbol),
            special::DIV_DEF_CID,
            binary_type(),
        )?;
        Ok(Self {
            naturals,
            booleans,
            pred_symbol,
            sub_symbol,
            zero_symbol,
            div_symbol,
        })
    }

    #[must_use]
    pub fn pred(&self, arg: &Value) -> Value {
        application(&self.pred_symbol, arg, nat_type())
    }
    #[must_use]
    pub fn sub(&self, lhs: &Value, rhs: &Value) -> Value {
        binary(&self.sub_symbol, lhs, rhs)
    }
    #[must_use]
    pub fn is_zero(&self, arg: &Value) -> Value {
        application(&self.zero_symbol, arg, bool_type())
    }
    #[must_use]
    pub fn div(&self, lhs: &Value, rhs: &Value) -> Value {
        binary(&self.div_symbol, lhs, rhs)
    }

    /// Closed predicate for the subtype of nonzero values of builtin Nat.
    #[must_use]
    pub fn nonzero_predicate(&self) -> Value {
        let n = variable("n");
        lambda(
            &n,
            json!({"$type":"vc.cov.tm#eq", "args":[self.is_zero(&n),bool_literal(false)]}),
        )
    }

    /// Proves nonemptiness with witness one, then submits both subtype laws.
    ///
    /// Reduction first proves `P 1 = true`; equality symmetry and equality
    /// modus ponens with checked truth derive the exact closed `P 1` theorem.
    /// The subtype certificates reference this proof, never an asserted witness
    /// or a syntactic judgment. This is a nonzero subtype of existing builtin
    /// Nat, rather than a construction of Nat from an infinite base type.
    ///
    /// # Errors
    /// Propagates the first checking error without submitting later steps.
    pub fn prove_nonzero_subtype<E>(
        &self,
        mut infer: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<NonzeroSubtypeProofs, E> {
        let predicate = self.nonzero_predicate();
        let witness = literal(&Nat::from(1_u8));
        let instance = application(&predicate, &witness, bool_type());
        let reduced =
            infer(&json!({"$type":"vc.cov.proof#termReduce", "term":instance}).to_string())?;
        let reversed = infer(
            &json!({"$type":"vc.cov.proof#eqSymm", "premise":{"$link":reduced}}).to_string(),
        )?;
        let truth = infer(&json!({"$type":"vc.cov.proof#truth"}).to_string())?;
        let nonempty = infer(
            &json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":reversed},
                "premise":{"$link":truth}})
            .to_string(),
        )?;
        let abs_rep = infer(
            &json!({"$type":"vc.cov.proof#subtypeAbsRep", "predicate":predicate,
                "witness":witness, "premise":{"$link":nonempty}})
            .to_string(),
        )?;
        let rep_abs = infer(
            &json!({"$type":"vc.cov.proof#subtypeRepAbs", "predicate":predicate,
                "witness":witness, "premise":{"$link":nonempty}})
            .to_string(),
        )?;
        Ok(NonzeroSubtypeProofs {
            nonempty,
            abs_rep,
            rep_abs,
        })
    }
}

fn prove_zero_law<E>(
    term: Value,
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<String, E> {
    let reduced = infer(&json!({"$type": "vc.cov.proof#natReduce", "term": term}).to_string())?;
    infer(&json!({
        "$type": "vc.cov.proof#forallIntro", "premise": {"$link": reduced}, "var": variable("n"),
    }).to_string())
}

/// Natural-number type syntax.
#[must_use]
pub fn nat_type() -> Value {
    json!({"$type": "vc.cov.ty#nat"})
}

/// Boolean type syntax.
#[must_use]
pub fn bool_type() -> Value {
    json!({"$type": "vc.cov.ty#bool"})
}

/// A Boolean literal, including falsehood.
#[must_use]
pub fn bool_literal(value: bool) -> Value {
    json!({"$type": "vc.cov.tm#boolLit", "value": value})
}

/// A named free natural variable. The kernel validates its typed identity.
#[must_use]
pub fn variable(name: &str) -> Value {
    typed_variable(name, nat_type())
}

/// A named free variable with explicitly untrusted type syntax.
#[must_use]
pub fn typed_variable(name: &str, ty: Value) -> Value {
    json!({"$type": "vc.cov.tm#var", "name": name, "ty": ty})
}

/// A literal using canonical magnitude bytes, never a machine-sized JSON number.
#[must_use]
pub fn literal(value: &Nat) -> Value {
    json!({"$type": "vc.cov.tm#natLit", "value": {"$bytes": STANDARD_NO_PAD.encode(value.to_canonical_bytes())}})
}

/// Untrusted conditional syntax; decoding checks a Bool condition and equal branch types.
#[must_use]
pub fn if_then_else(condition: &Value, yes: &Value, no: &Value) -> Value {
    json!({"$type": "vc.cov.tm#if", "cond": condition, "then": yes, "else": no})
}

/// Untrusted function type syntax.
#[must_use]
pub fn arrow(dom: Value, cod: Value) -> Value {
    json!({"$type": "vc.cov.ty#fun", "dom": dom, "cod": cod})
}

pub(crate) fn function_type() -> Value {
    arrow(nat_type(), nat_type())
}
pub(crate) fn binary_type() -> Value {
    arrow(nat_type(), function_type())
}
pub(crate) fn conditional_type(ty: Value) -> Value {
    arrow(bool_type(), arrow(ty.clone(), arrow(ty.clone(), ty)))
}

/// A constant term; its annotation and CID are checked by the decoder.
#[must_use]
pub fn typed_symbol(cid: String, ty: Value) -> Value {
    json!({"$type": "vc.cov.tm#const", "def": {"$link": cid}, "tys": [], "ty": ty})
}

pub(crate) fn symbol(cid: String) -> Value {
    typed_symbol(cid, binary_type())
}

/// A typed application; the result annotation is checked rather than trusted.
#[must_use]
pub fn application(function: &Value, arg: &Value, result_type: Value) -> Value {
    json!({"$type": "vc.cov.tm#app", "fn": function, "arg": arg, "ty": result_type})
}

pub(crate) fn binary(symbol: &Value, lhs: &Value, rhs: &Value) -> Value {
    typed_binary(symbol, lhs, rhs, nat_type(), nat_type())
}

pub(crate) fn typed_binary(
    symbol: &Value,
    lhs: &Value,
    rhs: &Value,
    arg_type: Value,
    result: Value,
) -> Value {
    let applied = application(symbol, lhs, arrow(arg_type, result.clone()));
    application(&applied, rhs, result)
}

pub(crate) fn conditional_application(
    symbol: &Value,
    condition: &Value,
    yes: &Value,
    no: &Value,
    ty: Value,
) -> Value {
    let first = application(
        symbol,
        condition,
        arrow(ty.clone(), arrow(ty.clone(), ty.clone())),
    );
    let second = application(&first, yes, arrow(ty.clone(), ty.clone()));
    application(&second, no, ty)
}

pub(crate) fn lambda(variable: &Value, body: Value) -> Value {
    json!({"$type": "vc.cov.tm#lambda", "var": variable, "body": body})
}
pub(crate) fn successor(arg: &Value) -> Value {
    json!({"$type": "vc.cov.tm#succ", "arg": arg})
}
pub(crate) fn recursor(base: &Value, step: Value, count: &Value) -> Value {
    json!({"$type": "vc.cov.tm#natrec", "base": base, "step": step, "count": count})
}
