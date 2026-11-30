use std::io::{Cursor, Read};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bao::decode::SliceDecoder;
use bao::encode::SliceExtractor;
use covalence_cas_checked::{
    Cache, CheckedStream, Error, Evidence, IrohOutboard, IrohProof, Operation, Provider, Query,
    RangeLimits, Scope, View,
};
use covalence_lib_cid::range::{CheckedRange, Error as RangeError, verify_bao, verify_iroh};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;

const CHUNK: usize = 1024;
const GROUP: usize = 16 * CHUNK;
const BUDGET: usize = 8 * GROUP;
const LIMITS: RangeLimits = RangeLimits {
    proof_bytes: BUDGET,
    fallback_bytes: None,
};

fn fixture(len: usize) -> Fact<Blake3> {
    Fact::of(
        (0..len)
            .map(|i| (i ^ (i >> 8) ^ (i >> 13)) as u8)
            .collect::<Vec<_>>()
            .into(),
    )
}

fn view(provider: Arc<dyn Provider>) -> View {
    View::new(
        Scope::new(
            "reader".into(),
            "tenant".into(),
            "grant".into(),
            1,
            Instant::now() + Duration::from_secs(60),
        ),
        Arc::new(|_: &Scope, _: Operation, _: &Cid| Ok(())),
        provider,
    )
}

fn combined_slice(encoded: &[u8], range: Range<u64>) -> Vec<u8> {
    let mut result = Vec::new();
    SliceExtractor::new(Cursor::new(encoded), range.start, range.end - range.start)
        .read_to_end(&mut result)
        .unwrap();
    result
}

fn outboard_slice(payload: &[u8], outboard: &[u8], range: Range<u64>) -> Vec<u8> {
    let mut result = Vec::new();
    SliceExtractor::new_outboard(
        Cursor::new(payload),
        Cursor::new(outboard),
        range.start,
        range.end - range.start,
    )
    .read_to_end(&mut result)
    .unwrap();
    result
}

#[test]
fn official_bao_combined_and_outboard_slices_agree_with_iroh_and_whole_facts() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/range-wire.json"
    ))
    .unwrap();
    for case in vectors["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let len = case["len"].as_u64().unwrap();
        let range = case["start"].as_u64().unwrap()..case["stop"].as_u64().unwrap();
        assert_eq!(case["accepted"].as_bool(), Some(true), "{name}");

        let fact = fixture(len as usize);
        let raw = *fact.claim();
        let (combined, combined_hash) = bao::encode::encode(fact.bytes());
        let (bao_outboard, outboard_hash) = bao::encode::outboard(fact.bytes());
        assert_eq!(combined_hash.as_bytes(), raw.digest(), "{name}");
        assert_eq!(outboard_hash, combined_hash, "{name}");
        assert_eq!(combined_hash.to_hex().as_str(), case["root"], "{name}");

        let from_combined = combined_slice(&combined, range.clone());
        let from_outboard = outboard_slice(fact.bytes(), &bao_outboard, range.clone());
        assert_eq!(from_combined, from_outboard, "{name}");
        let edge = case["edge"]
            .as_str()
            .filter(|edge| !edge.is_empty())
            .map(|_| combined_slice(&combined, len - 1..len));
        let outboard = IrohOutboard::new(fact.clone(), BUDGET).unwrap();
        let wire = outboard.prove(range.clone(), BUDGET).unwrap();

        for (field, bytes) in [
            ("combined", combined.as_slice()),
            ("outboard", bao_outboard.as_slice()),
            ("slice", from_combined.as_slice()),
            ("iroh", wire.bytes.as_ref()),
        ] {
            assert_eq!(
                blake3::hash(bytes).to_hex().as_str(),
                case[field],
                "{name} {field}"
            );
        }
        if let Some(edge) = &edge {
            assert_eq!(blake3::hash(edge).to_hex().as_str(), case["edge"], "{name}");
        }
        let bao = verify_bao(raw, range.clone(), &from_combined, edge.as_deref(), BUDGET).unwrap();
        let iroh = view(Arc::new(outboard))
            .get_range(raw.into(), range.clone(), LIMITS)
            .unwrap()
            .unwrap();
        let expected = CheckedRange::from_fact(&fact.widen(), range).unwrap();
        assert_eq!(bao, expected, "Bao {name}");
        assert_eq!(iroh, bao, "Iroh {name}");
    }
}

