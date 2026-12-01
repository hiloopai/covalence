use covalence_lib_cid::{Cid, Error, Fact, Format, Multicodec};
use covalence_lib_data::Bytes;

fn digest(hex: &str) -> [u8; 32] {
    std::array::from_fn(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap())
}

#[test]
fn nist_sha3_256_vectors_check_and_relabel() {
    // SHA3-256 examples from NIST FIPS 202, distinct from Keccak-256.
    for (bytes, expected) in [
        (
            &b""[..],
            "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a",
        ),
        (
            &b"abc"[..],
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532",
        ),
    ] {
        let expected = digest(expected);
        assert_eq!(Multicodec::SHA3_256.digest(bytes).unwrap(), expected);
        let cid: Cid = Cid::new(Format::SHA3_256, &expected).unwrap();
        let fact = Fact::new(cid, Bytes::copy_from_slice(bytes)).unwrap();
        let relabeled = fact.with_codec(Multicodec::DAG_CBOR).unwrap();
        assert_eq!(relabeled.claim().codec(), Multicodec::DAG_CBOR);
        assert!(relabeled.claim().same_multihash(&cid));
        Fact::new(*relabeled.claim(), relabeled.bytes().clone()).unwrap();
        assert!(matches!(
            Fact::new(cid, Bytes::from_static(b"corrupted")),
            Err(Error::Mismatch)
        ));
    }
}
