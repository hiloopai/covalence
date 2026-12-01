//! Untrusted byte builders and authenticated storage for lists of segments.
//!
//! The byte subtype is specified by a closed predicate on builtin Nat and an
//! independently checked zero witness. A CID declaration, stored descriptor,
//! successful load, or packed representation never constructs a theorem.

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use covalence_math_nat::{
    Nat, application, arrow, bool_literal, bool_type, literal, nat_type, typed_symbol,
    typed_variable,
};
use serde_json::{Value, json};

pub mod special;
pub mod storage;

fn unary_symbol(cid: special::Cid, domain: Value, codomain: Value) -> Value {
    typed_symbol(cid.to_string(), arrow(domain, codomain))
}

fn binary_nat(cid: special::Cid, lhs: &Value, rhs: &Value) -> Value {
    let function = typed_symbol(
        cid.to_string(),
        arrow(nat_type(), arrow(nat_type(), nat_type())),
    );
    application(
        &application(&function, lhs, arrow(nat_type(), nat_type())),
        rhs,
        nat_type(),
    )
}

/// Fixed byte predicate `λn:Nat. zero?(sub (exp 2 8) n) = false`.
///
/// Since subtraction saturates, this says exactly `n < 256`. Canonical alpha
/// identity ignores binder display spelling and retains the `exp 2 8` expression.
#[must_use]
pub fn predicate() -> Value {
    use covalence_math_nat::special::{EXP_DEF_CID, SUB_DEF_CID, ZERO_TEST_DEF_CID};
    let n = typed_variable("n", nat_type());
    let bound = binary_nat(
        EXP_DEF_CID,
        &literal(&Nat::from(2_u8)),
        &literal(&Nat::from(8_u8)),
    );
    let difference = binary_nat(SUB_DEF_CID, &bound, &n);
    let zero = unary_symbol(ZERO_TEST_DEF_CID, nat_type(), bool_type());
    let body = json!({"$type":"vc.cov.tm#eq", "args":[
        application(&zero, &difference, bool_type()), bool_literal(false),
    ]});
    json!({"$type":"vc.cov.tm#lambda", "var":n, "body":body})
}

/// Acyclic subtype descriptor: source, closed predicate and witness term only.
/// The nonemptiness proof CID is deliberately absent from this identity.
#[must_use]
pub fn descriptor() -> Value {
    json!({"$type":"vc.cov.def#subtype", "source":nat_type(),
        "predicate":predicate(), "witness":literal(&Nat::ZERO)})
}

/// Opaque byte type name. Naming does not prove its subtype laws.
#[must_use]
pub fn byte_type() -> Value {
    json!({"$type":"vc.cov.ty#const", "def":{"$link":special::BYTE_SUBTYPE_CID.to_string()}})
}

/// `Bytes = List Byte`, an ordinary checked unary type application.
#[must_use]
pub fn bytes_type() -> Value {
    covalence_math_list::list_type(&byte_type())
}

/// Subtype abstraction declaration with fixed arity zero.
#[must_use]
pub fn abs_declaration() -> Value {
    json!({"$type":"vc.cov.def#decl", "params":0,
        "name":format!("subtype:{}:abs", special::BYTE_SUBTYPE_CID),
        "ty":arrow(nat_type(), byte_type())})
}

/// Subtype representation declaration with fixed arity zero.
#[must_use]
pub fn rep_declaration() -> Value {
    json!({"$type":"vc.cov.def#decl", "params":0,
        "name":format!("subtype:{}:rep", special::BYTE_SUBTYPE_CID),
        "ty":arrow(byte_type(), nat_type())})
}

/// The logical subtype abstraction. Out-of-range arguments are not modulo
/// conversions and do not have an unconditional `rep(abs n) = n` law.
#[must_use]
pub fn abstraction(n: &Value) -> Value {
    application(
        &unary_symbol(special::BYTE_ABS_DEF_CID, nat_type(), byte_type()),
        n,
        byte_type(),
    )
}

/// The logical subtype representation, with Nat result type.
#[must_use]
pub fn representation(byte: &Value) -> Value {
    application(
        &unary_symbol(special::BYTE_REP_DEF_CID, byte_type(), nat_type()),
        byte,
        nat_type(),
    )
}

/// Explicit byte literal syntax. Rust's `u8` parameter excludes invalid 256.
/// Its ordinary application is `abs(nat(value))`, with the checked Byte type.
#[must_use]
pub fn byte_literal(value: u8) -> Value {
    abstraction(&literal(&Nat::from(value)))
}

