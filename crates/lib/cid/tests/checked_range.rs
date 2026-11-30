#![cfg(feature = "checked-ranges")]

use std::io::{Cursor, Read};
use std::ops::Range;

use bao::decode::SliceDecoder;
use bao::encode::SliceExtractor;
use bao_tree::io::{outboard::PreOrderMemOutboard, sync::encode_ranges_validated};
use bao_tree::{BlockSize, ChunkNum, ChunkRanges};
use covalence_lib_cid::range::{CheckedRange, Error, verify_bao, verify_iroh};
use covalence_lib_cid::{Blake3, Fact, Sha256};
use covalence_lib_data::Bytes;

fn input(size: usize) -> Vec<u8> {
    (0..size)
        .map(|offset| (offset ^ (offset >> 9) ^ (offset >> 16)) as u8)
        .collect()
}

fn official(payload: &[u8], range: Range<u64>) -> Vec<u8> {
    let (combined, _) = bao::encode::encode(payload);
    let mut extractor =
        SliceExtractor::new(Cursor::new(combined), range.start, range.end - range.start);
    let mut slice = Vec::new();
    extractor.read_to_end(&mut slice).unwrap();
    slice
}

fn iroh(payload: &[u8], range: Range<u64>) -> Vec<u8> {
    let outboard = PreOrderMemOutboard::create(payload, BlockSize::from_chunk_log(4));
    let mut wanted = ChunkRanges::from(ChunkNum((payload.len() as u64).saturating_sub(1) / 1024)..);
    if !range.is_empty() {
        wanted |=
            ChunkRanges::from(ChunkNum(range.start / 1024)..ChunkNum(range.end.div_ceil(1024)));
    }
    let mut response = Vec::new();
    encode_ranges_validated(payload, &outboard, &wanted, &mut response).unwrap();
    response
}

#[test]
fn two_wire_formats_agree_with_full_object() {
    for size in [0, 1, 1023, 1024, 1025, 16_384, 16_385, 40_257, 65_536] {
        let payload = input(size);
        let len = size as u64;
        let key = Blake3::of(&payload);
        let fact = Fact::new(key, Bytes::from(payload.clone()))
            .unwrap()
            .widen();
        for range in [
            0..0,
            0..len,
            len..len,
            len / 4..len / 2,
            len.saturating_sub(1)..len,
        ] {
            let whole = CheckedRange::from_fact(&fact, range.clone()).unwrap();
            let iroh = verify_iroh(
                key,
                len,
                range.clone(),
                &iroh(&payload, range.clone()),
                1 << 20,
            )
            .unwrap();
            let edge = (len != 0
                && range.start.min(len - 1) / 1024 != (len - 1) / 1024
                && (range.is_empty() || (range.end - 1) / 1024 != (len - 1) / 1024))
                .then(|| official(&payload, len - 1..len));
            let bao = verify_bao(
                key,
                range.clone(),
                &official(&payload, range.clone()),
                edge.as_deref(),
                1 << 20,
            )
            .unwrap();
            assert_eq!(iroh, whole, "Iroh: len={len} range={range:?}");
            assert_eq!(bao, whole, "Bao: len={len} range={range:?}");
            assert_eq!(whole.interval(), range);
            assert_eq!(whole.extent().len(), len);
        }
    }
}

#[test]
fn empty_extent_requires_the_empty_digest_and_exact_framing() {
    let empty = Blake3::of(&[]);
    let nonempty = Blake3::of(b"not empty");
    let header = 0u64.to_le_bytes();
    assert_eq!(
        verify_bao(nonempty, 0..0, &header, None, 64),
        Err(Error::Proof)
    );
    assert_eq!(verify_iroh(nonempty, 0, 0..0, &[], 64), Err(Error::Proof));
    assert_eq!(
        verify_bao(empty, 0..0, &[0; 9], None, 64),
        Err(Error::Proof)
    );
    assert_eq!(verify_iroh(empty, 0, 0..0, &[0], 64), Err(Error::Proof));
}

