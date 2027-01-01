use covalence_cas_client::BlockRead;
use covalence_lib_cid::{Blake3, Cid};

#[test]
fn only_verified_bytes_are_retained() {
    let cid: Cid = Blake3::of(b"").into();
    assert_eq!(
        BlockRead::verify(cid, None).unwrap(),
        BlockRead::Missing(cid)
    );
    assert_eq!(
        BlockRead::verify(cid, Some("x".into())).unwrap(),
        BlockRead::Corrupt(cid)
    );
    let empty = BlockRead::verify(cid, Some("".into())).unwrap();
    assert_eq!(empty.cid(), cid);
    assert!(matches!(empty, BlockRead::Verified(fact) if fact.bytes().is_empty()));
}

#[cfg(feature = "batch")]
#[test]
fn responses_are_bound_to_positions_and_charged_even_on_mismatch() {
    use covalence_cas_client::verify_blocks;
    use covalence_cas_trait::Error;
    use covalence_lib_cid::Sha256;

    let a = Cid::from(Blake3::of(b"a"));
    let b = Cid::from(Sha256::of(b"b"));
    let keys = [a, b, a, b];
    let blocks = || [Some("a".into()), None, Some("xx".into()), Some("b".into())].map(Ok);
    let reads = verify_blocks(&keys, blocks(), 4).unwrap();
    assert_eq!(reads.iter().map(BlockRead::cid).collect::<Vec<_>>(), keys);
    assert!(matches!(&reads[0], BlockRead::Verified(fact) if fact.bytes() == "a"));
    assert_eq!(reads[1], BlockRead::Missing(b));
    assert_eq!(reads[2], BlockRead::Corrupt(a));
    assert!(matches!(&reads[3], BlockRead::Verified(fact) if fact.bytes() == "b"));
    assert!(matches!(
        verify_blocks(&keys, blocks(), 3),
        Err(Error::ByteLimit)
    ));
    assert!(matches!(
        verify_blocks(&keys[..3], blocks(), 4),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        verify_blocks(&keys, [Ok(None)], 4),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        verify_blocks(&keys, [Err(Error::ByteLimit)], 4),
        Err(Error::ByteLimit)
    ));
}
