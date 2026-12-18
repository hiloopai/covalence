use std::io::{Cursor, Read};

use covalence_cas_car::{
    CarLimits, CarStreamReader, CarV2Reader, CarV2WriteOptions, Error, IndexFormat, export_blocks,
    export_closure, from_iroh_cid, import_car, to_iroh_cid, write_car_v2_to_vec,
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{GetExt, Put};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use futures::executor::block_on;

fn block(hash: HashFn, codec: Codec, bytes: impl Into<Bytes>) -> Fact {
    let bytes = bytes.into();
    let cid = Cid::<Bdasl>::of(codec, hash, &bytes);
    Fact::new(cid.into(), bytes).unwrap()
}

fn raw(bytes: &'static [u8]) -> Fact {
    block(HashFn::Blake3, Codec::Raw, bytes)
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn archive(facts: &[Fact]) -> Vec<u8> {
    write_car_v2_to_vec(&[*facts[0].claim()], facts, &CarV2WriteOptions::default()).unwrap()
}

fn stream(bytes: &[u8], limits: &CarLimits) -> Result<Vec<Fact>, Error> {
    struct ForwardOnly<'a>(&'a [u8]);

    impl Read for ForwardOnly<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            // Deliberately fragment every multibyte frame.
            let n = buf.len().min(3);
            self.0.read(&mut buf[..n])
        }
    }

    CarStreamReader::open(ForwardOnly(bytes), limits)?.collect()
}

#[test]
fn envelope_and_inner_car_match_the_wire_layout() {
    let facts = [raw(b"hello"), raw(b"")];
    let bytes = archive(&facts);
    assert_eq!(
        &bytes[..11],
        &[
            0x0a, 0xa1, 0x67, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6f, 0x6e, 0x02
        ]
    );
    assert_eq!(bytes[11], 0x80);
    assert_eq!(&bytes[12..27], &[0; 15]);
    assert_eq!(&bytes[27..35], &51_u64.to_le_bytes());
    let index = le64(&bytes, 43) as usize;
    assert_eq!(&bytes[35..43], &((index - 51) as u64).to_le_bytes());
    assert_eq!(&bytes[43..51], &(index as u64).to_le_bytes());

    let payload = &bytes[51..index];
    let mut upstream = block_on(iroh_car::CarReader::new(payload)).unwrap();
    assert_eq!(
        upstream.header().roots(),
        &[to_iroh_cid(facts[0].claim()).unwrap()]
    );
    for fact in &facts {
        let (cid, data) = block_on(upstream.next_block()).unwrap().unwrap();
        assert_eq!(&from_iroh_cid(&cid).unwrap(), fact.claim());
        assert_eq!(data.as_slice(), fact.bytes().as_ref());
    }
    assert!(block_on(upstream.next_block()).unwrap().is_none());

    // One multihash-code bucket containing one width bucket with two records.
    assert_eq!(&bytes[index..index + 6], &[0x81, 0x08, 1, 0, 0, 0]);
    assert_eq!(le64(&bytes, index + 6), 0x1e);
    assert_eq!(&bytes[index + 14..index + 22], &[1, 0, 0, 0, 40, 0, 0, 0]);
    assert_eq!(le64(&bytes, index + 22), 80);
    let first_section = 1 + u64::from(payload[0]);
    let second_section = first_section + 1 + u64::from(payload[first_section as usize]);
    let mut records = [
        (facts[0].claim().digest(), first_section),
        (facts[1].claim().digest(), second_section),
    ];
    records.sort_unstable();
    for (record, (digest, offset)) in bytes[index + 30..].as_chunks::<40>().0.iter().zip(records) {
        assert_eq!(&record[..32], digest);
        assert_eq!(le64(record, 32), offset);
    }

    let store = MemoryCas::default();
    let report = import_car(&store, payload, &CarLimits::default()).unwrap();
    assert_eq!(report.version, 1);
    assert_eq!(report.roots, [*facts[0].claim()]);
    assert_eq!(report.total_bytes, 5);
    assert_eq!(report.block_count, 2);
    assert_eq!(stream(&bytes, &CarLimits::default()).unwrap(), facts);
}