/// A Nat is outside the representable byte range; no modulo conversion occurs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRangeError;

impl std::fmt::Display for ByteRangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("byte value must be less than 256")
    }
}

impl std::error::Error for ByteRangeError {}

/// Checked Rust conversion from a Nat to a logical byte literal.
///
/// # Errors
/// Rejects every value at least 256 before building abstraction syntax.
pub fn try_byte_literal(value: &Nat) -> Result<Value, ByteRangeError> {
    Ok(byte_literal(
        u8::try_from(value).map_err(|_| ByteRangeError)?,
    ))
}

/// Checked Rust conversion of Nat values to a compact packed byte vector.
///
/// # Errors
/// Rejects the whole buffer if any input is outside 0..=255.
pub fn try_bytes_literal(values: &[Nat]) -> Result<Value, ByteRangeError> {
    let bytes = values
        .iter()
        .map(u8::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ByteRangeError)?;
    Ok(bytes_literal(&bytes))
}

/// Compact packed byte-vector syntax using unpadded DASL debugging JSON.
/// No cons-chain or Nat literal is allocated per element by this builder.
#[must_use]
pub fn bytes_literal(bytes: &[u8]) -> Value {
    json!({"$type":"vc.cov.tm#bytes", "abs":unary_symbol(special::BYTE_ABS_DEF_CID, nat_type(), byte_type()),
        "value":{"$bytes":STANDARD_NO_PAD.encode(bytes)}})
}

/// Checked list length on the packed representation.
#[must_use]
pub fn len(bytes: &Value) -> Value {
    covalence_math_list::len(&byte_type(), bytes)
}

/// Zero-based indexing with Byte result. Out-of-bounds reduction fails.
#[must_use]
pub fn at(bytes: &Value, index: &Value) -> Value {
    covalence_math_list::at(&byte_type(), bytes, index)
}

/// Concatenation shares the generic List operation and its laws.
#[must_use]
pub fn cat(lhs: &Value, rhs: &Value) -> Value {
    covalence_math_list::cat(&byte_type(), lhs, rhs)
}

/// Six replayable certificates for nonemptiness and the two subtype laws.
#[derive(Clone, Debug)]
pub struct ByteSubtypeProofs {
    pub nonempty: String,
    pub abs_rep: String,
    pub rep_abs: String,
}

/// Derive the byte subtype laws from checked reduction of the zero witness.
///
/// Install `StandardDefinitions` first. Every inference goes through the
/// callback. No returned name or syntactic sequent is accepted as a theorem.
///
/// # Errors
/// Propagates the first callback error and stops submitting further steps.
pub fn prove_subtype<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<ByteSubtypeProofs, E> {
    let predicate = predicate();
    let witness = literal(&Nat::ZERO);
    let instance = application(&predicate, &witness, bool_type());
    let reduced = infer(&json!({"$type":"vc.cov.proof#termReduce", "term":instance}).to_string())?;
    let reversed =
        infer(&json!({"$type":"vc.cov.proof#eqSymm", "premise":{"$link":reduced}}).to_string())?;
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
    Ok(ByteSubtypeProofs {
        nonempty,
        abs_rep,
        rep_abs,
    })
}

/// Prove `rep(abs(n)) = n` for a validated byte using the characteristic law.
///
/// This derives membership by checked computation, specializes the checked
/// subtype law and applies equality modus ponens. It is not a representation
/// reduction shortcut or a rule for out-of-range abstraction arguments.
///
/// # Errors
/// Propagates missing/forged law certificates or inference callback errors.
pub fn prove_representation<E>(
    value: u8,
    subtype: &ByteSubtypeProofs,
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<String, E> {
    let n = literal(&Nat::from(value));
    let instance = application(&predicate(), &n, bool_type());
    let reduced = infer(&json!({"$type":"vc.cov.proof#termReduce", "term":instance}).to_string())?;
    let reversed =
        infer(&json!({"$type":"vc.cov.proof#eqSymm", "premise":{"$link":reduced}}).to_string())?;
    let truth = infer(&json!({"$type":"vc.cov.proof#truth"}).to_string())?;
    let member = infer(&json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":reversed}, "premise":{"$link":truth}}).to_string())?;
    let characteristic = infer(
        &json!({"$type":"vc.cov.proof#forallElim", "premise":{"$link":subtype.rep_abs}, "arg":n})
            .to_string(),
    )?;
    infer(&json!({"$type":"vc.cov.proof#eqMp", "equation":{"$link":characteristic}, "premise":{"$link":member}}).to_string())
}
