//! Precomputed identities of canonical ordinary DASL values.
//!
//! Type, term and closed-definition CIDs occupy different domains. A certificate
//! CID addresses a replayable proof node, while a sequent/judgment CID addresses
//! its statement; neither is created or granted theorem authority here. A map
//! entry or a successful hash comparison never constructs a checked theorem.
//!
//! Production uses const CIDs from checked-in 32-byte BLAKE3 digests. Only the
//! generated RHS assertion tests and the explicit offline regeneration example
//! hash these declarations. Changes to canonical Values require identity review.

pub use covalence_lib_cid::{Bdasl, Codec, HashFn, Multicodec};
pub use covalence_lib_dasl::Value;

use crate::{Nat, binary, literal, symbol};
#[cfg(test)]
use crate::{
    binary_type, bodies, bool_literal, bool_type, conditional_type, nat_type, typed_symbol,
};

/// Fixed BDASL CID representation used for all standard values.
pub type Cid = covalence_lib_cid::Cid<Bdasl>;

/// Declares a precomputed CID and a test of its explicit canonical DASL RHS.
///
/// The RHS can refer to earlier declarations. It runs only in the generated
/// test; production constructs the identifier directly from its pinned digest.
/// The test identifier is explicit so no proc macro or identifier concatenation
/// is needed. A valid hash authenticates bytes, never any proposition's truth.
/// The digest must be a compile-time value, so runtime identity discovery is
/// rejected by the declaration facility:
///
/// ```compile_fail
/// use covalence_math_nat::{special_cid, special::Value};
/// fn digest() -> &'static [u8; 32] { &[0; 32] }
/// special_cid!(pub DYNAMIC, dynamic_matches_rhs,
///     digest(),
///     value = Value::Bool(true),
/// );
/// ```
///
/// Wrong-length byte strings also fail at compile time:
///
/// ```compile_fail
/// use covalence_math_nat::{special_cid, special::Value};
/// special_cid!(pub SHORT, short_matches_rhs,
///     b"too short", value = Value::Bool(true));
/// ```
#[macro_export]
macro_rules! special_cid {
    ($(#[$meta:meta])* $visibility:vis $name:ident, $test:ident,
     $digest:expr, value = $value:expr $(,)?) => {
        $(#[$meta])*
        $visibility const $name: $crate::special::Cid = {
            const DIGEST: &[u8; 32] = $digest;
            $crate::special::Cid::from_digest(
                $crate::special::Codec::Drisl,
                $crate::special::HashFn::Blake3,
                *DIGEST,
            )
        };
        #[cfg(test)]
        #[test]
        fn $test() {
            let value: $crate::special::Value = $value;
            let actual = value.cid().expect("canonical special CID RHS must encode");
            let expected = $name;
            assert_eq!(actual.codec(), $crate::special::Multicodec::DAG_CBOR);
            assert_eq!(actual.hash(), $crate::special::Multicodec::BLAKE3);
            assert_eq!(actual.digest(), expected.digest());
            assert_eq!(actual, expected);
        }
    };
    ($(#[$meta:meta])* $visibility:vis $name:ident, $test:ident,
     digest = $digest:expr, value = $value:expr $(,)?) => {
        $crate::special_cid!($(#[$meta])* $visibility $name, $test,
            &$digest, value = $value);
    };
}

/// Converts fixed builder syntax to its canonical DASL Value, without hashing.
///
/// Each complete mathematical term has an independent, capture-safe binder
/// scope. Definition and subtype wrappers normalize their term fields
/// separately; a wrapper's other fields cannot change a term's alpha identity.
/// This syntax conversion grants no typing or theorem authority.
///
/// # Panics
/// Fixed syntax must use valid DASL debugging JSON.
pub fn value(json: serde_json::Value) -> Value {
    let mut value =
        Value::from_json(&json.to_string()).expect("fixed builder syntax must be valid DASL");
    let tag = match &value {
        Value::Map(fields) => match fields.get("$type") {
            Some(Value::String(tag)) => Some(tag.as_str()),
            _ => None,
        },
        _ => None,
    };
    let term_fields: &[&str] = match tag {
        Some("vc.cov.def#term" | "vc.cov.def#schemeTerm") => &["body"],
        Some("vc.cov.def#decl" | "vc.cov.def#schemeDecl") => &["ty"],
        Some("vc.cov.def#subtype") => &["source", "predicate", "witness"],
        Some(tag) if tag.starts_with("vc.cov.tm#") || tag.starts_with("vc.cov.ty#") => {
            return covalence_lib_term::canonicalize(&value);
        }
        _ => &[],
    };
    if let Value::Map(fields) = &mut value {
        for field in term_fields {
            if let Some(term) = fields.get_mut(*field) {
                *term = covalence_lib_term::canonicalize(term);
            }
        }
    }
    value
}

/// The closed-definition wrapper is distinct from its body and constant term.
#[must_use]
pub fn definition_value(body: serde_json::Value) -> Value {
    value(serde_json::json!({"$type":"vc.cov.def#term","body":body}))
}

/// An exponent application term, never its reduced magnitude literal.
#[must_use]
pub fn power_of_two(exponent: u16) -> Value {
    value(binary(
        &symbol(EXP_DEF_CID.to_string()),
        &literal(&Nat::from(2_u8)),
        &literal(&Nat::from(exponent)),
    ))
}

include!("special_generated.rs");

const fn drisl_blake3_cid(digest: &[u8; 32]) -> Cid {
    Cid::from_digest(Codec::Drisl, HashFn::Blake3, *digest)
}

/// Inclusive literal TERM identities 0..=256, in magnitude order.
pub const NAT_LITERAL_CIDS: [Cid; 257] = include!("nat_literal_cids.rs");

/// Inclusive expression TERM identities `exp 2 i`, in exponent order 0..=256.
pub const POWERS_OF_TWO_CIDS: [Cid; 257] = include!("powers_of_two_cids.rs");

/// Returns the precomputed literal TERM CID for inclusive range 0..=256.
#[must_use]
pub fn numeral_cid(value: u16) -> Option<Cid> {
    NAT_LITERAL_CIDS.get(usize::from(value)).copied()
}

/// Returns the precomputed `exp 2 i` application TERM CID for 0..=256.
#[must_use]
pub fn power_of_two_cid(exponent: u16) -> Option<Cid> {
    POWERS_OF_TWO_CIDS.get(usize::from(exponent)).copied()
}
