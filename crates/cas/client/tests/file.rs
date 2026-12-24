use std::{num::NonZeroUsize, sync::Mutex};

use covalence_cas_client::{ChunkedFile, file::Error};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_lib_cid::{Blake3, Cid, HashFn};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;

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

#[test]
fn a_window_changes_how_blocks_are_written_but_not_the_file() {
    /// Counts the blocks in each batch, and can swap two receipts.
    struct Batches(MemoryCas, Mutex<Vec<usize>>, bool);
    impl Put for Batches {
        fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
            self.1.lock().unwrap().push(1);
            self.0.put(bytes)
        }
        fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, covalence_cas_trait::Error> {
            self.1.lock().unwrap().push(values.len());
            let mut receipts: Vec<Cid> = self.0.put_many(values)?;
            if self.2 {
                receipts.swap(0, 1);
            }
            Ok(receipts)
        }
    }
    let store = |mut source: &[u8], window, swap| {
        let digest = HashFn::Sha256.digest(b"abcdefg");
        let client = Batches(MemoryCas::default(), Mutex::default(), swap);
        let window = NonZeroUsize::new(window).unwrap();
        let file = ChunkedFile::store_batches(&client, &mut source, 7, digest, 2, window);
        (file, client.1.into_inner().unwrap())
    };
    let (file, batches) = store(b"abcdefg", 1, false);
    assert_eq!(batches, [1; 4]);
    for (window, expected) in [(2, &[2, 2][..]), (3, &[3, 1]), (4, &[4]), (9, &[4])] {
        let (same, batches) = store(b"abcdefg", window, false);
        assert_eq!(same.unwrap(), *file.as_ref().unwrap());
        assert_eq!(batches, expected);
    }
    // Too few, too many or wrong bytes, and receipts in the wrong order.
    for source in [&b"abcdef"[..], b"abcdefgh", b"abcdefX"] {
        assert!(matches!(
            store(source, 3, false).0,
            Err(Error::Check { .. })
        ));
    }
    assert!(matches!(
        store(b"abcdefg", 4, true).0,
        Err(Error::Cas { .. })
    ));
}

#[test]
fn both_layouts_read_half_open_ranges_sync_and_async() {
    use futures_util::FutureExt;

    let cas = MemoryCas::default();
    let data = b"abcabcX";
    let file = ChunkedFile::store(
        &cas,
        &mut data.as_slice(),
        7,
        HashFn::Sha256.digest(data),
        3,
    )
    .unwrap();
    assert_eq!(file.block_size(), None);
    let fixed = file.clone().with_block_size(3).unwrap();
    assert_eq!(fixed.block_size(), Some(3));
    assert_eq!(
        fixed.to_value().cid().unwrap().to_string(),
        "bafyr4ifjhfafuddoqnqhunmjb2juahb4uv43saj55xkafcomaqvmsq5pji"
    );
    for file in [file, fixed] {
        let wire = file.to_value().encode().unwrap();
        let decoded = Value::decode_with_profile(&wire, DecodeProfile::Bdasl).unwrap();
        assert_eq!(ChunkedFile::from_value(decoded).unwrap(), file);
        for start in 0..=7 {
            for end in start..=7 {
                let expected = &data[start as usize..end as usize];
                assert_eq!(file.read_range(&cas, start, end).unwrap(), expected);
                let read = file
                    .read_range_async(&cas, start, end)
                    .now_or_never()
                    .unwrap();
                assert_eq!(read.unwrap(), expected);
            }
        }
        for (start, end) in [(2, 1), (8, 8), (0, u64::MAX)] {
            assert!(matches!(
                file.read_range(&cas, start, end),
                Err(Error::Invalid { .. })
            ));
        }
    }
}

#[derive(Default)]
struct Meter {
    store: MemoryCas,
    reads: Mutex<Vec<Cid>>,
    corrupt: bool,
}

impl Get for Meter {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        self.reads.lock().unwrap().push(*key);
        if self.corrupt {
            return Ok(Some("wrong".into()));
        }
        self.store.get_unchecked(key)
    }
}
impl AsyncGet for Meter {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}
impl Put for Meter {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        self.store.put(bytes)
    }
}
impl AsyncPut for Meter {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for Meter {}

#[test]
fn cold_reads_fetch_only_intersecting_blocks() {
    use futures_util::FutureExt;

    const BLOCK: usize = 64 << 10;
    let mut cas = Meter::default();
    let data: Vec<_> = (0..32u8)
        .flat_map(|n| std::iter::repeat_n(n, BLOCK))
        .collect();
    let file = ChunkedFile::store(
        &cas,
        &mut data.as_slice(),
        data.len() as u64,
        HashFn::Sha256.digest(&data),
        BLOCK,
    )
    .unwrap()
    .with_block_size(BLOCK)
    .unwrap();
    let file = ChunkedFile::from_value(file.to_value()).unwrap();
    for (start, end, indices) in [
        (1, 1, 0..0),
        (16 * BLOCK, 17 * BLOCK, 16..17),
        (16 * BLOCK + 1, 17 * BLOCK + 1, 16..18),
        (BLOCK, 31 * BLOCK, 1..31),
    ] {
        let keys: Vec<_> = file.blocks()[indices]
            .iter()
            .copied()
            .map(Cid::from)
            .collect();
        for asynchronous in [false, true] {
            let bytes = if asynchronous {
                file.read_range_async(&cas, start as u64, end as u64)
                    .now_or_never()
                    .unwrap()
            } else {
                file.read_range(&cas, start as u64, end as u64)
            };
            assert_eq!(bytes.unwrap(), &data[start..end]);
            assert_eq!(std::mem::take(&mut *cas.reads.lock().unwrap()), keys);
        }
    }
    cas.corrupt = true;
    assert!(matches!(
        file.read_range(&cas, 0, 1),
        Err(Error::Cas { .. })
    ));
}

#[test]
fn legacy_lengths_are_not_guessed_and_fixed_lengths_are_enforced() {
    let cas = MemoryCas::default();
    let blocks = [b"a".as_slice(), b"bcde", b"fg"];
    let links = blocks
        .iter()
        .map(|&data| cas.put(data.into()).unwrap())
        .collect();
    let legacy = ChunkedFile::new(7, HashFn::Sha256.digest(b"abcdefg"), links).unwrap();
    assert_eq!(legacy.read_range(&cas, 1, 6).unwrap(), "bcdef");
    for n in [0, 2, 4, ChunkedFile::MAX_BLOCK_SIZE + 1] {
        assert!(legacy.clone().with_block_size(n).is_err());
    }
    let file = legacy.with_block_size(3).unwrap();
    // All CIDs and even the whole-file digest are correct, but no block fits.
    for (start, end) in [(0, 1), (3, 4), (6, 7), (0, 7)] {
        assert!(matches!(
            file.read_range(&cas, start, end),
            Err(Error::Length)
        ));
    }
    assert!(matches!(file.reader().next_block(&cas), Err(Error::Length)));
}
