use std::{
    collections::BTreeSet,
    io::{self, Read},
    num::NonZeroUsize,
    sync::Mutex,
    thread,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, PutDrisl, ready,
};
use covalence_cas_xorb::*;
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

#[derive(Default)]
struct ObservedCas {
    memory: MemoryCas,
    reads: Mutex<Vec<Cid>>,
    corrupt: Option<Cid>,
}

impl Get for ObservedCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        self.reads.lock().unwrap().push(*key);
        if self.corrupt == Some(*key) {
            return Ok(Some(Bytes::from_static(b"wrong bytes")));
        }
        self.memory.get_unchecked(key)
    }
}

impl Put for ObservedCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        self.memory.put(bytes)
    }
}

impl AsyncGet for ObservedCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for ObservedCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for ObservedCas {}

fn random_bytes(data: &mut [u8]) {
    let mut state = 0xf24e_79a0_34d2_5897u64;
    for byte in data {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
}

#[test]
fn windows_follow_reordered_and_repeated_chunks_in_a_shared_pack() {
    let store = ObservedCas::default();
    let mut builder = XorbBuilder::new(CompressionScheme::None);
    for chunk in [b"sun".as_slice(), b"star", b"moon"] {
        builder.push_chunk(chunk).unwrap();
    }
    let wire = builder.finish().to_bytes();
    let pack = Blake3::of(&wire);
    store.put(wire.clone()).unwrap();
    let slices =
        [(1, 3, 8), (0, 1, 3), (2, 3, 4)].map(|(chunk_start, chunk_end, uncompressed_len)| {
            XorbSlice {
                xorb_cid: pack.into(),
                chunk_start,
                chunk_end,
                uncompressed_len,
            }
        });
    let blob = b"starmoonsunmoon";
    let manifest = BlobManifest::new(Blake3::of(blob), blob.len() as u64, slices.into()).unwrap();
    let cid = store.put_bdasl(manifest.encode().unwrap()).unwrap();
    let native = XorbStore::open(&store, &cid.into()).unwrap();
    store.reads.lock().unwrap().clear();
    assert_eq!(native.read_range(2, u64::MAX).unwrap(), &blob[2..]);
    assert_eq!(*store.reads.lock().unwrap(), [Cid::from(pack)]);

    let limit = NonZeroUsize::new(3).unwrap();
    for (start, end) in [(5, 5), (8, 7), (15, 20), (16, u64::MAX)] {
        assert!(manifest.windows(start..end, limit).next().is_none());
    }
    let windows = manifest.windows(2..u64::MAX, limit);
    drop(manifest);
    let reader = XorbReader::open_indexed(wire).unwrap();
    let pieces = windows.map(|window| {
        assert_eq!(window.xorb_cid(), pack);
        window.read(&reader).unwrap()
    });
    assert!(pieces.eq(["arm", "oon", "sun", "moo", "n"]));
}

#[test]
fn a_short_window_checks_the_entire_slice_before_writing() {
    let store = MemoryCas::default();
    let (packed, _) = put_large_blob_bytes(&store, b"sample", &XorbPackOptions::default()).unwrap();
    let mut slice = packed.slices()[0].clone();
    slice.uncompressed_len -= 1;
    let wire = store.get_unchecked(&slice.xorb_cid).unwrap().unwrap();
    let reader = XorbReader::open_indexed(wire).unwrap();
    let manifest = BlobManifest::new(Blake3::of(b"sampl"), 5, vec![slice]).unwrap();
    let window = manifest.windows(0..1, NonZeroUsize::MIN).next().unwrap();
    assert!(matches!(window.read(&reader), Err(Error::Integrity { .. })));

    let cid = store.put_bdasl(manifest.encode().unwrap()).unwrap();
    let mut output = Vec::new();
    assert!(matches!(
        get_large_blob(&store, &cid.into(), &mut output),
        Err(Error::Integrity { .. })
    ));
    assert!(output.is_empty());
}

#[test]
fn large_blob_packs_deduplicate_and_read_only_intersecting_packs() {
    const MIB: usize = 1024 * 1024;
    let mut blob = vec![0; 70 * MIB];
    random_bytes(&mut blob[12 * MIB..69 * MIB]);
    for (i, word) in blob[69 * MIB..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        word.copy_from_slice(&((i as f32) / 32.0).to_le_bytes());
    }
    let mut store = ObservedCas::default();
    // Literal encoding isolates the storage savings due to deduplication.
    let options = XorbPackOptions {
        compression: CompressionScheme::None,
        ..XorbPackOptions::default()
    };
    let (manifest, cid) = put_large_blob_bytes(&store, &blob, &options).unwrap();
    let mut packs = BTreeSet::new();
    let mut first_pack_len = 0;
    let first_cid = manifest.slices()[0].xorb_cid;
    for slice in manifest.slices() {
        packs.insert(slice.xorb_cid);
        if slice.xorb_cid == first_cid {
            first_pack_len += slice.uncompressed_len;
        }
    }
    assert!(packs.len() >= 2);
    let stored_bytes: usize = packs
        .iter()
        .map(|pack| {
            let value = store.memory.get_unchecked(pack).unwrap().unwrap();
            assert!(value.len() <= MAX_XORB_BYTES);
            assert_eq!(*pack, Blake3::of(&value).into());
            value.len()
        })
        .sum();
    assert!(stored_bytes < blob.len());
    assert_eq!(manifest.blob_cid(), Blake3::of(&blob));
    assert_eq!(manifest.total_bytes(), blob.len() as u64);
    assert_eq!(
        BlobManifest::decode(&manifest.encode().unwrap()).unwrap(),
        manifest
    );
    let restored = get_large_blob_bytes(&store, &cid).unwrap();
    assert_eq!(restored.as_ref(), blob);
    let boundary_between_chunks = chunk_bytes(&blob, options.chunker).next().unwrap().len() as u64;
    let size = manifest.total_bytes();
    let reader = XorbStore::open(&store, &cid).unwrap();
    for (start, len, expected_fetches) in [
        (0, 29, 1),
        (31, 29, 1),
        (boundary_between_chunks - 10, 30, 1),
        (first_pack_len - 10, 30, 2),
        (size - 10, 30, 1),
        (size + 10, u64::MAX, 0),
    ] {
        store.reads.lock().unwrap().clear();
        let actual = reader.read_range(start, len).unwrap();
        assert_eq!(
            actual.as_ref(),
            &blob[start.min(size) as usize..start.saturating_add(len).min(size) as usize]
        );
        let reads = store.reads.lock().unwrap();
        assert_eq!(reads.len(), expected_fetches);
    }
    store.corrupt = Some(first_cid);
    assert!(read_large_blob_range(&store, &cid, 0, 1).is_err());
    assert_eq!(
        read_large_blob_range(&store, &cid, first_pack_len, 1)
            .unwrap()
            .as_ref(),
        &blob[first_pack_len as usize..first_pack_len as usize + 1]
    );
}

#[test]
fn streaming_fastcdc_matches_slice_and_retries_interruptions() {
    struct ShortReads<'a> {
        data: &'a [u8],
        interrupt: bool,
    }
    impl Read for ShortReads<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.interrupt = !self.interrupt;
            if self.interrupt {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let limit = out.len().min(251);
            self.data.read(&mut out[..limit])
        }
    }
    let mut data = vec![0; 300_001];
    random_bytes(&mut data);
    let config = ChunkerConfig::default();
    let stream = chunk_reader(
        ShortReads {
            data: &data,
            interrupt: false,
        },
        config,
    );
    assert!(
        stream
            .map(Result::unwrap)
            .eq(chunk_bytes(&data, config).map(<[u8]>::to_vec))
    );
    assert!(ChunkerConfig::new(65, 256, 1024).is_err());
    assert!(ChunkerConfig::new(8192, 4096, 131072).is_err());
    assert!(ChunkerConfig::new(8192, 65536, 131074).is_err());
}

