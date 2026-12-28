use covalence_cas_kv::{Compression, KvCas};
use covalence_cas_trait::{Error, Get, Put};
use covalence_kv_memory::MemoryKv;
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Blake3, Sha256, storage};

#[test]
fn typed_keys_share_representations_but_not_hash_namespaces() {
    check(Compression::identity());
    #[cfg(feature = "zstd")]
    check(Compression::zstd(1));
    #[cfg(feature = "deflate")]
    check(Compression::gzip(1));
    #[cfg(feature = "deflate")]
    check(Compression::deflate(1));
    #[cfg(feature = "brotli")]
    check(Compression::br(1));
}

fn check(codec: Compression) {
    let kv = MemoryKv::default().into_dyn();
    let store = || {
        KvCas::with_prefix(kv.clone(), "pool")
            .unwrap()
            .with_compression(codec.clone())
    };
    let b3 = store();
    let sha = store().with_hash::<storage::Sha256>();
    let empty = Sha256::of(b"");
    assert!(sha.put_stream(&empty, &mut &b"!"[..], 0).is_err());
    assert!(!sha.contains(&empty).unwrap());
    sha.put_stream(&empty, &mut &b""[..], 0).unwrap();
    assert_eq!(sha.read_block(&empty, &mut Vec::new()).unwrap(), Some(0));
    let a = Blake3::of(b"hello");
    let b = Sha256::of(b"hello");
    assert!(
        sha.key(&b).starts_with(
            "pool/sha2-256/ftze3os7wcrq4jxihmvmlopctynrmhs4d6tuexttaqzwfe4ltasa/bytes"
        )
    );
    b3.put_stream(&a, &mut &b"hello"[..], 5).unwrap();
    assert!(!sha.contains(&b).unwrap());
    for mut bytes in [b"hello!".as_slice(), b"hell", b"wrong"] {
        assert!(sha.put_stream(&b, &mut bytes, 5).is_err());
        assert!(!sha.contains(&b).unwrap());
    }
    sha.put_stream(&b, &mut &b"hello"[..], 5).unwrap();
    let key = sha.key(&b);
    let encoded = kv.get(key.as_bytes()).unwrap().unwrap();
    assert_eq!(kv.get(b3.key(&a).as_bytes()).unwrap().unwrap(), encoded);
    assert_eq!(sha.get(&b).unwrap().unwrap(), "hello");
    let mut out = Vec::new();
    assert_eq!(sha.read_block(&b, &mut out).unwrap(), Some(5));
    assert_eq!(out, b"hello");
    assert!(matches!(
        sha.put_stream(&b, &mut &b"wrong"[..], 5),
        Err(Error::Check { .. })
    ));
    let other = sha.put("other".into()).unwrap();
    assert_eq!(other, Sha256::of(b"other"));
    kv.put(
        key.as_bytes(),
        kv.get(sha.key(&other).as_bytes()).unwrap().unwrap(),
    )
    .unwrap();
    assert!(matches!(
        sha.read_block(&b, &mut Vec::new()),
        Err(Error::Check { .. })
    ));
    assert_eq!(b3.get(&a).unwrap().unwrap(), "hello");
}
