//! Compile-time pinned List-from-new-Nat identities, generated offline.

use covalence_lib_cid::{Bdasl, Codec, HashFn};

pub type Cid = covalence_lib_cid::Cid<Bdasl>;

macro_rules! special_cid {
    ($name:ident, $test:ident, $digest:expr, value = $value:expr $(,)?) => {
        pub const $name: Cid = {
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
    covalence_lib_dasl::Value::from_json(&super::super::canonical_syntax(&value).to_string())
        .unwrap()
}
#[cfg(test)]
fn definition(body: serde_json::Value) -> covalence_lib_dasl::Value {
    syntax(serde_json::json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":body}))
}

include!("special_generated.rs");
