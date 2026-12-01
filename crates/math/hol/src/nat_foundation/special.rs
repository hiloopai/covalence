//! Compile-time pinned canonical Nat-from-Ind identities.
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
            let value: covalence_lib_dasl::Value = $value;
            let actual = value.cid().unwrap();
            assert_eq!(actual.codec(), $name.codec());
            assert_eq!(actual.hash(), $name.hash());
            assert_eq!(actual.digest(), $name.digest());
            assert_eq!(actual, $name);
        }
    };
}
#[cfg(test)]
fn syntax(value: serde_json::Value) -> covalence_lib_dasl::Value {
    covalence_lib_dasl::Value::from_json(&value.to_string()).unwrap()
}

#[cfg(test)]
fn definition(body: serde_json::Value) -> covalence_lib_dasl::Value {
    let mut value =
        syntax(serde_json::json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":body}));
    if let covalence_lib_dasl::Value::Map(ref mut fields) = value {
        let body = fields["body"].clone();
        fields.insert("body".into(), covalence_lib_term::canonicalize(&body));
    }
    value
}

special_cid!(IND_TYPE_CID, ind_type_cid_canonical_rhs, b"\xb5\x87\x60\x85\xe7\x01\x9d\x5a\x44\xab\xa1\x77\x96\x32\x03\xb2\x2d\xa5\xe5\x20\x92\x38\xc5\xde\x00\x7c\xec\x5e\xd0\x97\x3a\x16", value = covalence_tcb_kernel::foundation::ind_descriptor());
special_cid!(INFINITY_AXIOM_CID, infinity_axiom_cid_canonical_rhs, b"\xf3\xea\xd3\x70\x17\x8f\x36\x1c\x5f\xd0\xae\x65\xfc\xca\x60\xfb\x5e\xae\x5d\x48\x40\x84\xd0\x09\x26\xef\xcd\xa1\x8f\x3c\x86\xc3", value = covalence_tcb_kernel::foundation::infinity_axiom_value().unwrap());
special_cid!(IND_SUCC_DEF_CID, ind_succ_def_cid_canonical_rhs, b"\x13\x61\x6b\xe5\x52\x90\x31\xf2\x03\xcf\xb0\x75\x74\xda\x91\x37\x69\xff\xd3\x98\xa1\xff\xb2\x62\x98\xb5\x9c\x65\x14\x3e\xcf\x46", value = definition(super::ind_successor_body()));
special_cid!(IND_ZERO_DEF_CID, ind_zero_def_cid_canonical_rhs, b"\x48\xab\xb1\xbe\xa6\xd1\x43\x9b\xea\xdf\xa9\x8c\xea\xda\x76\x25\x4d\xd4\xd9\x04\xc7\x34\x49\x16\x62\x69\xa2\x89\x20\x19\xdf\x03", value = definition(super::ind_zero_body()));
special_cid!(NAT_TYPE_CID, nat_type_cid_canonical_rhs, b"\x83\x50\xc3\x25\xf2\xb1\xf4\x89\x62\x20\x3e\x81\x7a\x9e\x39\xed\x82\x7d\x12\x18\x18\x1b\x0a\x77\x45\x95\xc1\x9c\xdf\xc5\x70\x5b", value = syntax(super::descriptor()));
special_cid!(NAT_ABS_CID, nat_abs_cid_canonical_rhs, b"\x68\xb1\x88\xe8\xe1\xde\xf2\x9c\xde\xc5\x1e\x4f\x5e\x1c\xbd\x75\x31\x01\x40\x9c\x5c\x79\xf2\x91\xe2\x4c\xbc\x6b\x08\x52\xd2\x8a", value = syntax(super::abs_declaration()));
special_cid!(NAT_REP_CID, nat_rep_cid_canonical_rhs, b"\xbe\x36\xd6\xdc\xca\x62\x90\x58\xf2\x19\x9f\xe0\xb0\x74\xd8\x3d\x81\x87\xad\xdd\x68\xa8\x12\x74\x2e\xd7\x60\xfa\x69\xa2\xb6\x71", value = syntax(super::rep_declaration()));
special_cid!(NAT_ZERO_DEF_CID, nat_zero_def_cid_canonical_rhs, b"\xa8\x1d\x4a\xb2\xef\xc5\x11\x7f\xe2\xc3\x3e\x64\x1c\xcc\xb5\x7c\xc0\x7a\xf2\x41\x36\x83\xd4\x90\xe8\xf6\x43\x59\x6e\xd8\x56\x59", value = definition(super::zero_body()));
special_cid!(NAT_SUCC_DEF_CID, nat_succ_def_cid_canonical_rhs, b"\x09\xce\xa4\x04\x86\xee\xcb\xca\x28\xe8\x46\x24\x06\x34\x1d\xb6\xa6\xcb\x7d\xe0\x98\x52\x2f\x8d\xcc\xf0\x78\x8d\xe3\x37\x94\xdc", value = definition(super::successor_body()));

// Checked thirteen-name manifest address; the index itself grants no authority.
special_cid!(THEOREM_INDEX_CID, theorem_index_canonical_rhs, b"\xe0\x65\xbe\xa5\x7f\xe7\x8a\xd8\x98\xae\xc8\xe9\x00\xca\xbb\xab\x88\xfa\x60\xae\xad\xbf\x68\x61\xd0\x10\xe0\x3d\x9d\x18\x37\xf6", value = syntax(serde_json::from_str(include_str!("../../nat-foundation-theorems.json")).unwrap()));