#[test]
fn concurrent_pack_builders_and_readers() {
    thread::scope(|scope| {
        for scheme in [
            CompressionScheme::None,
            CompressionScheme::Lz4,
            CompressionScheme::ByteGrouping4Lz4,
            CompressionScheme::Auto,
        ] {
            for worker in 0..3 {
                scope.spawn(move || {
                    let data: Vec<_> = (0..4001)
                        .flat_map(|n| ((n as f32) / (worker + 1) as f32).to_le_bytes())
                        .chain([71, 72, 73])
                        .collect();
                    for other in [b"first".as_slice(), b"second"] {
                        let mut builder = XorbBuilder::new(scheme);
                        assert_eq!(builder.push_chunk(&data).unwrap(), Some(0));
                        assert_eq!(builder.push_chunk(other).unwrap(), Some(1));
                        assert_eq!(builder.push_chunk(&data).unwrap(), Some(0));
                        let wire = builder.finish().to_bytes();
                        let object = XorbObject::parse(wire).unwrap();
                        assert_eq!(object.reader().decompress_chunk(0).unwrap().as_ref(), data);
                        assert_eq!(
                            object
                                .reader()
                                .read_byte_range(data.len() - 2, 4)
                                .unwrap()
                                .as_ref(),
                            [72, 73, other[0], other[1]]
                        );
                    }
                });
            }
        }
    });
}