#[test]
fn valid_interiors_do_not_allow_substituting_the_right_edge() {
    let payload = input(2 * 16_384 + 733);
    let len = payload.len() as u64;
    let key = Blake3::of(&payload);
    let range = 1101..1201;
    let mut other = payload.clone();
    *other.last_mut().unwrap() ^= 1;
    let opening = official(&payload, range.clone());
    let edge = official(&other, len - 1..len);
    assert_eq!(
        verify_bao(key, range.clone(), &opening, Some(&edge), 65_536),
        Err(Error::Proof)
    );
    let mut proof = iroh(&payload, range.clone());
    *proof.last_mut().unwrap() ^= 1;
    assert_eq!(
        verify_iroh(key, len, range, &proof, 65_536),
        Err(Error::Proof)
    );
}

#[test]
fn official_interior_opening_does_not_authenticate_a_false_extent() {
    let payload = input(4 * 1024 + 257);
    let len = payload.len() as u64;
    let range = 1101..1201;
    let key = Blake3::of(&payload);
    let mut interior = official(&payload, range.clone());
    let edge = official(&payload, len - 1..len);
    assert!(verify_bao(key, range.clone(), &interior, Some(&edge), 16_384).is_ok());

    let false_size = (len + 1).to_le_bytes();
    interior[..8].copy_from_slice(&false_size);
    let mut decoded = Vec::new();
    SliceDecoder::new(
        interior.as_slice(),
        &(*key.digest()).into(),
        range.start,
        range.end - range.start,
    )
    .read_to_end(&mut decoded)
    .unwrap();
    assert_eq!(decoded, payload[1101..1201]);
    assert_eq!(
        verify_bao(key, range.clone(), &interior, None, 16_384),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_bao(key, range.clone(), &interior, Some(&edge), 16_384),
        Err(Error::Proof)
    );
    let mut forged_edge = edge;
    forged_edge[..8].copy_from_slice(&false_size);
    assert_eq!(
        verify_bao(key, range, &interior, Some(&forged_edge), 16_384),
        Err(Error::Proof)
    );
}

#[test]
fn iroh_rejects_truncation_wrong_extent_key_offset_and_trailing_data() {
    let payload = input(2 * 16_384 + 733);
    let len = payload.len() as u64;
    let key = Blake3::of(&payload);
    let opening = 101..222;
    let mut proof = iroh(&payload, opening.clone());
    assert!(verify_iroh(key, len, opening.clone(), &proof, 65_536).is_ok());
    assert_eq!(
        verify_iroh(key, len, opening.clone(), &proof[..proof.len() - 1], 65_536),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_iroh(key, len + 1, opening.clone(), &proof, 65_536),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_iroh(key, len - 1, opening.clone(), &proof, 65_536),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_iroh(
            Blake3::of(b"different"),
            len,
            opening.clone(),
            &proof,
            65_536
        ),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_iroh(key, len, 2000..2020, &proof, 65_536),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_iroh(key, len, 0..u64::MAX, &proof, 65_536),
        Err(Error::Proof)
    );
    assert_eq!(
        verify_iroh(key, len, 0..u64::MAX, &iroh(&payload, len..len), 65_536),
        Err(Error::Bounds)
    );
    assert_eq!(
        verify_iroh(key, u64::MAX, opening.clone(), &proof, 65_536),
        Err(Error::Budget)
    );
    assert_eq!(
        verify_iroh(key, len, opening.clone(), &proof, proof.len()),
        Err(Error::Budget)
    );
    proof.push(0);
    assert_eq!(
        verify_iroh(key, len, opening, &proof, 65_536),
        Err(Error::Proof)
    );
}

#[test]
fn whole_fact_and_subrange_preserve_sha_and_absolute_offsets() {
    let fact = Fact::<Sha256>::of(Bytes::from_static(b"abcdef")).widen();
    let first = CheckedRange::from_fact(&fact, 2..5).unwrap();
    let second = first.subrange(3..5).unwrap();
    assert_eq!(second.bytes(), "de");
    assert_eq!(second.interval(), 3..5);
    assert_eq!(second.extent().key(), *fact.claim());
    assert_eq!(first.subrange(1..3), Err(Error::Bounds));
}
