use std::cell::RefCell;

use covalence_cas_client::{
    WalkError,
    exchange::{BlockTransfer, Error, Limits, read_path, verify_closure},
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Error as CasError, Get, Put, PutDrisl};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

const LIMITS: Limits = Limits {
    max_blocks: 8,
    max_bytes: 1024,
    max_block_bytes: 256,
};

fn transfer() -> BlockTransfer {
    BlockTransfer::new(2, 512, LIMITS)
}

fn parent(store: &dyn Cas, links: &[Cid]) -> Cid {
    let value = Value::List(
        links
            .iter()
            .map(|cid| Value::Link(cid.cast().unwrap()))
            .collect(),
    );
    store
        .put_bdasl(value.encode().unwrap().into())
        .unwrap()
        .into()
}

#[test]
fn full_partial_and_noop_have_the_same_verified_closure() {
    let from = MemoryCas::default().into_dyn();
    let a = from.put("a".into()).unwrap();
    let b = from.put("b".into()).unwrap();
    let root = parent(&*from, &[a, b, a]);
    let all = verify_closure(&from, &[root], LIMITS, 1).unwrap();
    assert_eq!(all, [a, b, root]);
    for overlap in [0, 1, 3] {
        let to = MemoryCas::default().into_dyn();
        for cid in &all[..overlap] {
            to.put(from.get(cid).unwrap().unwrap()).unwrap();
        }
        let (mut sender, mut receiver) = (transfer(), transfer());
        let mut sent = Vec::new();
        for offered in all.chunks(2) {
            let missing = receiver.missing(&to, offered).unwrap();
            let blocks = sender.send(&from, offered, &missing).unwrap();
            let receipt = receiver.receive(&to, &missing, blocks).unwrap();
            sender.acknowledge(&receipt).unwrap();
            sent.extend(receipt);
        }
        assert_eq!(sent, all[overlap..]);
        assert_eq!(verify_closure(&to, &[root], LIMITS, 1).unwrap(), all);
    }
}

#[test]
fn a_present_record_can_be_incomplete_or_corrupt() {
    let store = MemoryCas::default().into_dyn();
    let absent: Cid = Blake3::of(b"absent").into();
    let root = parent(&*store, &[absent]);
    assert!(transfer().missing(&store, &[root]).unwrap().is_empty());
    assert!(matches!(
        verify_closure(&store, &[root], LIMITS, 1),
        Err(Error::Walk { source: WalkError::Missing { cid } }) if cid == absent
    ));

    struct Corrupt;
    impl Get for Corrupt {
        fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, CasError> {
            Ok(Some("wrong".into()))
        }
    }
    assert!(matches!(
        verify_closure(&Corrupt, &[absent], LIMITS, 0),
        Err(Error::Cas { .. })
    ));
    assert!(matches!(
        transfer().send(&Corrupt, &[absent], &[absent]),
        Err(Error::Cas { .. })
    ));
}

#[test]
fn invalid_batches_never_write_and_receipts_preserve_the_codec() {
    let to = MemoryCas::default().into_dyn();
    let one: Cid = Blake3::of(b"a").into();
    let two = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &[0xff]).into();
    let mut receiver = transfer();
    assert!(matches!(
        receiver.receive(&to, &[one], vec![]),
        Err(Error::Length)
    ));
    assert!(matches!(
        receiver.receive(&to, &[one, two], vec!["a".into(), "wrong".into()]),
        Err(Error::Cas {
            source: CasError::Check { .. }
        })
    ));
    assert!(matches!(
        receiver.receive(&to, &[one, two], vec!["a".into(), vec![0xff].into()]),
        Err(Error::Walk {
            source: WalkError::InvalidDrisl { .. }
        })
    ));
    assert!(!to.has(&one).unwrap());

    struct WrongCodec;
    impl Put for WrongCodec {
        fn put(&self, data: Bytes) -> Result<Cid, CasError> {
            Ok(Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &data).into())
        }
    }
    assert!(matches!(
        receiver.receive(&WrongCodec, &[one], vec!["a".into()]),
        Err(Error::Receipt)
    ));
    let record = parent(&*to, &[]);
    let mut sender = transfer();
    sender.send(&to, &[record], &[record]).unwrap();
    assert!(matches!(
        sender.acknowledge(&[record.raw_blake3().unwrap().into()]),
        Err(Error::Receipt)
    ));
    assert!(matches!(sender.send(&to, &[], &[]), Err(Error::Pending)));
    sender.acknowledge(&[record]).unwrap();
}

#[test]
fn invalid_selection_never_reads_and_an_empty_delta_needs_no_io() {
    struct NoIo;
    impl Get for NoIo {
        fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, CasError> {
            panic!("unexpected read")
        }
    }
    impl Put for NoIo {
        fn put(&self, _: Bytes) -> Result<Cid, CasError> {
            panic!("unexpected write")
        }
    }
    let a = Blake3::of(b"a").into();
    let b = Blake3::of(b"b").into();
    let c = Blake3::of(b"c").into();
    for invalid in [[b, a], [a, a], [a, c]] {
        assert!(matches!(
            transfer().send(&NoIo, &[a, b], &invalid),
            Err(Error::Selection)
        ));
    }
    assert!(matches!(
        transfer().send(&NoIo, &[a, a], &[]),
        Err(Error::Duplicate)
    ));
    assert!(matches!(
        transfer().send(&NoIo, &[a, b, c], &[]),
        Err(Error::OfferLimit)
    ));
    assert!(transfer().send(&NoIo, &[a, b], &[]).unwrap().is_empty());
    assert!(transfer().receive(&NoIo, &[], vec![]).unwrap().is_empty());
}

