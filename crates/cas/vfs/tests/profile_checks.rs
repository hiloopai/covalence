use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Get};
use covalence_cas_vfs::{Error, Path, Profile, Tree, closure, file};

#[test]
fn absence_requires_a_valid_directory_leaf() {
    let cas = MemoryCas::default().into_dyn();
    let profile = Profile::CANDIDATE;
    let empty = Tree::empty(cas.clone(), profile).unwrap();
    let named = Path::parse("item").unwrap();
    let full = empty.make_directory(&named).unwrap();
    let (_, removal) = full.diff(&empty).unwrap();
    let not_a_directory = Tree::open(cas, profile, removal.changes);
    let Err(Error::MalformedEntry {
        directory,
        name,
        reason,
    }) = not_a_directory.verify()
    else {
        panic!("verification must reject the deletion map as a directory");
    };
    assert_eq!(directory, removal.changes);
    assert_eq!(name, "item");
    let absent = Path::parse("other").unwrap();
    assert_eq!(empty.lookup(&absent).unwrap(), None);
    for path in [named, absent] {
        assert!(
            matches!(not_a_directory.lookup(&path),
                Err(Error::MalformedEntry { directory: actual_directory, name: actual_name, reason: actual_reason })
                if actual_directory == directory && actual_name == name && actual_reason == reason
            ),
            "{path}"
        );
    }
}

#[test]
fn index_shape_checks_limits_known_from_the_profile() {
    let cas = MemoryCas::default().into_dyn();
    let writer = Profile::new(4, 2).unwrap();
    let content = file::store(&*cas, writer, &[42; 48]).unwrap();
    let cid = content.link.cid();
    let bytes = cas.get(&cid.into()).unwrap().unwrap();
    let (kind, edges) = closure::shape(writer, cid, &bytes).unwrap();
    assert_eq!((kind, edges.len()), (closure::Kind::Index, 3));
    let wrong_profiles = [Profile::new(4, 1).unwrap(), Profile::new(3, 2).unwrap()];
    for profile in wrong_profiles {
        assert!(file::verify(&*cas, profile, content).is_err());
    }
    let observations = wrong_profiles.map(|profile| closure::shape(profile, cid, &bytes));
    assert!(
        observations.iter().all(
            |result| matches!(result, Err(Error::Malformed { cid: actual, .. }) if *actual == cid)
        ),
        "fanout 2 cannot hold 3 links; an 8-byte chunk cannot hold 16 bytes: {observations:?}"
    );
}

#[test]
fn raw_shape_checks_chunk_size() {
    let cas = MemoryCas::default().into_dyn();
    let writer = Profile::new(4, 2).unwrap();
    let bytes = [42; 16];
    let content = file::store(&*cas, writer, &bytes).unwrap();
    let cid = content.link.cid();
    assert_eq!(
        closure::shape(writer, cid, &bytes).unwrap().0,
        closure::Kind::Raw
    );
    let smaller = Profile::new(3, 2).unwrap();
    assert!(matches!(closure::shape(smaller, cid, &bytes),
        Err(Error::Malformed { cid: actual, .. }) if actual == cid
    ));
}
