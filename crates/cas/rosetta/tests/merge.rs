use std::collections::BTreeSet;
use std::path::PathBuf;

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_rosetta::{Conflict, Error, RawSha1Map};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Blake3, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

fn check_collision(first: &[u8], second: &[u8], expected_key: &str) -> Result<Conflict, Error> {
    let cas = MemoryCas::default().into_dyn();
    let left = RawSha1Map::build(cas.clone(), [first, b"left", b"common"])?;
    let right = RawSha1Map::build(
        MemoryCas::default().into_dyn(),
        [second, b"right", b"common"],
    )?;
    let (merged, conflicts) = left.merge(&right)?;
    let [conflict] = conflicts.try_into().expect("one conflicting key");
    let key = std::array::from_fn(|index| {
        u8::from_str_radix(&expected_key[2 * index..2 * index + 2], 16).unwrap()
    });
    assert_eq!(conflict.sha1, key);
    let expected = BTreeSet::from([Blake3::of(first), Blake3::of(second)]);
    assert_eq!(expected.len(), 2);
    assert_eq!(conflict.targets, expected);
    assert_eq!(left.targets(&conflict.sha1)?, [Blake3::of(first)].into());
    assert_eq!(right.targets(&conflict.sha1)?, [Blake3::of(second)].into());
    let reopened = RawSha1Map::open(cas.clone(), merged.root());
    assert_eq!(reopened.targets(&conflict.sha1)?, expected);
    let built = RawSha1Map::build(cas, [second, b"common", b"right", first, b"left", first])?;
    assert_eq!(built.root(), merged.root());
    let (reversed, reports) = right.merge(&left)?;
    assert_eq!(reversed.root(), merged.root());
    assert_eq!(reports.as_slice(), std::slice::from_ref(&conflict));
    let (again, reports) = reopened.merge(&merged)?;
    assert!(reports.is_empty());
    assert_eq!(again.root(), merged.root());
    Ok(conflict)
}

#[test]
fn shattered_prefixes() -> Result<(), Error> {
    check_collision(
        include_bytes!("../../../lib/cid/tests/shattered/1.bin"),
        include_bytes!("../../../lib/cid/tests/shattered/2.bin"),
        "f92d74e3874587aaf443d1db961d4e26dde13e9c",
    )?;
    Ok(())
}

#[test]
#[ignore = "requires both original PDFs in SHATTERED_DIR; see README.md"]
fn shattered_full_pdfs() -> Result<(), Error> {
    let dir = PathBuf::from(std::env::var_os("SHATTERED_DIR").expect("set SHATTERED_DIR"));
    let [first, second] =
        [1, 2].map(|number| std::fs::read(dir.join(format!("shattered-{number}.pdf"))).unwrap());
    let key = "38762cf7f55934b34d179ae6a4c80cadccbb7f0a";
    let conflict = check_collision(&first, &second, key)?;
    let expected = [
        "bafkr4igohwiy5dukmvk6kf4uqoylgdih7fyvmv37xgplcwv4mepoytjjom",
        "bafkr4ibeocujgy6q4zefa36unftv7kxaw3gn6uvg2espnduvrk7ebrf6du",
    ];
    for (bytes, cid) in [first, second].iter().zip(expected) {
        assert_eq!(bytes.len(), 422435);
        assert_eq!(Blake3::of(bytes).to_string(), cid);
        assert!(conflict.targets.contains(&cid.parse().unwrap()));
    }
    for target in conflict.targets {
        println!("raw_sha1={key} target={target}");
    }
    Ok(())
}

#[test]
fn rejects_noncanonical_entries() -> Result<(), Error> {
    let cas = MemoryCas::default().into_dyn();
    let key = [0; 20];
    let link = Value::Link(Blake3::of(b"x").into());
    let empty = RawSha1Map::build(cas.clone(), [] as [&[u8]; 0])?;
    assert!(empty.targets(&key)?.is_empty());
    for invalid in [
        Value::Null,
        Value::List(vec![]),
        Value::List(vec![link.clone()]),
        Value::List(vec![link.clone(), link]),
        Value::Link(Sha256::of(b"x").into()),
    ] {
        let map = Map::build(cas.clone(), [(Bytes::copy_from_slice(&key), invalid)])?;
        let aliases = RawSha1Map::open(cas.clone(), map.root());
        assert!(matches!(
            aliases.targets(&key),
            Err(Error::InvalidEntry { .. })
        ));
        assert!(matches!(
            empty.merge(&aliases),
            Err(Error::InvalidEntry { .. })
        ));
    }
    Ok(())
}
