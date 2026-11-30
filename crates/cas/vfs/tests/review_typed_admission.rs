//! Cross-lane conformance checks for block-local filesystem decoding.

use covalence_cas_vfs::{
    Delta, Error, Profile,
    closure::{self, Kind},
};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;

fn name(codec: Codec, payload: &[u8]) -> Cid<Bdasl> {
    Cid::<Bdasl>::of(codec, HashFn::Blake3, payload)
}

fn delta(profile: &str) -> Vec<u8> {
    let root = name(Codec::Drisl, b"map target not read during admission");
    let template = Delta {
        profile: Profile::CANDIDATE,
        basis: root,
        result: root,
        changes: root,
    };
    let Value::Map(mut fields) = Value::decode(&template.encode()).unwrap() else {
        panic!("expected a delta record");
    };
    fields.insert("profile".into(), Value::String(profile.into()));
    Value::Map(fields).encode().unwrap()
}

#[test]
fn authenticated_codec_and_profile_select_the_interpretation() {
    let profile = Profile::CANDIDATE;
    let bytes = delta(&profile.to_string());
    let record = name(Codec::Drisl, &bytes);
    let raw = name(Codec::Raw, &bytes);
    assert_eq!(raw.digest(), record.digest());
    assert_eq!(
        closure::shape(profile, raw, &bytes).unwrap(),
        (Kind::Raw, vec![])
    );
    let block = closure::decode(profile, Some(Kind::Delta), record, &bytes).unwrap();
    assert_eq!(block.strong_links().len(), 3);
    assert!(
        block
            .strong_links()
            .iter()
            .all(|edge| edge.kind == Kind::Map)
    );
    for cid in [raw, record] {
        assert!(
            matches!(closure::decode(profile, Some(Kind::Index), cid, b"different"), Err(Error::HashMismatch { cid: found }) if found == cid)
        );
        assert!(
            matches!(closure::shape(profile, cid, b"different"), Err(Error::HashMismatch { cid: found }) if found == cid)
        );
    }
    let sha = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Sha256, &bytes);
    assert!(
        matches!(closure::shape(profile, sha, &bytes), Err(Error::Malformed { cid, .. }) if cid == sha)
    );
}

#[test]
fn a_delta_in_an_index_position_is_malformed_even_with_an_unknown_profile() {
    let profile = Profile::CANDIDATE;
    let unknown = "vc.cov.fs.x2.source.c20.f10";
    let bytes = delta(unknown);
    let cid = name(Codec::Drisl, &bytes);
    for expected in [Some(Kind::Delta), None] {
        let actual = closure::decode(profile, expected, cid, &bytes);
        assert!(
            matches!(&actual, Err(Error::Unsupported { what: "profile", found }) if found == unknown),
            "{expected:?}: {actual:?}"
        );
    }
    let actual = closure::decode(profile, Some(Kind::Index), cid, &bytes);
    assert!(
        matches!(actual, Err(Error::Malformed { cid: found, .. }) if found == cid),
        "{actual:?}"
    );
}

#[test]
fn a_delta_in_an_index_position_is_malformed_even_with_a_different_known_profile() {
    let profile = Profile::CANDIDATE;
    let other = Profile::new(4, 1).unwrap();
    let bytes = delta(&other.to_string());
    let cid = name(Codec::Drisl, &bytes);
    for expected_kind in [Some(Kind::Delta), None] {
        let actual = closure::decode(profile, expected_kind, cid, &bytes);
        assert!(
            matches!(&actual, Err(Error::ProfileMismatch { expected, found }) if *expected == profile && *found == other),
            "{expected_kind:?}: {actual:?}"
        );
    }
    let actual = closure::decode(profile, Some(Kind::Index), cid, &bytes);
    assert!(
        matches!(actual, Err(Error::Malformed { cid: found, .. }) if found == cid),
        "{actual:?}"
    );
}

#[test]
fn a_delta_in_a_map_position_is_malformed_regardless_of_its_profile() {
    let profile = Profile::CANDIDATE;
    for embedded in [
        profile.to_string(),
        Profile::new(4, 1).unwrap().to_string(),
        "vc.cov.fs.x2.source.c20.f10".into(),
    ] {
        let bytes = delta(&embedded);
        let cid = name(Codec::Drisl, &bytes);
        let actual = closure::decode(profile, Some(Kind::Map), cid, &bytes);
        assert!(
            matches!(actual, Err(Error::Malformed { cid: found, .. }) if found == cid),
            "profile {embedded}: {actual:?}"
        );
    }
}

#[test]
fn an_unknown_type_is_malformed_in_a_map_position_but_unsupported_elsewhere() {
    let profile = Profile::CANDIDATE;
    let unknown = "vc.cov.fs.x2.record";
    let bytes = Value::Map([("$type".into(), Value::String(unknown.into()))].into())
        .encode()
        .unwrap();
    let cid = name(Codec::Drisl, &bytes);
    for expected in [Some(Kind::Index), Some(Kind::Delta), None] {
        let actual = closure::decode(profile, expected, cid, &bytes);
        assert!(
            matches!(&actual, Err(Error::Unsupported { what: "record type", found }) if found == unknown),
            "{expected:?}: {actual:?}"
        );
    }
    let actual = closure::decode(profile, Some(Kind::Map), cid, &bytes);
    assert!(
        matches!(actual, Err(Error::Malformed { cid: found, .. }) if found == cid),
        "{actual:?}"
    );
}

#[test]
fn index_spans_do_not_require_a_file_larger_than_the_format_can_name() {
    let profile = Profile::new(0, 1).unwrap();
    let child = name(Codec::Drisl, b"index target not read during admission");
    let index = |lengths: &[i64]| {
        let children = lengths
            .iter()
            .map(|length| Value::List(vec![Value::Integer(*length), Value::Link(child)]))
            .collect();
        Value::Map(
            [
                ("$type".into(), Value::String("vc.cov.fs.x1.file".into())),
                ("children".into(), Value::List(children)),
            ]
            .into(),
        )
        .encode()
        .unwrap()
    };
    for valid in [
        index(&[1 << 61]),
        index(&[1 << 61, (1 << 61) - 1]),
        index(&[1 << 62, (1 << 62) - 1]),
    ] {
        assert_eq!(
            closure::shape(profile, name(Codec::Drisl, &valid), &valid)
                .unwrap()
                .0,
            Kind::Index
        );
    }
    let impossible = index(&[1 << 62]);
    let cid = name(Codec::Drisl, &impossible);
    let actual = closure::shape(profile, cid, &impossible);
    assert!(
        matches!(actual, Err(Error::Malformed { cid: found, .. }) if found == cid),
        "{actual:?}"
    );
}