#[test]
fn forged_bao_header_with_valid_interior_cannot_release_size_or_completion() {
    let fact = fixture(4 * CHUNK + 257);
    let raw = *fact.claim();
    let len = fact.bytes().len() as u64;
    let range = 1101..1201;
    let (combined, root) = bao::encode::encode(fact.bytes());
    let mut interior = combined_slice(&combined, range.clone());
    let edge = combined_slice(&combined, len - 1..len);
    assert_eq!(
        verify_bao(raw, range.clone(), &interior, Some(&edge), BUDGET)
            .unwrap()
            .extent()
            .len(),
        len
    );

    let false_len = len + 1;
    interior[..8].copy_from_slice(&false_len.to_le_bytes());
    let mut bytes = Vec::new();
    SliceDecoder::new(
        interior.as_slice(),
        &root,
        range.start,
        range.end - range.start,
    )
    .read_to_end(&mut bytes)
    .unwrap();
    assert_eq!(bytes, fact.bytes()[1101..1201]);

    let mut forged_edge = edge.clone();
    forged_edge[..8].copy_from_slice(&false_len.to_le_bytes());
    for edge in [None, Some(edge.as_slice()), Some(forged_edge.as_slice())] {
        assert_eq!(
            verify_bao(raw, range.clone(), &interior, edge, BUDGET),
            Err(RangeError::Proof)
        );
    }

    // The scoped Iroh path must also refuse an untrusted length with a valid interior.
    let proof = IrohOutboard::new(fact, BUDGET).unwrap();
    let mut claim = proof.prove(0..1, BUDGET).unwrap();
    claim.len = false_len;
    let reader = view(Arc::new(FixedProof(claim)));
    let mut edge_claim = proof.prove(len..len, BUDGET).unwrap();
    edge_claim.len = false_len;
    let edge_reader = view(Arc::new(FixedProof(edge_claim)));
    for request in [false_len..false_len, false_len..false_len + 1] {
        assert!(matches!(
            edge_reader.get_range(raw.into(), request, LIMITS),
            Err(Error::Corrupt)
        ));
    }
    assert!(matches!(
        reader.get_range(raw.into(), 0..1, LIMITS),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        reader.proof_stream(
            raw.into(),
            false_len,
            NonZeroU64::MIN,
            NonZeroUsize::new(false_len as usize).unwrap(),
            BUDGET
        ),
        Err(Error::Corrupt)
    ));

    let failed = std::iter::once(
        verify_bao(raw, range, &interior, Some(&forged_edge), BUDGET).map_err(Error::from),
    );
    let mut stream = CheckedStream::new(raw.into(), failed);
    assert!(matches!(stream.next(), Some(Err(Error::Corrupt))));
    assert!(stream.next().is_none());
    assert!(matches!(stream.finish(), Err(Error::Incomplete)));
}

struct FixedProof(IrohProof);

impl Provider for FixedProof {
    fn read(&self, _: &Query<'_>) -> Result<Option<Evidence>, Error> {
        panic!("unexpected whole-object fallback")
    }

    fn prove(&self, _: &Query<'_>, _: Range<u64>) -> Result<Option<IrohProof>, Error> {
        Ok(Some(self.0.clone()))
    }
}

#[test]
fn rejects_mismatching_right_edge_wrong_digest_offset_and_truncated_evidence() {
    let fact = fixture(2 * GROUP + 733);
    let raw = *fact.claim();
    let len = fact.bytes().len() as u64;
    let range = 5..23;
    let (combined, _) = bao::encode::encode(fact.bytes());
    let opening = combined_slice(&combined, range.clone());
    let edge = combined_slice(&combined, len - 1..len);
    let mut other = fact.bytes().to_vec();
    other[len as usize - 1] ^= 1;
    let other_edge = combined_slice(&bao::encode::encode(other).0, len - 1..len);
    assert!(verify_bao(raw, range.clone(), &opening, Some(&edge), BUDGET).is_ok());
    for (key, requested, interior, tail) in [
        (
            raw,
            range.clone(),
            opening.as_slice(),
            other_edge.as_slice(),
        ),
        (
            Blake3::of(b"wrong digest"),
            range.clone(),
            opening.as_slice(),
            edge.as_slice(),
        ),
        (raw, 1029..1047, opening.as_slice(), edge.as_slice()),
        (raw, range.clone(), &opening[..7], edge.as_slice()),
        (
            raw,
            range.clone(),
            &opening[..opening.len() - 1],
            edge.as_slice(),
        ),
        (
            raw,
            range.clone(),
            opening.as_slice(),
            &edge[..edge.len() - 1],
        ),
    ] {
        assert_eq!(
            verify_bao(key, requested, interior, Some(tail), BUDGET),
            Err(RangeError::Proof)
        );
    }

    let outboard = IrohOutboard::new(fact.clone(), BUDGET).unwrap();
    let proof = outboard.prove(range.clone(), BUDGET).unwrap();
    let reader = view(Arc::new(FixedProof(proof.clone())));
    assert_eq!(
        reader
            .get_range(raw.into(), range.clone(), LIMITS)
            .unwrap()
            .unwrap()
            .bytes()
            .as_ref(),
        &fact.bytes()[5..23]
    );
    assert!(matches!(
        reader.get_range(Blake3::of(b"wrong digest").into(), range.clone(), LIMITS),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        reader.get_range(raw.into(), 1029..1047, LIMITS),
        Err(Error::Corrupt)
    ));

    let mut bad = proof.bytes.to_vec();
    *bad.last_mut().unwrap() ^= 1;
    for bytes in [bad.into(), proof.bytes.slice(..proof.bytes.len() - 1)] {
        let reader = view(Arc::new(FixedProof(IrohProof { len, bytes })));
        assert!(matches!(
            reader.get_range(raw.into(), range.clone(), LIMITS),
            Err(Error::Corrupt)
        ));
    }
}

