use std::{num::NonZeroUsize, sync::Mutex};

use covalence_cas_client::{ChunkedFile, file::Error};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Put;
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
