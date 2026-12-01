use std::collections::BTreeMap;

use covalence_cas_prolly::{
    BranchPack, Child, CidDict, CompactBranch, Error, Layout, LexiconLayout, Node, PackBranch,
    PackHeader, SlotId,
};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_data::Bytes;
use proptest::{prelude::*, test_runner::RngSeed};

fn cid(n: u16) -> Cid<Bdasl> {
    Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &n.to_le_bytes())
}

fn child(key: &[u8], count: u64, cid: Cid<Bdasl>) -> Child {
    Child {
        key: Bytes::copy_from_slice(key),
        count,
        cid,
    }
}

fn assert_children(actual: &[Child], expected: &[Child]) {
    assert_eq!(actual.len(), expected.len());
    for (a, b) in actual.iter().zip(expected) {
        assert_eq!((&a.key, a.count, a.cid), (&b.key, b.count, b.cid));
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x56a92cda),
        ..ProptestConfig::default()
    })]

    #[test]
    fn compact_keys_and_lookup(
        prefix in prop::collection::vec(any::<u8>(), 0..=256),
        entries in prop::collection::btree_map(
            prop::collection::vec(any::<u8>(), 0..=32),
            (any::<u64>(), 0u16..12),
            1..=512,
        ),
    ) {
        let ceiling = u64::MAX / entries.len() as u64;
        let children: Vec<_> = entries.into_iter().map(|(suffix, (count, n))| {
            child(&[&prefix[..], &suffix].concat(), 1 + count % ceiling, cid(n))
        }).collect();
        let mut dict = CidDict::default();
        let branch = CompactBranch::from_children(&children, &mut dict).unwrap();
        assert_children(&branch.to_children(&dict).unwrap(), &children);
        assert_eq!(branch.total_count(), children.iter().map(|child| child.count).sum::<u64>());
        let mut scratch = Vec::new();
        for (i, child) in children.iter().enumerate() {
            branch.key_into(i, &mut scratch);
            assert_eq!(scratch, child.key);
            let mut after = child.key.to_vec();
            after.push(0);
            for query in [&[][..], &child.key, &after, &child.key[..child.key.len().saturating_sub(1)], &[255; 289]] {
                let expected = children.iter().enumerate().rfind(|(_, c)| c.key.as_ref() <= query).map(|(i, _)| i);
                assert_eq!(branch.child_for(query), expected);
            }
        }
        branch.release(&mut dict);
        assert!(dict.is_empty());
    }

    #[test]
    fn pack_diff_chain_matches_canonical_wire(
        data in prop::collection::btree_map(
            prop::collection::vec(any::<u8>(), 0..=64), (1u32..u32::MAX, 0u16..32), 3..=100,
        ),
    ) {
        let revisions: Vec<_> = (0..4).map(|revision| {
            let mut entries = data.clone();
            for key in data.keys().take(revision) {
                entries.remove(key);
            }
            entries.insert(vec![255; revision], (1, revision as u16));
            revision_children(entries)
        }).collect();
        let inputs: Vec<_> = revisions.iter().enumerate().map(|(i, children)| PackBranch {
            children,
            parent_or_base: i.checked_sub(1),
        }).collect();
        let bytes = BranchPack::encode(&inputs).unwrap();
        let decoded = BranchPack::decode(&bytes).unwrap();
        assert_eq!(decoded.len(), revisions.len());
        for (actual, original) in decoded.into_iter().zip(revisions) {
            assert_children(&actual, &original);
            let original = wire(original);
            let actual = wire(actual);
            assert_eq!(&actual, &original);
            assert_eq!(
                Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &actual),
                Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &original),
            );
        }
    }
}

fn revision_children(entries: BTreeMap<Vec<u8>, (u32, u16)>) -> Vec<Child> {
    entries
        .into_iter()
        .map(|(key, (count, n))| child(&key, u64::from(count), cid(n)))
        .collect()
}

fn wire(children: Vec<Child>) -> Vec<u8> {
    LexiconLayout::encode(&Node::Branch(children))
        .unwrap()
        .encode()
        .unwrap()
}

#[test]
fn counts_and_slots_reclaim_on_failure_and_release() {
    let mut dict = CidDict::default();
    let max = [child(b"", u64::MAX, cid(0))];
    let first = CompactBranch::from_children(&max, &mut dict).unwrap();
    assert_eq!(first.count(0), u64::MAX);
    assert_eq!(first.child_for(b""), Some(0));
    let packed = BranchPack::encode(&[PackBranch {
        children: &max,
        parent_or_base: None,
    }])
    .unwrap();
    assert_children(&BranchPack::decode(&packed).unwrap()[0], &max);
    let second = CompactBranch::from_children(&[child(b"a", 1, cid(0))], &mut dict).unwrap();
    assert_eq!(first.slot(0), second.slot(0));
    assert!(matches!(
        CompactBranch::from_children(
            &[child(b"a", u64::MAX, cid(1)), child(b"b", 1, cid(0))],
            &mut dict
        ),
        Err(Error::InvalidCompact)
    ));
    assert_eq!(dict.len(), 1);
    let slot = first.slot(0);
    first.release(&mut dict);
    assert_eq!(dict.get(slot), Some(cid(0)));
    second.release(&mut dict);
    assert_eq!(dict.get(slot), None);
    let third =
        CompactBranch::from_children(&[child(b"b", u64::from(u32::MAX), cid(2))], &mut dict)
            .unwrap();
    assert_eq!(third.slot(0), slot);
    assert_eq!(third.count(0), u64::from(u32::MAX));
}

