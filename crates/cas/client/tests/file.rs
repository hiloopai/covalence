use covalence_cas_client::{ChunkedFile, file::Error};
use covalence_cas_memory::MemoryCas;
use covalence_lib_cid::{Blake3, HashFn};
use covalence_lib_dasl::{DecodeProfile, Value};

#[test]
fn repeated_links_and_the_v1_wire_cid_are_stable() {
    let cas = MemoryCas::default();
    let mut source = b"abcabcX".as_slice();
    let digest = HashFn::Sha256.digest(source);
    let file = ChunkedFile::store(&cas, &mut source, 7, digest, 3).unwrap();
    assert_eq!(
        file.blocks(),
        &[Blake3::of(b"abc"), Blake3::of(b"abc"), Blake3::of(b"X")]
    );
    let value = file.to_value();
    assert_eq!(
        value.cid().unwrap().to_string(),
        "bafyr4iepwenchv6xkcanwrfiadid2bwp3r7tip5dvoon6h4tf74fkjsooq"
    );
    let wire = value.encode().unwrap();
    let decoded = Value::decode_with_profile(&wire, DecodeProfile::Bdasl).unwrap();
    assert_eq!(file, ChunkedFile::from_value(decoded).unwrap());
}

#[test]
fn the_last_block_is_withheld_until_the_whole_file_matches() {
    let cas = MemoryCas::default();
    let mut source = b"abc".as_slice();
    let digest = HashFn::Sha256.digest(source);
    let file = ChunkedFile::store(&cas, &mut source, 3, digest, 2).unwrap();
    let reversed = file.blocks().iter().rev().copied().collect();
    let mut stream = ChunkedFile::new(3, digest, reversed).unwrap().reader();
    assert_eq!(stream.next_block(&cas).unwrap().unwrap(), "c");
    assert!(matches!(stream.next_block(&cas), Err(Error::Check { .. })));
    assert!(stream.next_block(&cas).unwrap().is_none());
}
