//! Names agree with the AT Protocol's own test vectors.

use std::{fmt::Debug, fs, path::Path, str::FromStr};

use covalence_cas_repo::{
    AtUri, Datetime, Did, Nsid, RecordKey, SpaceRef, SpaceUri, Tid, next_tid,
};

/// Check every line of the vectors for `kind`, and return how many there were.
fn vectors<T: FromStr>(kind: &str) -> [usize; 2] {
    ["valid", "invalid"].map(|side| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/interop/{kind}_syntax_{side}.txt"));
        let text = fs::read_to_string(path).unwrap();
        let cases = text
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'));
        cases
            .inspect(|case| {
                assert_eq!(
                    case.parse::<T>().is_ok(),
                    side == "valid",
                    "{side} {kind} {case:?}"
                );
            })
            .count()
    })
}

#[test]
fn names_match_the_interop_vectors() {
    assert_eq!(vectors::<Tid>("tid"), [6, 7]);
    assert_eq!(vectors::<Nsid>("nsid"), [25, 27]);
    assert_eq!(vectors::<RecordKey>("recordkey"), [16, 11]);
    assert_eq!(vectors::<AtUri>("aturi"), [23, 72]);
    assert_eq!(vectors::<Did>("did"), [24, 18]);
    assert_eq!(vectors::<Datetime>("datetime"), [33, 46]);
}

/// The cases of `packages/syntax/tests/aturi-string.test.ts` upstream, and the
/// forms that take the place of each other.
#[test]
fn spaces_and_their_records_have_one_form_each() {
    fn round_trip<T: FromStr<Err: Debug> + ToString>(text: &str) {
        assert_eq!(text.parse::<T>().unwrap().to_string(), text);
    }
    let space = "at:space/did:plc:asdf123/com.example.group/default";
    let record = format!("{space}/did:web:example.com/com.example.post/3jui7kd54zh2y");
    round_trip::<SpaceRef>(space);
    round_trip::<SpaceUri>(&record);
    assert!(space.parse::<SpaceUri>().is_err());
    assert!(record.parse::<SpaceRef>().is_err());
    for bad in [
        "",
        "at:space",
        "at:space/did:plc:asdf123",
        "at:space/did:plc:asdf123/com.example.group",
        "at:space/did:plc:asdf123/com.example.group/",
        "at:space/did:plc:asdf123/com.example.group/default/",
        "at:space/did:plc:asdf123/com.example.group/..",
        "at:space/did:plc:asdf123/short/default",
        "at:space/did:plc/com.example.group/default",
        "at:space/user.bsky.social/com.example.group/default",
        "at:space//did:plc:asdf123/com.example.group/default",
        "at://did:plc:asdf123/space/com.example.group/default",
        "at:space/did:plc:asdf123/com.example.group/default#fragment",
    ] {
        assert!(bad.parse::<SpaceRef>().is_err(), "{bad}");
        let record = format!("{bad}/did:web:example.com/com.example.post/1");
        assert!(record.parse::<SpaceUri>().is_err(), "{record}");
    }
    for bad in [
        "did:web:example.com",
        "did:web:example.com/com.example.post",
        "user.bsky.social/com.example.post/1",
        "did:web:example.com/post/1",
        "did:web:example.com/com.example.post/1/2",
    ] {
        assert!(format!("{space}/{bad}").parse::<SpaceUri>().is_err());
    }
}

#[test]
fn new_tids_sort_after_a_clock_that_is_ahead() {
    let ahead = Tid::from_timestamp((1 << 53) - 2, 1023);
    let last = next_tid(Some(&ahead)).unwrap();
    assert!(last > ahead);
    assert!(next_tid(Some(&last)).is_err());
}
