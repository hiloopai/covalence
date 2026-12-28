//! Pins the stored bytes. A change here is a new format.

use covalence_cas_client::record::Record;
use covalence_cas_search::{
    Deleted, Error, Manifest, Policy, Schema, Segment,
    bundle::{Files, pack, unpack},
};
use covalence_lib_cid::Blake3;
use covalence_lib_data::Bytes;

fn segment(docs: u32, deleted: impl IntoIterator<Item = u32>, size: u64) -> Segment {
    Segment {
        blob: covalence_cas_client::record::Link::from(Blake3::of(b"segment"))
            .try_into()
            .unwrap(),
        format: "tantivy-0.27.0".into(),
        size,
        docs,
        deleted: deleted.into_iter().collect(),
    }
}

#[test]
fn a_manifest_has_one_encoding() {
    let manifest = Manifest {
        schema: Schema::new(["title", "body"]).unwrap(),
        segments: vec![segment(300, [3, 4, 299], 1000), segment(1, [], 1000)],
    };
    let bytes = manifest.encode().unwrap();
    let link = manifest.link().unwrap();
    assert_eq!(
        Manifest::decode(link, bytes.clone().into()).unwrap(),
        manifest
    );
    assert_eq!(bytes.len(), 246);
    assert_eq!(
        link.to_string(),
        "bafyr4ih4d6rf2zpqykvjafpenprvvnhjp4zygdkzo6g3cjonak7ldo3kky"
    );
}

#[test]
fn a_manifest_refuses_impossible_segments() {
    let encode = |segment| {
        let segments = vec![segment];
        Manifest {
            segments,
            ..Manifest::empty(Schema::new(["body"]).unwrap())
        }
        .encode()
    };
    assert!(encode(segment(3, [2], 1)).is_ok());
    assert!(encode(segment(3, [3], 1)).is_err());
    assert!(encode(segment(0, [], 1)).is_err());
    assert!(Schema::new(["body", "body"]).is_err());
    // A longer spelling of the same number is refused, so equal states have equal CIDs.
    assert_eq!(Deleted::decode(&[0x83, 0x00]), None);
    assert_eq!(Deleted::decode(&[0xff, 0xff, 0xff, 0xff, 0x7f]), None);
    assert_eq!(Deleted::decode(&[0x80]), None);
}

#[test]
fn a_bundle_refuses_other_bytes() {
    let files = Files::from([("a".into(), "one".into()), ("b".into(), "two".into())]);
    let blob = pack(&files).unwrap();
    let refused = |bytes: Vec<u8>| matches!(unpack(&bytes.into()), Err(Error::Bundle { .. }));
    for end in 0..blob.len() {
        assert!(refused(blob[..end].to_vec()), "cut at {end}");
        assert!(
            refused(blob[blob.len() - end..].to_vec()),
            "only the last {end}"
        );
    }
    let mut newer = blob.to_vec();
    *newer.last_mut().unwrap() = 2;
    assert!(refused(newer));
    let shared: Bytes = unpack(&blob).unwrap().remove("b").unwrap();
    assert_eq!(
        shared.as_ptr(),
        blob[3..].as_ptr(),
        "files share the blob's memory"
    );
}

#[test]
fn a_policy_merges_the_lowest_full_tier_and_worn_segments() {
    let policy = Policy {
        fanout: 3,
        floor_bytes: 10,
        max_bytes: 1000,
        max_deleted_percent: 20,
    };
    let sized = |sizes: &[u64]| {
        sizes
            .iter()
            .map(|size| segment(100, [], *size))
            .collect::<Vec<_>>()
    };
    assert_eq!(policy.pick(&sized(&[200, 5, 7])), None);
    assert_eq!(policy.pick(&sized(&[200, 5, 7, 25])), Some(vec![1, 2, 3]));
    assert_eq!(
        policy.pick(&sized(&[200, 210, 220, 5, 7])),
        Some(vec![0, 1, 2])
    );
    // Segments over half the limit stay as they are, and no merge passes the limit.
    assert_eq!(policy.pick(&sized(&[600, 600, 600])), None);
    assert_eq!(policy.pick(&sized(&[450, 400, 460])), Some(vec![0, 1]));
    let worn = [
        segment(100, 0..20, 600),
        segment(100, 0..21, 600),
        segment(2, 0..2, 600),
    ];
    assert_eq!(policy.pick(&worn[..1]), None);
    assert_eq!(policy.pick(&worn), Some(vec![1, 2]));
}

#[test]
fn segment_cids() {
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_search::{Batch, DocId, Document, Query, SegmentStore, words};
    use covalence_cas_trait::Cas;
    let cas = MemoryCas::default().into_dyn();
    let store = SegmentStore::new(cas.clone(), 0);
    let mut root = store
        .create(Schema::new(["body", "title"]).unwrap())
        .unwrap();
    let mut built = String::new();
    for i in 0..2u8 {
        let add = (i * 3..i * 3 + 3)
            .map(|n| {
                let mut d = Document::new(DocId::new(vec![n]).unwrap());
                d.text.insert("body".into(), words(["café", "猫", "café"]));
                d.terms.insert(("s".into(), "a".into()));
                d.ints.insert(("x.y".into(), i64::from(n) - 2));
                d.payload = vec![n; 400].into();
                d
            })
            .collect();
        root = store
            .append(
                root,
                &Batch {
                    add,
                    delete: vec![Query::Id(DocId::new(vec![1]).unwrap())],
                },
            )
            .unwrap();
        if i == 0 {
            built = Manifest::load(&cas, root).unwrap().segments[0]
                .cid()
                .to_string();
        }
    }
    root = store
        .compact(
            root,
            &Policy {
                fanout: 2,
                ..Policy::default()
            },
        )
        .unwrap()
        .unwrap();
    let merged = Manifest::load(&cas, root).unwrap().segments[0]
        .cid()
        .to_string();
    assert_eq!(
        (built, merged),
        (
            "bafkr4ihj3tqfgpjzlosigirc35tjwz4bcwe3yy2cpgijqungvqia2gi7pe".into(),
            "bafkr4ibaezupymhkkv34mxhomaafa5phqtzteeeylv5llr5qkptred7wha".into()
        )
    );
}
