use covalence_cas_repo::{InvalidState, LtHash};

/// The digests of `packages/space/src/lthash.test.ts` in `@atproto/space`.
#[test]
fn digests_match_the_upstream_implementation() {
    let hex = |hash: &LtHash| hash.digest().map(|byte| format!("{byte:02x}")).concat();
    let mut set = LtHash::default();
    let empty = "e5a00aa9991ac8a5ee3109844d84a55583bd20572ad3ffcd42792f3c36b183ad";
    assert_eq!(hex(&set), empty);
    set.add("two");
    set.add("one");
    let both = "ae05cb6d224379d9710c290c8529945c5b0e0fde9ead30b9699057ce701c63e7";
    assert_eq!(hex(&set), both);
}

#[test]
fn changes_are_a_multiset_that_a_state_resumes() {
    let mut set = LtHash::default();
    set.remove("a");
    set.add("a");
    assert_eq!(set, LtHash::default());
    set.add("a");
    let once = set.clone();
    set.add("a");
    assert_ne!(set, once);
    let mut resumed = LtHash::from_state(&set.state()).unwrap();
    resumed.remove("a");
    assert_eq!(resumed, once);
    for len in [0, 32, 2047, 2049] {
        assert_eq!(LtHash::from_state(&vec![0; len]), Err(InvalidState { len }));
    }
}

#[test]
fn record_links_match_the_incremental_digest() {
    use covalence_cas_repo::{Error, Link, RecordPath, RepoOp};

    let a: RecordPath = "com.example.note/a:1".parse().unwrap();
    let b: RecordPath = "com.example.note/b".parse().unwrap();
    let one: Link = "bafyr4igth62ivnnn74tjvylswkngse77at3pezrapj5i5f3pf3gvohkesi"
        .parse()
        .unwrap();
    let two: Link = "bafyr4ig4o4h76u7vba27rtevpya4bvltdu6c5vkeyn2usoriycn6lyexmm"
        .parse()
        .unwrap();
    assert_eq!(
        a.element(&one),
        "com.example.note/a:1/bafyr4igth62ivnnn74tjvylswkngse77at3pezrapj5i5f3pf3gvohkesi"
    );

    // Independent BLAKE3 XOF vectors, summed as 1024 little-endian u16 lanes.
    let hex = |state: &LtHash| state.digest().map(|byte| format!("{byte:02x}")).concat();
    let mut state = LtHash::from_records([(b.clone(), one), (a.clone(), one)]).unwrap();
    assert_eq!(
        hex(&state),
        "e3f4760dc3915d7efe8c2628eeabd9a493c1aeca0436d4329fd4c7903699f569"
    );
    RepoOp {
        path: a.clone(),
        prev: Some(one),
        cid: Some(two),
    }
    .apply_to(&mut state);
    assert_eq!(
        hex(&state),
        "c605cb231c3ce7eebeb2be9d06ce706574b590849d5c34649b535f485bc7a756"
    );
    RepoOp {
        path: b,
        prev: Some(one),
        cid: None,
    }
    .apply_to(&mut state);
    assert_eq!(state, LtHash::from_records([(a.clone(), two)]).unwrap());
    assert!(matches!(
        LtHash::from_records([(a.clone(), one), (a, two)]),
        Err(Error::Duplicate { .. })
    ));
}

// Captured at 571c5a750095 with Python 3.14 and covalence 0.1.0.dev25.
#[test]
fn hiloop_record_digests() {
    use covalence_cas_repo::{Link, RecordPath, RepoOp};

    fn decode(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    let mut state = LtHash::default();
    let mut records = Vec::new();
    let vectors = include_str!("vectors/record-digests.tsv");
    for row in vectors.lines().skip(1) {
        let fields: Vec<_> = row.split('\t').collect();
        let [collection, rkey, binary, element, digest] = fields.as_slice() else {
            panic!("invalid vector {row}");
        };
        let path: RecordPath = format!("{collection}/{rkey}").parse().unwrap();
        let cid = Link::from_bytes(&decode(binary)).unwrap();
        assert_eq!(path.element(&cid).as_bytes(), decode(element));
        records.push((path.clone(), cid));
        RepoOp {
            path,
            cid: Some(cid),
            prev: None,
        }
        .apply_to(&mut state);
        assert_eq!(state.digest().as_slice(), decode(digest));
        assert_eq!(LtHash::from_records(records.clone()).unwrap(), state);
    }
    assert_eq!(records.len(), 3);
    while let Some((path, cid)) = records.pop() {
        RepoOp {
            path: path.clone(),
            cid: None,
            prev: Some(cid),
        }
        .apply_to(&mut state);
        let live = records.iter().map(|(path, cid)| (path.clone(), Some(*cid)));
        assert_eq!(
            LtHash::from_records(live.chain([(path, None)])).unwrap(),
            state
        );
    }
    assert_eq!(state, LtHash::default());
}
