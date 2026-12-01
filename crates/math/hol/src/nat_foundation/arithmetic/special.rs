//! Compile-time pins of arithmetic conservative definitions over Ind-derived Nat.
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};

macro_rules! special_cid {
    ($name:ident,$test:ident,$digest:expr,value=$value:expr) => {
        pub const $name: Cid<Bdasl> = {
            const DIGEST: &[u8; 32] = $digest;
            Cid::from_digest(Codec::Drisl, HashFn::Blake3, *DIGEST)
        };
        #[cfg(test)]
        #[test]
        fn $test() {
            let source: serde_json::Value = $value;
            let canonical = crate::canonical_syntax(&source);
            let value = covalence_lib_dasl::Value::from_json(&canonical.to_string()).unwrap();
            let actual = value.cid().unwrap();
            assert_eq!(actual.codec(), $name.codec());
            assert_eq!(actual.hash(), $name.hash());
            assert_eq!(actual.digest(), $name.digest());
            assert_eq!(actual, $name);
        }
    };
}
#[cfg(test)]
fn definition(body: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body})
}

special_cid!(ADD_DEF_CID, add_def_cid_canonical_rhs, b"\x5c\xd0\xb5\xc0\xe1\xd1\xd7\x55\x7c\x28\x07\x57\x1c\x6f\xe3\x19\x90\x74\x2a\xf5\xea\x81\xc6\x83\xd4\x61\x87\x65\xba\x1a\xf1\x15", value = definition(super::add_body()));
special_cid!(MUL_DEF_CID, mul_def_cid_canonical_rhs, b"\x09\xf1\x57\x4d\x95\xc1\xa7\xfa\x6c\x25\x91\x14\x81\x2c\xc2\x87\xb2\x74\x84\xd2\x97\x6c\x35\x05\x09\xfd\xf5\x63\x7c\x21\x48\xc3", value = definition(super::mul_body()));
special_cid!(EXP_DEF_CID, exp_def_cid_canonical_rhs, b"\x7a\xc6\xe0\x64\x72\xe3\xfc\xb0\x45\x70\xdd\xbe\xc2\xb0\x43\x93\x63\x7d\x6c\x43\x92\x2b\xb0\x10\xb1\x60\x33\x6a\xf5\xb0\xb7\xe1", value = definition(super::exp_body()));
special_cid!(PRED_DEF_CID, pred_def_cid_canonical_rhs, b"\xec\x72\x04\xd2\xe4\x4a\x95\xd4\xcf\xa0\xc1\x49\xb7\x5f\x77\x7a\xeb\x75\x80\x6e\x5c\xdc\xe5\x2c\x3b\xf1\x0f\xd9\x02\x5d\x1b\xcd", value = definition(super::pred_body()));
special_cid!(SUB_DEF_CID, sub_def_cid_canonical_rhs, b"\x69\xf0\xa9\x26\x27\x49\x83\xa9\x5a\x08\xa6\x4b\xf3\x10\xd2\xb4\x90\x28\xe6\xf3\xf9\xa5\xf4\x82\xa5\x11\xb2\x40\x74\x95\x4d\x39", value = definition(super::sub_body()));
special_cid!(ADD_TM_CID, add_tm_cid_canonical_rhs, b"\xbf\x03\xf7\xc4\xa0\x5a\x22\x81\xf1\x6a\x95\xe7\x71\xe8\xae\xd8\x7f\x8f\x1b\x67\x2f\xe7\xe8\xd2\x23\x78\x62\xd0\x2a\xad\x6c\x8f", value = super::addition());
special_cid!(MUL_TM_CID, mul_tm_cid_canonical_rhs, b"\x93\x8c\xe1\x0d\x25\xab\xdb\x42\xa8\x44\xde\x33\xbc\xbb\xe1\xe6\xa6\x0a\xbb\x08\x6a\x42\x4d\xf3\xd5\x9a\x8d\x95\xe0\xe6\xcc\xed", value = super::multiplication());
special_cid!(EXP_TM_CID, exp_tm_cid_canonical_rhs, b"\x8a\x68\xd0\x58\x61\x59\x92\x5a\x7e\x10\x75\x5f\xc4\xc5\x3d\x85\x1b\xac\xbd\xfe\xfd\x73\x0e\xed\xb3\xfa\x96\xc6\x25\x5b\xbf\xad", value = super::exponentiation());
special_cid!(PRED_TM_CID, pred_tm_cid_canonical_rhs, b"\x52\xcf\x17\xcf\xb3\xec\x8d\x7e\xbc\xaf\x9e\x5d\x94\xab\x15\x9a\x9f\x99\x3a\xd1\x7c\x34\x7f\x3f\x42\xb9\x76\xc4\xd9\x6a\x80\xd1", value = super::predecessor());
special_cid!(SUB_TM_CID, sub_tm_cid_canonical_rhs, b"\x35\x86\x9e\xa3\x47\xe9\xd2\xc2\x36\xc0\x33\xc4\x24\x3c\x95\x64\xa2\x74\x63\x0f\x49\x61\x7d\xdd\x26\x89\xa4\xc7\x7b\x03\xd7\x62", value = super::subtraction());
