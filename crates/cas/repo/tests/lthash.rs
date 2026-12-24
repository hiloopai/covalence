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