#[test]
fn chunk_index_must_fill_the_supplied_extent_and_end_at_eof() {
    let fact = raw(b"hello");
    let mut bytes = archive(std::slice::from_ref(&fact));
    let size = bytes.len() as u64;
    let limits = CarLimits::default();
    bytes.push(0);
    for (input, declared) in [(&bytes[..bytes.len() - 1], size + 1), (&bytes[..], size)] {
        let mut reader =
            CarStreamReader::open_chunk(input, declared, fact.claim(), &limits).unwrap();
        assert_eq!(reader.next().unwrap().unwrap(), fact);
        assert!(reader.next().unwrap().is_err());
        assert!(reader.next().is_none());
    }
}

#[test]
fn both_index_formats_resolve_exact_cids_and_duplicates() {
    let a = raw(b"same");
    let alias = block(HashFn::Blake3, Codec::Drisl, a.bytes().clone());
    let b = block(HashFn::Sha256, Codec::Raw, a.bytes().clone());
    let facts = [a.clone(), b.clone(), alias, a];
    for index in [
        Some(IndexFormat::IndexSorted),
        Some(IndexFormat::MultihashIndexSorted),
        None,
    ] {
        let options = CarV2WriteOptions {
            index,
            ..Default::default()
        };
        let bytes = write_car_v2_to_vec(&[*b.claim()], &facts, &options).unwrap();
        let mut r = CarV2Reader::open(Cursor::new(&bytes), &options.limits).unwrap();
        assert_eq!(r.index().map(|i| i.format()), index);
        assert_eq!(r.index().map(|i| i.len()), index.map(|_| 4));
        assert_eq!(r.roots(), &[*b.claim()]);
        assert_eq!(r.header().unwrap().is_fully_indexed(), index.is_some());
        for fact in &facts {
            assert_eq!(r.get_fact(fact.claim()).unwrap().as_ref(), Some(fact));
        }
        assert!(r.get_block(raw(b"absent").claim()).unwrap().is_none());
        assert_eq!(r.blocks().collect::<Result<Vec<_>, _>>().unwrap(), facts);
        assert_eq!(stream(&bytes, &options.limits).unwrap(), facts);
    }
}

#[test]
fn closure_round_trip_follows_nested_links_in_deterministic_order() {
    let store = MemoryCas::default();
    let leaf = raw(b"leaf");
    let leaf_link = Value::Link(leaf.claim().cast().unwrap());
    let child = block(
        HashFn::Blake3,
        Codec::Drisl,
        Value::List(vec![leaf_link.clone()]).encode().unwrap(),
    );
    let root = block(
        HashFn::Blake3,
        Codec::Drisl,
        Value::List(vec![
            Value::List(vec![Value::Link(child.claim().cast().unwrap())]),
            leaf_link.clone(),
            leaf_link,
        ])
        .encode()
        .unwrap(),
    );
    let facts = [root, child, leaf];
    let cids = facts.each_ref().map(|fact| *fact.claim());
    for fact in &facts {
        store.put_fact(fact.clone()).unwrap();
    }
    let options = CarV2WriteOptions::default();
    let bytes = export_closure(&store, &cids[..1], &options).unwrap();
    assert_eq!(
        bytes,
        export_blocks(&store, &cids[..1], &cids, &options).unwrap()
    );
    let fresh = MemoryCas::default();
    let report = import_car(&fresh, bytes.as_slice(), &options.limits).unwrap();
    assert_eq!(report.version, 2);
    assert_eq!(report.roots, cids[..1]);
    assert_eq!(report.cids, cids);
    for fact in facts {
        assert_eq!(fresh.get_fact(fact.claim()).unwrap(), Some(fact));
    }
    let limited = CarV2WriteOptions {
        limits: CarLimits {
            max_blocks: 2,
            ..options.limits
        },
        ..options
    };
    assert!(matches!(
        export_closure(&store, &cids[..1], &limited),
        Err(Error::Limit { .. })
    ));
}

#[test]
fn large_sections_work_in_both_readers() {
    let fact = block(HashFn::Blake3, Codec::Raw, vec![42; 5 * 1024 * 1024]);
    let bytes = archive(std::slice::from_ref(&fact));
    let limits = CarLimits::default();
    let mut r = CarV2Reader::open(Cursor::new(&bytes), &limits).unwrap();
    assert_eq!(r.get_fact(fact.claim()).unwrap().as_ref(), Some(&fact));
    let mut forward = CarStreamReader::open(bytes.as_slice(), &limits).unwrap();
    assert_eq!(forward.next().unwrap().unwrap(), fact);
    assert!(forward.next().is_none());
}

