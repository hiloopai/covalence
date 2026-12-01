//! Precomputed TYPE, descriptor and declaration identities; never proof truth.

pub use covalence_math_nat::special::Cid;
#[cfg(test)]
use covalence_math_nat::special::value;
use covalence_math_nat::special_cid;

include!("special_generated.rs");