#[test]
fn empty_and_long_prefixes_at_restart_edges() {
    let prefix = vec![b'x'; 256];
    let mut children = vec![child(b"", 1, cid(0))];
    children.extend((0..=255u8).map(|n| child(&[&prefix[..], &[n]].concat(), 1, cid(0))));
    let mut dict = CidDict::default();
    let branch = CompactBranch::from_children(&children, &mut dict).unwrap();
    assert_children(&branch.to_children(&dict).unwrap(), &children);
    assert_eq!(branch.child_for(&prefix), Some(0));
    assert_eq!(
        branch.child_for(&[&prefix[..], &[255, 0]].concat()),
        Some(256)
    );
    let compact = CompactBranch::from_children(&children[1..], &mut dict).unwrap();
    assert_children(&compact.to_children(&dict).unwrap(), &children[1..]);
    assert_eq!(compact.child_for(&prefix), None);
}

#[test]
fn packed_hex_keys_preserve_odd_nibbles_and_shared_prefixes() {
    let keys = (0..32).map(|n| format!("refs/objects/sha1/{n:02x}{:037x}", n * 431));
    let mut children: Vec<_> = keys.map(|key| child(key.as_bytes(), 1, cid(0))).collect();
    children.push(child(b"refs/objects/sha2/ending", 1, cid(1)));
    let mut dict = CidDict::default();
    let branch = CompactBranch::from_children(&children, &mut dict).unwrap();
    assert_children(&branch.to_children(&dict).unwrap(), &children);
    for (i, child) in children.iter().enumerate() {
        assert_eq!(branch.child_for(&child.key), Some(i));
    }
}

#[test]
fn dictionary_header_validation() {
    let header = PackHeader::new([cid(2), cid(1), cid(2)])
        .unwrap()
        .encode_header();
    let (decoded, remaining) = PackHeader::decode_header(&header).unwrap();
    assert!(remaining.is_empty());
    assert_eq!(decoded.dictionary().get(SlotId(0)), Some(cid(2)));
    assert_eq!(decoded.dictionary().get(SlotId(1)), Some(cid(1)));
    assert_eq!(decoded.dictionary().get(SlotId(2)), None);
    for len in 0..header.len() {
        assert!(PackHeader::decode_header(&header[..len]).is_err());
    }
    for (index, byte) in [(0, 0), (4, 2), (8, 255)] {
        let mut invalid = header.clone();
        invalid[index] = byte;
        assert!(PackHeader::decode_header(&invalid).is_err());
    }
    let mut duplicate = header;
    duplicate.copy_within(9..41, 41);
    assert!(PackHeader::decode_header(&duplicate).is_err());
    let raw = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"not a node");
    assert!(PackHeader::new([raw]).is_err());
}

#[test]
fn malformed_branch_pack_records() {
    let children = [child(b"a", 1, cid(0)), child(b"b", 1, cid(0))];
    let pack = BranchPack::encode(&[
        PackBranch {
            children: &children,
            parent_or_base: None,
        },
        PackBranch {
            children: &children,
            parent_or_base: Some(0),
        },
    ])
    .unwrap();
    for len in 0..pack.len() {
        assert!(
            BranchPack::decode(&pack[..len]).is_err(),
            "accepted truncation at {len}"
        );
    }
    // Pack prefix + single-entry dictionary + branch count.
    let record = 5 + 9 + 32 + 4;
    let literal = record + 8;
    let second_record = literal + 18;
    let mutations = [
        (0, 0),                  // magic
        (4, 2),                  // version
        (record - 1, 255),       // oversized branch count
        (record, 1),             // self-referencing base
        (record, 2),             // forward base
        (record + 4, 0),         // empty branch
        (record + 7, 255),       // oversized branch length
        (literal, 255),          // unknown operation
        (literal + 1, 1),        // prefix longer than previous key
        (literal + 2, 127),      // unavailable suffix
        (literal + 4, 0),        // zero count
        (literal + 5, 1),        // out of bounds slot
        (literal + 9 + 3, b'a'), // unsorted duplicate key
        (second_record, 2),      // cycle through itself
        (second_record + 9, 2),  // out of bounds copy start
        (second_record + 10, 0), // empty copy
        (second_record + 10, 3), // oversized copy
    ];
    for (offset, replacement) in mutations {
        let mut invalid = pack.clone();
        assert_ne!(invalid[offset], replacement, "test mutation at {offset}");
        invalid[offset] = replacement;
        assert!(
            BranchPack::decode(&invalid).is_err(),
            "accepted mutation at {offset}"
        );
    }
    let mut oversized = pack.clone();
    oversized.splice(literal + 4..=literal + 4, [255; 10]);
    assert!(BranchPack::decode(&oversized).is_err());
    let mut trailing = pack;
    trailing.push(0);
    assert!(BranchPack::decode(&trailing).is_err());
}