#[test]
fn import_rejects_a_bad_digest_before_storing_the_block() {
    let good = raw(b"good");
    let bad = raw(b"bad");
    let mut bytes = archive(&[good.clone(), bad.clone()]);
    let index = le64(&bytes, 43) as usize;
    bytes[index - 1] ^= 1;
    let limits = CarLimits::default();
    let mut r = CarV2Reader::open(Cursor::new(&bytes), &limits).unwrap();
    assert!(matches!(r.get_block(bad.claim()), Err(Error::Cid { .. })));
    let store = MemoryCas::default();
    assert!(matches!(
        import_car(&store, bytes.as_slice(), &limits),
        Err(Error::Cid { .. })
    ));
    assert_eq!(store.get_fact(good.claim()).unwrap(), Some(good));
    assert!(store.get_fact(bad.claim()).unwrap().is_none());
}

#[test]
fn malformed_envelopes_sections_and_indexes_are_rejected() {
    let bytes = archive(&[raw(b"test"), raw(b"second")]);
    let data = 51;
    let block = data + 1 + bytes[data] as usize;
    let index = le64(&bytes, 43) as usize;
    let limits = CarLimits::default();
    let reject = |bytes: &[u8]| {
        assert!(stream(bytes, &limits).is_err());
        assert!(
            CarV2Reader::open(Cursor::new(bytes), &limits)
                .and_then(|mut r| r.blocks().collect::<Result<Vec<_>, _>>())
                .is_err()
        );
    };
    let mutate = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = bytes.clone();
        edit(&mut bytes);
        reject(&bytes);
    };
    mutate(&|b| b[10] = 3);
    mutate(&|b| b[11] = 2);
    mutate(&|b| b[27..35].copy_from_slice(&50_u64.to_le_bytes()));
    mutate(&|b| b[35..43].copy_from_slice(&u64::MAX.to_le_bytes()));
    mutate(&|b| {
        b[11] = 0;
        let size = (b.len() as u64).to_le_bytes();
        b[35..43].copy_from_slice(&size);
        b[43..51].fill(0);
    });
    mutate(&|b| b[43..51].copy_from_slice(&((index - 1) as u64).to_le_bytes()));
    mutate(&|b| b[block] = 0x7f);
    mutate(&|b| b[block..block + 10].fill(0x80));
    mutate(&|b| b[index] = 0x82);
    mutate(&|b| {
        b[index + 62..index + 70].copy_from_slice(&((block - data + 1) as u64).to_le_bytes())
    });
    reject(&bytes[..index - 1]);
    reject(&bytes[..bytes.len() - 1]);
    assert!(stream(&[0x80], &limits).is_err());
}

#[test]
fn limits_are_enforced_at_every_boundary() {
    let bytes = archive(&[raw(b"test"), raw(b"second")]);
    let defaults = CarLimits::default();
    let index = le64(&bytes, 43);
    for limits in [
        CarLimits {
            max_header_size: 1,
            ..defaults
        },
        CarLimits {
            max_section_size: 38,
            ..defaults
        },
        CarLimits {
            max_blocks: 1,
            ..defaults
        },
        CarLimits {
            max_total_bytes: index - 1,
            ..defaults
        },
        CarLimits {
            max_index_size: 2,
            ..defaults
        },
    ] {
        assert!(matches!(stream(&bytes, &limits), Err(Error::Limit { .. })));
        assert!(matches!(
            CarV2Reader::open(Cursor::new(&bytes), &limits)
                .and_then(|mut r| r.blocks().collect::<Result<Vec<_>, _>>()),
            Err(Error::Limit { .. })
        ));
    }
    let payload = &bytes[51..index as usize];
    let limits = CarLimits {
        max_total_bytes: payload.len() as u64,
        ..defaults
    };
    assert_eq!(stream(payload, &limits).unwrap().len(), 2);
    let mut extra = payload.to_vec();
    extra.push(1);
    assert!(matches!(stream(&extra, &limits), Err(Error::Limit { .. })));
}

