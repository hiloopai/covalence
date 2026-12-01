//! Fixed addresses for three ordinary type definitions and their abs/rep schemes.
//! Production reads pinned identifiers; only assertion tests hash the RHS.

/// Canonical name-to-proof-and-judgment index address, without theorem authority.
pub const THEOREM_INDEX_CID: &str = "bafyr4iezyessf4k64sg4bnoiubtbngi3zp3fbzavkhrlczk4wyn6hw4txa";

#[cfg(test)]
#[test]
fn theorem_index_hash() {
    let value = covalence_tcb_kernel::Value::from_json(include_str!("../../typedef-theorems.json"))
        .unwrap();
    assert_eq!(value.cid().unwrap().to_string(), THEOREM_INDEX_CID);
}

use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};

macro_rules! special_cid {
    ($name:ident, $test:ident, $digest:expr, $example:expr, $rhs:ident) => {
        /// Precomputed CID of the canonical Value identified by this constant.
        pub const $name: Cid<Bdasl> = {
            const DIGEST: &[u8; 32] = $digest;
            Cid::from_digest(Codec::Drisl, HashFn::Blake3, *DIGEST)
        };
        #[cfg(test)]
        #[test]
        fn $test() {
            let example = super::examples().remove($example);
            let value = covalence_tcb_kernel::Value::from_json(
                &crate::canonical_syntax(&example.$rhs()).to_string(),
            )
            .unwrap();
            let expected = $name;
            let actual = value.cid().unwrap();
            assert_eq!(actual.codec(), expected.codec());
            assert_eq!(actual.hash(), expected.hash());
            assert_eq!(actual.digest(), expected.digest());
            assert_eq!(actual, expected);
        }
    };
}

special_cid!(
    COPY_DEF_CID,
    copy_descriptor_hash,
    b"\xed\x88\x09\x65\xaa\xa8\xfb\x66\xf8\x3d\x96\x38\xe4\x04\xda\xab\x89\x70\x78\x95\xfd\xc1\x51\xd3\xe4\x93\x86\x66\x8f\x45\x79\xcd",
    0,
    descriptor
);
special_cid!(
    COPY_ABS_CID,
    copy_abs_declaration_hash,
    b"\x1a\x90\x7d\x8f\x50\xf2\x41\x15\xc6\xe2\x48\x3c\x40\x6d\x1d\xc9\xca\x3a\xd6\x81\x4b\x92\xf5\x95\x43\x8d\x9e\xc5\x25\x6d\x22\x06",
    0,
    abs_declaration
);
special_cid!(
    COPY_REP_CID,
    copy_rep_declaration_hash,
    b"\xd0\xda\x6e\x56\xe8\x25\xc7\xc2\xcc\x05\xe4\x9a\x1a\x2d\xbd\xd6\x24\x93\xfb\xd4\x82\xec\xf4\x87\xaf\x93\x79\xea\x5f\x97\x81\x63",
    0,
    rep_declaration
);
special_cid!(
    FUNCTION_COPY_DEF_CID,
    function_descriptor_hash,
    b"\xb8\x28\x71\xe2\xdd\x81\xaa\xaf\xab\x7f\x82\x67\x40\xce\x0b\x7e\x32\xaf\x31\xbd\x0d\xc5\x59\x96\x26\x40\x2d\xe4\xe7\x9d\xb6\x4d",
    1,
    descriptor
);
special_cid!(
    FUNCTION_COPY_ABS_CID,
    function_abs_declaration_hash,
    b"\xb0\x67\xed\xf4\x0a\xaf\x70\xfa\x36\xb6\x36\xac\x39\x0f\xe5\x25\x83\xef\xbf\xd9\x55\x3a\x17\x03\x3e\x6b\x38\x79\xc6\x4a\x67\xcc",
    1,
    abs_declaration
);
special_cid!(
    FUNCTION_COPY_REP_CID,
    function_rep_declaration_hash,
    b"\x00\x52\xf3\xcc\x8e\xff\xe5\x44\x6e\x54\x24\xd1\x0d\xbe\x38\xee\x7d\x07\xeb\xc3\x1e\x2d\x31\xdd\x10\xcc\x9c\x97\x97\xb4\x7e\xbe",
    1,
    rep_declaration
);
special_cid!(
    HIDDEN_COPY_DEF_CID,
    hidden_descriptor_hash,
    b"\x29\xe1\x03\x68\xbd\x2b\x9d\x3d\xd8\x5d\x94\xd3\x6f\x1b\x36\xfd\xd3\xcf\x8a\x66\xf6\x43\x44\xd0\x01\xec\x6e\xe2\x55\xcd\x49\xed",
    2,
    descriptor
);
special_cid!(
    HIDDEN_COPY_ABS_CID,
    hidden_abs_declaration_hash,
    b"\xe5\xc3\xa9\xa9\x3c\x3c\xcd\x13\x3b\xfc\x72\x59\x05\xc0\xa9\x46\x7e\xc4\x2a\x46\x6e\x4e\x72\x1a\xc6\x98\xc2\xc9\x73\x21\xba\xb7",
    2,
    abs_declaration
);
special_cid!(
    HIDDEN_COPY_REP_CID,
    hidden_rep_declaration_hash,
    b"\xd3\x52\xa8\x52\x9d\x49\x10\xb4\x91\xb4\xc6\x03\xb3\xa3\xa2\x8e\x6f\xab\x4d\x83\x18\x82\xbe\xb8\x17\x4c\x94\xc7\xa8\x0d\x7d\x76",
    2,
    rep_declaration
);
