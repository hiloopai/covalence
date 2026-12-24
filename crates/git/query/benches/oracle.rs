//! Time the public queries on the checked-in SHA-1 oracle pack.
//!
//! Objects come from memory; the counted store holds the results. One
//! operation is one query, and its payload is the object IDs it returns.
//! Loading the pack is not timed.

use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_bench::{
    Case, CountingCas, Suite, config,
    criterion::{Criterion, criterion_group, criterion_main},
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_git_object::{
    ObjectFormat, Oid,
    testing::{fixture, load_pack, oracle},
    to_hex,
};
use covalence_git_query::{Answer, Limits, dirs, roots, trees_at};
use sha2::{Digest, Sha256};

fn complete(answer: Answer<Oid>) -> BTreeSet<Oid> {
    match answer {
        Answer::Complete(facts) => facts.rows,
        Answer::Partial { frontier, .. } => panic!("incomplete fixture: {frontier:?}"),
    }
}

fn hex_ids(ids: &BTreeSet<Oid>) -> Vec<String> {
    ids.iter().map(to_hex).collect()
}

fn queries(criterion: &mut Criterion) {
    let format = ObjectFormat::Sha1;
    let objects = load_pack(&fixture("oracle-trees.pack"), format);
    assert_eq!(objects.len(), oracle::TREES_PACK_OBJECTS);
    let commits = oracle::COMMITS
        .map(|text| format.from_hex(text).unwrap())
        .into();
    let limits = Limits::default();
    let empty = || {
        let store = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
        (store.clone(), store as Arc<dyn Cas>)
    };
    let query = |operation, ids: usize| Case {
        operation,
        shape: "oracle",
        ops: 1,
        payload_bytes: (ids * 20) as u64,
    };

    let run_roots = |store: &Arc<dyn Cas>| roots(&objects, store.clone(), &commits, limits);
    let run_dirs = |store: &Arc<dyn Cas>| dirs(&objects, store.clone(), &commits, limits);
    let run_at =
        |store: &Arc<dyn Cas>| trees_at(&objects, store.clone(), &commits, &[b"crates"], limits);

    // Check each answer once, outside the timed runs.
    let (_, store) = empty();
    assert_eq!(
        hex_ids(&complete(run_roots(&store).unwrap())),
        oracle::ROOTS
    );
    let directories = complete(run_dirs(&store).unwrap());
    assert_eq!(directories.len(), oracle::DIRECTORIES);
    let mut digest = Sha256::new();
    for id in &directories {
        digest.update(id.digest());
    }
    assert_eq!(hex::encode(digest.finalize()), oracle::DIRECTORY_SET_SHA256);
    assert_eq!(
        hex_ids(&complete(run_at(&store).unwrap())),
        [oracle::AT_CRATES]
    );

    let mut suite = Suite::new(criterion, "git_query");
    suite.cold(query("roots", oracle::ROOTS.len()), empty, |store| {
        run_roots(store).unwrap()
    });
    suite.cold(query("dirs", oracle::DIRECTORIES), empty, |store| {
        run_dirs(store).unwrap()
    });
    suite.cold(query("trees_at", 1), empty, |store| run_at(store).unwrap());
}

criterion_group! {
    name = benches;
    config = config();
    targets = queries
}
criterion_main!(benches);
