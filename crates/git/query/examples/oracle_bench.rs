//! Time the three public queries on the checked-in SHA-1 oracle pack.
//!
//! Run `cargo run --release --locked -p covalence-git-query --example oracle_bench`.
//! The load line is separate from the two warmups and ten measured trials.
//! Each trial reports nanoseconds, sorted root IDs, directory count and
//! fingerprint, and sorted hits at `crates` (tab-separated, IDs comma-separated).

use std::{collections::BTreeSet, sync::Arc, time::Instant};

use covalence_cas_memory::MemoryCas;
use covalence_git_object::{
    ObjectFormat, Objects, Oid,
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

fn project(
    objects: &dyn Objects,
    commits: &BTreeSet<Oid>,
) -> (Vec<String>, usize, String, Vec<String>) {
    let store = Arc::new(MemoryCas::default());
    let limits = Limits::default();
    let roots = complete(roots(objects, store.clone(), commits, limits).unwrap());
    let directories = complete(dirs(objects, store.clone(), commits, limits).unwrap());
    let hits = complete(trees_at(objects, store, commits, &[b"crates"], limits).unwrap());
    let mut digest = Sha256::new();
    for id in &directories {
        digest.update(id.digest());
    }
    (
        roots.iter().map(to_hex).collect(),
        directories.len(),
        hex::encode(digest.finalize()),
        hits.iter().map(to_hex).collect(),
    )
}

fn main() {
    let format = ObjectFormat::Sha1;
    let start = Instant::now();
    let objects = load_pack(&fixture("oracle-trees.pack"), format);
    let load_ns = start.elapsed().as_nanos();
    assert_eq!(objects.len(), oracle::TREES_PACK_OBJECTS);
    println!("load\t{load_ns}");
    let commits = oracle::COMMITS
        .map(|text| format.from_hex(text).unwrap())
        .into();
    for trial in 0..12 {
        let start = Instant::now();
        let (roots, directories, digest, hits) = project(&objects, &commits);
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(roots, oracle::ROOTS);
        assert_eq!(directories, oracle::DIRECTORIES);
        assert_eq!(digest, oracle::DIRECTORY_SET_SHA256);
        assert_eq!(hits, [oracle::AT_CRATES]);
        let phase = if trial < 2 { "warmup" } else { "sample" };
        println!(
            "{phase}\t{elapsed}\t{}\t{directories}\t{digest}\t{}",
            roots.join(","),
            hits.join(",")
        );
    }
}