#[test]
fn malformed_wire_and_lazy_payload_verification() {
    let mut builder = XorbBuilder::new(CompressionScheme::None);
    builder.push_chunk(b"first").unwrap();
    builder.push_chunk(b"second").unwrap();
    let object = builder.finish();
    let wire = object.to_bytes();
    let bare = object.chunk_stream();
    for len in [1, 7, 8, 9, bare.len() + 2, wire.len() - 1] {
        assert!(XorbObject::parse(wire.slice(..len)).is_err());
    }
    for (index, value) in [(0, 1), (4, 99), (4, 200), (5, 0), (7, 3)] {
        let mut bad = bare.to_vec();
        bad[index] = value;
        assert!(XorbObject::parse(bad.into()).is_err());
    }
    assert!(matches!(
        XorbChunkHeader::decode(&[0, 1, 0, 0, 1, 1, 0, 2]),
        Err(Error::Limit { .. })
    ));
    assert!(XorbReader::open(vec![0; MAX_XORB_BYTES + 1].into()).is_err());
    let mut bad = wire.to_vec();
    bad[8 + 5 + 8] ^= 1;
    let bad: Bytes = bad.into();
    let reader = XorbReader::open_indexed(bad.clone()).unwrap();
    assert_eq!(reader.read_byte_range(1, 2).unwrap(), "ir");
    assert!(reader.decompress_chunk(1).is_err());
    assert!(XorbObject::parse(bad).is_err());
    let mut bad_footer = wire.to_vec();
    bad_footer[bare.len() + 8] ^= 1;
    assert!(XorbReader::open_indexed(bad_footer.into()).is_err());

    let mut compressed = XorbBuilder::new(CompressionScheme::Lz4);
    compressed.push_chunk(&[1; 2000]).unwrap();
    let frame = compressed.finish().chunk_stream();
    let header = XorbChunkHeader::decode(&frame[..8]).unwrap();
    assert_eq!(header.scheme(), CompressionScheme::Lz4);
    let mut broken = frame.to_vec();
    broken[14] ^= 1; // Frame descriptor checksum.
    assert!(XorbObject::parse(broken.into()).is_err());
    let mut truncated = frame[..frame.len() - 4].to_vec();
    truncated[..8].copy_from_slice(
        &XorbChunkHeader::new(
            CompressionScheme::Lz4,
            header.compressed_len() - 4,
            header.uncompressed_len(),
        )
        .unwrap()
        .encode(),
    );
    assert!(XorbObject::parse(truncated.into()).is_err());
    let mut wrong_size = frame.to_vec();
    wrong_size[..8].copy_from_slice(
        &XorbChunkHeader::new(CompressionScheme::Lz4, header.compressed_len(), 10)
            .unwrap()
            .encode(),
    );
    assert!(XorbObject::parse(wrong_size.into()).is_err());
}

#[test]
fn cap_counts_and_empty_blob_round_trips() {
    let mut builder = XorbBuilder::new(CompressionScheme::None);
    for i in 0..MAX_XORB_CHUNKS {
        assert_eq!(
            builder.push_chunk(&(i as u32).to_le_bytes()).unwrap(),
            Some(i as u32)
        );
    }
    assert_eq!(builder.push_chunk(b"extra").unwrap(), None);
    assert_eq!(builder.push_chunk(&0u32.to_le_bytes()).unwrap(), Some(0));
    assert_eq!(builder.finish().reader().chunk_count(), MAX_XORB_CHUNKS);

    let store = MemoryCas::default();
    let (empty, empty_cid) =
        put_large_blob_bytes(&store, b"", &XorbPackOptions::default()).unwrap();
    assert!(empty.slices().is_empty());
    assert_eq!(store.len(), 1);
    assert!(get_large_blob_bytes(&store, &empty_cid).unwrap().is_empty());
    let (manifest, _) =
        put_large_blob_bytes(&store, b"short", &XorbPackOptions::default()).unwrap();
    let false_manifest = BlobManifest::new(
        Blake3::of(b"wrong"),
        manifest.total_bytes(),
        manifest.slices().to_vec(),
    )
    .unwrap();
    let false_cid = store.put_bdasl(false_manifest.encode().unwrap()).unwrap();
    assert!(matches!(
        get_large_blob_bytes(&store, &false_cid.into()),
        Err(Error::Integrity { .. })
    ));
}
