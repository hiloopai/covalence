use std::{num::NonZeroUsize, sync::Arc};

use covalence_cas_bench::{CountingCas, Counts};
use covalence_cas_client::{
    BlockWalk, VerifiedCas, WriteBatch,
    exchange::{BlockTransfer, Limits},
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasExt, Error, Get, Put, PutDrisl};
use covalence_cas_xorb::{
    ChunkerConfig, CompressionScheme, XorbPackOptions, get_large_blob_bytes, put_large_blob_bytes,
};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use pollster::block_on;

fn backend() -> CountingCas {
    CountingCas::new(MemoryCas::default().into_dyn())
}

#[test]
fn counts_returned_bytes_not_requested_lengths_or_internal_fallbacks() -> Result<(), Error> {
    let store = backend();
    let absent = Blake3::of(b"absent").into();
    let key = block_on(store.aput("abc".into()))?;
    assert!(store.has(&key)?);
    assert_eq!(store.size(&key)?, Some(3));
    assert_eq!(store.get(&absent)?, None);
    assert_eq!(block_on(store.aget_range(&key, 2, 100))?.unwrap(), "c");
    assert_eq!(store.get_range_unchecked(&key, 3, 1)?.unwrap(), "");
    assert_eq!(store.get_facts(&[key, absent, key], 6)?.len(), 3);
    assert!(matches!(store.get_facts(&[key], 2), Err(Error::ByteLimit)));
    assert_eq!(
        store.take(),
        Counts {
            put: 1,
            get: 1,
            has: 1,
            size: 1,
            get_range: 2,
            get_many: 2,
            bytes_read: 7,
            bytes_written: 3,
            ..Counts::default()
        }
    );
    assert_eq!(store.take(), Counts::default());
    Ok(())
}

#[test]
fn transfer_probes_and_writes_once_per_batch() -> Result<(), BoxError> {
    for n in [2, 20] {
        let store = backend();
        let blocks: Vec<Bytes> = (0..n).map(|i| vec![i as u8; 64].into()).collect();
        let keys: Vec<Cid> = blocks.iter().map(|b| Blake3::of(b).into()).collect();
        let bytes = n as u64 * 64;
        let mut transfer = BlockTransfer::new(
            n,
            bytes,
            Limits {
                max_blocks: n,
                max_bytes: bytes,
                max_block_bytes: 64,
            },
        );
        assert_eq!(transfer.missing(&store, &keys)?, keys);
        assert_eq!(transfer.receive(&store, &keys, blocks)?, keys);
        assert!(transfer.missing(&store, &keys)?.is_empty());
        assert_eq!(
            store.take(),
            Counts {
                missing: 2,
                put_many: 1,
                bytes_written: bytes,
                ..Counts::default()
            },
            "n={n}"
        );
    }
    Ok(())
}

#[test]
fn wide_tree_costs_one_flush_and_one_read_per_level() -> Result<(), BoxError> {
    for n in [2, 20] {
        let store = Arc::new(backend());
        let writer = WriteBatch::new(store.clone(), 4096);
        let mut links = Vec::new();
        for i in 0..n {
            let key = writer.put(vec![i as u8].into())?;
            links.push(Value::Link(key.cast()?));
        }
        let root = Value::List(links).encode()?;
        let bytes = (root.len() + n) as u64;
        let cid = writer.put_bdasl(root.into())?;
        assert_eq!(writer.flush()?, n + 1);
        assert_eq!(
            store.take(),
            Counts {
                put_many: 1,
                bytes_written: bytes,
                ..Counts::default()
            },
            "n={n}"
        );

        let mut walk = BlockWalk::new(n + 1, bytes);
        walk.add_root(cid.into())?;
        let client = VerifiedCas::new(store.clone() as Arc<dyn Cas>);
        for expected in [1, n, 0] {
            assert_eq!(walk.next_batch(&client, NonZeroUsize::MAX)?.len(), expected);
        }
        assert_eq!(
            store.take(),
            Counts {
                get_many: 2,
                bytes_read: bytes,
                ..Counts::default()
            },
            "n={n}"
        );
    }
    Ok(())
}

#[test]
fn one_pack_and_manifest_regardless_of_slice_count() -> Result<(), BoxError> {
    const CHUNK: usize = 4096;
    let options = XorbPackOptions {
        chunker: ChunkerConfig::new(CHUNK, CHUNK, CHUNK)?,
        compression: CompressionScheme::None,
    };
    for n in [2, 20] {
        let store = backend();
        // Repeated chunks produce separate logical slices in a single physical pack.
        let data = vec![42; n * CHUNK];
        let (manifest, key) = put_large_blob_bytes(&store, &data, &options)?;
        assert_eq!(manifest.slices().len(), n);
        let writes = store.take();
        assert_eq!(writes.put, 2);
        assert_eq!(writes.calls(), 2);
        assert!(writes.bytes_written < (2 * CHUNK) as u64, "{writes:?}");
        assert_eq!(get_large_blob_bytes(&store, &key)?, data);
        assert_eq!(
            store.take(),
            Counts {
                get: 2,
                bytes_read: writes.bytes_written,
                ..Counts::default()
            },
            "n={n}"
        );
    }
    Ok(())
}