#[test]
fn block_batch_and_cumulative_limits_are_independent() {
    let to = MemoryCas::default().into_dyn();
    let a = Blake3::of(b"abc").into();
    let b = Blake3::of(b"de").into();
    let limits = Limits {
        max_blocks: 2,
        max_bytes: 5,
        max_block_bytes: 3,
    };
    let mut receiver = BlockTransfer::new(2, 4, limits);
    assert!(matches!(
        receiver.receive(&to, &[a, b], vec!["abc".into(), "de".into()]),
        Err(Error::BatchByteLimit)
    ));
    assert!(matches!(
        receiver.receive(&to, &[a], vec!["abcd".into()]),
        Err(Error::BlockByteLimit)
    ));
    assert!(!to.has(&a).unwrap());
    receiver.receive(&to, &[a], vec!["abc".into()]).unwrap();
    assert!(matches!(
        receiver.receive(&to, &[a], vec!["abc".into()]),
        Err(Error::ByteLimit)
    ));
    receiver.receive(&to, &[b], vec!["de".into()]).unwrap();
    assert!(matches!(
        receiver.receive(&to, &[a], vec!["abc".into()]),
        Err(Error::BlockLimit)
    ));
    let mut sender = BlockTransfer::new(2, 5, limits);
    sender.send(&to, &[a, b], &[a, b]).unwrap();
    sender.acknowledge(&[a, b]).unwrap();
    assert!(matches!(
        sender.send(&to, &[a], &[a]),
        Err(Error::BlockLimit)
    ));
}

#[test]
fn shared_subtrees_count_once_but_every_path_must_fit_the_depth_limit() {
    let store = MemoryCas::default().into_dyn();
    let a = store.put("leaf".into()).unwrap();
    let b = parent(&*store, &[a]);
    let c = parent(&*store, &[b]);
    let d = parent(&*store, &[b, c]);
    let roots = [b, d];
    assert!(matches!(
        verify_closure(&store, &roots, LIMITS, 2),
        Err(Error::DepthLimit)
    ));
    let total = [a, b, c, d]
        .iter()
        .map(|cid| store.size(cid).unwrap().unwrap())
        .sum();
    let limits = Limits {
        max_blocks: 4,
        max_bytes: total,
        ..LIMITS
    };
    assert_eq!(
        verify_closure(&store, &roots, limits, 3).unwrap(),
        [a, b, c, d]
    );
    assert!(matches!(
        verify_closure(
            &store,
            &roots,
            Limits {
                max_blocks: 3,
                ..limits
            },
            3
        ),
        Err(Error::BlockLimit)
    ));
    assert!(matches!(
        verify_closure(
            &store,
            &roots,
            Limits {
                max_bytes: total - 1,
                ..limits
            },
            3
        ),
        Err(Error::ByteLimit)
    ));
}

#[test]
fn verify_edges_before_fetching_a_path_and_keep_raw_and_record_keys_distinct() {
    struct Reads<'a>(&'a dyn Cas, RefCell<Vec<Cid>>);
    impl Get for Reads<'_> {
        fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
            self.1.borrow_mut().push(*key);
            self.0.get_unchecked(key)
        }
    }
    let store = MemoryCas::default().into_dyn();
    let a = store.put("leaf".into()).unwrap();
    let b = parent(&*store, &[a]);
    let raw = b.raw_blake3().unwrap().into();
    let c = parent(&*store, &[b]);
    let reads = Reads(&*store, RefCell::default());
    assert!(matches!(
        read_path(&reads, c, &[b], LIMITS),
        Err(Error::Path)
    ));
    assert!(reads.1.take().is_empty());
    assert!(matches!(
        read_path(&reads, c, &[c, raw], LIMITS),
        Err(Error::Path)
    ));
    assert_eq!(reads.1.take(), [c]);
    assert!(matches!(
        read_path(&reads, raw, &[raw, a], LIMITS),
        Err(Error::Path)
    ));
    assert_eq!(reads.1.take(), [raw]);
    assert_eq!(read_path(&reads, c, &[c, b, a], LIMITS).unwrap(), "leaf");
    assert_eq!(reads.1.take(), [c, b, a]);
    assert_eq!(
        verify_closure(&reads, &[raw, c], LIMITS, 2).unwrap(),
        [raw, a, b, c]
    );
}

#[test]
fn bound_range_reads_and_recheck_retained_facts() {
    use covalence_lib_cid::Fact;
    struct Provider;
    impl Get for Provider {
        fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, CasError> {
            panic!("unexpected whole-block read")
        }

        fn get_retained_fact(&self, _: &Cid, cap: usize) -> Result<Option<Fact>, CasError> {
            Ok((cap == 2).then(|| Fact::<Blake3>::of("no".into()).widen()))
        }

        fn get_range_unchecked(
            &self,
            _: &Cid,
            start: u64,
            len: u64,
        ) -> Result<Option<Bytes>, CasError> {
            assert_eq!((start, len), (0, 2));
            Ok(Some("ab".into()))
        }
    }
    let key = Blake3::of(b"ab").into();
    let mut sender = BlockTransfer::new(1, 1, LIMITS);
    assert!(matches!(
        sender.send(&Provider, &[key], &[key]),
        Err(Error::BatchByteLimit)
    ));
    let limits = Limits {
        max_bytes: 2,
        ..LIMITS
    };
    assert!(matches!(
        read_path(&Provider, key, &[key], limits),
        Err(Error::Cas {
            source: CasError::Mismatch
        })
    ));
}
