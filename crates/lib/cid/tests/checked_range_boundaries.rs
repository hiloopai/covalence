#![cfg(feature = "checked-ranges")]

use std::io::{Cursor, Read};
use std::ops::Range;

use bao::encode::SliceExtractor;
use bao_tree::io::{outboard::PreOrderMemOutboard, sync::encode_ranges_validated};
use bao_tree::{BlockSize, ChunkNum, ChunkRanges};
use covalence_lib_cid::range::{CheckedRange, verify_bao, verify_iroh};
use covalence_lib_cid::{Blake3, Cid, Fact, Sha256};
use covalence_lib_data::Bytes;

fn assert_slice(checked: &CheckedRange, key: Cid, payload: &[u8], range: Range<usize>) {
    assert_eq!(checked.interval(), range.start as u64..range.end as u64);
    assert_eq!(checked.extent().key(), key);
    assert_eq!(checked.extent().len(), payload.len() as u64);
    assert_eq!(checked.extent().is_empty(), payload.is_empty());
    assert_eq!(checked.bytes().as_ref(), &payload[range]);
}

#[test]
fn narrowing_any_contained_interval_preserves_bytes_and_extent() {
    let input = b"absolute";
    for len in 0..=input.len() {
        let payload = &input[..len];
        let fact = Fact::<Sha256>::of(Bytes::copy_from_slice(payload)).widen();
        for start in 0..=len {
            for end in start..=len {
                let parent = CheckedRange::from_fact(&fact, start as u64..end as u64).unwrap();
                assert_slice(&parent, *fact.claim(), payload, start..end);
                for left in start..=end {
                    for right in left..=end {
                        let child = parent.subrange(left as u64..right as u64).unwrap();
                        assert_slice(&child, *fact.claim(), payload, left..right);
                    }
                }
            }
        }
    }
}

fn bao_slice(combined: &[u8], range: Range<usize>) -> Vec<u8> {
    let mut slice = Vec::new();
    SliceExtractor::new(
        Cursor::new(combined),
        range.start as u64,
        range.len() as u64,
    )
    .read_to_end(&mut slice)
    .unwrap();
    slice
}

#[test]
fn valid_wire_reads_at_chunk_group_and_eof_boundaries_match_plain_slices() {
    const CHUNK: usize = 1024;
    const GROUP: usize = 16 * CHUNK;
    let len = 2 * GROUP + 7;
    let payload: Vec<_> = (0..len).map(|index| (index ^ (index >> 8)) as u8).collect();
    let key = Blake3::of(&payload);
    let (combined, _) = bao::encode::encode(&payload);
    let last_byte = bao_slice(&combined, len - 1..len);
    let outboard = PreOrderMemOutboard::create(&payload[..], BlockSize::from_chunk_log(4));
    let last_chunk = (len - 1) / CHUNK;

    for range in [
        CHUNK - 1..CHUNK,
        CHUNK..CHUNK,
        CHUNK - 1..CHUNK + 1,
        GROUP - 1..GROUP + 1,
        GROUP..GROUP,
        2 * GROUP - 1..2 * GROUP,
        2 * GROUP - 1..len,
        2 * GROUP..len,
        len - 1..len,
        len..len,
    ] {
        let absolute = range.start as u64..range.end as u64;
        let slice = bao_slice(&combined, range.clone());
        let edge = (range.end <= last_chunk * CHUNK && range.start < last_chunk * CHUNK)
            .then_some(last_byte.as_slice());
        let bao = verify_bao(key, absolute.clone(), &slice, edge, 1 << 20).unwrap();
        assert_slice(&bao, key.into(), &payload, range.clone());

        let mut wanted = ChunkRanges::from(ChunkNum(last_chunk as u64)..);
        if !range.is_empty() {
            wanted |= ChunkRanges::from(
                ChunkNum((range.start / CHUNK) as u64)..ChunkNum(range.end.div_ceil(CHUNK) as u64),
            );
        }
        let mut response = Vec::new();
        encode_ranges_validated(&payload[..], &outboard, &wanted, &mut response).unwrap();
        let iroh = verify_iroh(key, len as u64, absolute, &response, 1 << 20).unwrap();
        assert_slice(&iroh, key.into(), &payload, range);
    }
}