#[test]
fn length_and_interval_integer_boundaries_fail_closed() {
    let raw = Blake3::of(b"");
    for len in [i64::MAX as u64 + 1, u64::MAX] {
        assert_eq!(
            verify_bao(raw, 0..0, &len.to_le_bytes(), None, usize::MAX),
            Err(RangeError::Budget)
        );
        let reader = view(Arc::new(FixedProof(IrohProof {
            len,
            bytes: Bytes::new(),
        })));
        assert!(matches!(
            reader.get_range(raw.into(), 0..0, LIMITS),
            Err(Error::Budget)
        ));
    }
    let signed_limit = i64::MAX as u64;
    assert_eq!(
        verify_iroh(raw, signed_limit, signed_limit..u64::MAX, &[], usize::MAX),
        Err(RangeError::Proof)
    );
    assert_eq!(
        verify_iroh(raw, 0, u64::MAX..u64::MAX, &[], 0),
        Err(RangeError::Bounds)
    );
    assert_eq!(
        verify_bao(
            raw,
            0..signed_limit,
            &signed_limit.to_le_bytes(),
            None,
            BUDGET
        ),
        Err(RangeError::Budget)
    );
}

struct EvictableProof {
    cached: Mutex<Option<IrohProof>>,
    reload: IrohProof,
    reloads: AtomicUsize,
}

impl Provider for EvictableProof {
    fn read(&self, _: &Query<'_>) -> Result<Option<Evidence>, Error> {
        panic!("unexpected whole-object fallback")
    }

    fn prove(&self, _: &Query<'_>, _: Range<u64>) -> Result<Option<IrohProof>, Error> {
        let mut cached = self.cached.lock().unwrap();
        if cached.is_none() {
            self.reloads.fetch_add(1, Ordering::Relaxed);
            *cached = Some(self.reload.clone());
        }
        Ok(cached.clone())
    }
}

#[test]
fn proof_cache_eviction_rechecks_reloaded_bytes_and_refuses_corruption() {
    let fact = fixture(GROUP + 23);
    let key = (*fact.claim()).into();
    let range = 4..15;
    let proof = IrohOutboard::new(fact, BUDGET)
        .unwrap()
        .prove(range.clone(), BUDGET)
        .unwrap();
    let mut corrupted = proof.clone();
    corrupted.bytes.truncate(corrupted.bytes.len() - 1);

    for reload in [proof.clone(), corrupted] {
        let honest = reload.bytes == proof.bytes;
        let source = Arc::new(EvictableProof {
            cached: Mutex::new(Some(proof.clone())),
            reload,
            reloads: AtomicUsize::new(0),
        });
        let cache = Arc::new(Cache::new(source.clone(), 1, BUDGET));
        let reader = view(cache.clone());
        let checked = reader
            .get_range(key, range.clone(), LIMITS)
            .unwrap()
            .unwrap();
        assert_eq!(source.reloads.load(Ordering::Relaxed), 0);
        assert!(source.cached.lock().unwrap().take().is_some());
        let result = reader.get_range(key, range.clone(), LIMITS);
        if honest {
            assert_eq!(result.unwrap().unwrap(), checked);
        } else {
            assert!(matches!(result, Err(Error::Corrupt)));
        }
        assert_eq!(source.reloads.load(Ordering::Relaxed), 1);
        assert_eq!(cache.entries().unwrap(), 0);
    }
}