#[test]
fn padded_envelope_offsets_are_relative_to_the_archive_and_payload() {
    let fact = raw(b"padded");
    let archive = archive(std::slice::from_ref(&fact));
    let index = le64(&archive, 43) as usize;
    let mut padded = archive[..51].to_vec();
    padded[27..35].copy_from_slice(&54_u64.to_le_bytes());
    padded[43..51].copy_from_slice(&((index + 5) as u64).to_le_bytes());
    padded.extend_from_slice(&[0; 3]);
    padded.extend_from_slice(&archive[51..index]);
    padded.extend_from_slice(&[0; 2]);
    padded.extend_from_slice(&archive[index..]);
    let limits = CarLimits::default();
    assert_eq!(
        stream(&padded, &limits).unwrap(),
        std::slice::from_ref(&fact)
    );
    let mut input = Cursor::new([b"prefix".as_slice(), &padded].concat());
    input.set_position(6);
    let mut r = CarV2Reader::open(input, &limits).unwrap();
    assert_eq!(r.get_fact(fact.claim()).unwrap().as_ref(), Some(&fact));
}

#[test]
fn readers_accept_the_legacy_fully_indexed_bit() {
    let fact = raw(b"legacy flag");
    let mut bytes = archive(std::slice::from_ref(&fact));
    bytes[11] = 0x01;

    let limits = CarLimits::default();
    let mut reader = CarV2Reader::open(Cursor::new(&bytes), &limits).unwrap();
    assert!(reader.header().unwrap().is_fully_indexed());
    assert_eq!(reader.get_fact(fact.claim()).unwrap().as_ref(), Some(&fact));
    let mut stream = CarStreamReader::open(bytes.as_slice(), &limits).unwrap();
    assert!(stream.header().unwrap().is_fully_indexed());
    assert_eq!(stream.next().unwrap().unwrap(), fact);
    assert!(stream.next().is_none());
}

#[test]
fn partial_indexes_may_omit_sections_but_the_fully_indexed_flag_requires_them() {
    let facts = [raw(b"first"), raw(b"second")];
    let mut bytes = archive(&facts);
    let index = le64(&bytes, 43) as usize;
    let omitted = &bytes[bytes.len() - 40..bytes.len() - 8];
    let missing = facts
        .iter()
        .find(|fact| fact.claim().digest() == omitted)
        .unwrap();
    let present = facts
        .iter()
        .find(|fact| fact.claim() != missing.claim())
        .unwrap();
    bytes.truncate(bytes.len() - 40);
    bytes[index + 22..index + 30].copy_from_slice(&40_u64.to_le_bytes());

    let limits = CarLimits::default();
    assert!(stream(&bytes, &limits).is_err());
    assert!(CarV2Reader::open(Cursor::new(&bytes), &limits).is_err());

    bytes[11] = 0;
    let mut reader = CarV2Reader::open(Cursor::new(&bytes), &limits).unwrap();
    assert_eq!(reader.index().unwrap().offsets(present.claim()).count(), 1);
    assert_eq!(reader.index().unwrap().offsets(missing.claim()).count(), 0);
    assert_eq!(
        reader.get_fact(present.claim()).unwrap().as_ref(),
        Some(present)
    );
    assert!(reader.get_fact(missing.claim()).unwrap().is_none());
    assert_eq!(stream(&bytes, &limits).unwrap(), facts);
}

#[test]
fn a_failed_destination_write_prevents_finalization() {
    use covalence_cas_car::CarV2Writer;
    use std::{
        cell::Cell,
        io::{self, Seek, SeekFrom, Write},
        rc::Rc,
    };

    struct Sink {
        cursor: Cursor<Vec<u8>>,
        budget: Rc<Cell<usize>>,
    }

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let remaining = self.budget.get();
            if remaining == 0 {
                return Err(io::Error::other("destination is full"));
            }
            let n = self.cursor.write(&bytes[..bytes.len().min(remaining)])?;
            self.budget.set(remaining - n);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Sink {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(pos)
        }
    }

    let budget = Rc::new(Cell::new(4096));
    let sink = Sink {
        cursor: Cursor::new(Vec::new()),
        budget: budget.clone(),
    };
    let fact = raw(b"one block");
    let mut writer =
        CarV2Writer::new(sink, &[*fact.claim()], &CarV2WriteOptions::default()).unwrap();
    budget.set(3);
    assert!(matches!(writer.write_fact(&fact), Err(Error::Io { .. })));
    budget.set(4096);
    assert!(writer.write_fact(&fact).is_err());
    assert!(writer.finish().is_err());
}
