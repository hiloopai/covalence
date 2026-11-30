//! An authority acts on the directory it opened for its whole life. A later
//! change of working directory, a rename or replacement of the directory, or
//! a symlink swap never points a receipt or a collection at another store:
//! each either acts on the original store or fails with `Error::Displaced`
//! and changes nothing.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use covalence_app_prover::{Authority, Error, closure, put_text};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};

/// A store's identity, claimed root and unreferenced block.
struct Seeded {
    id: String,
    root: Cid<Bdasl>,
    junk: Cid<Bdasl>,
}

/// Claim one root as `TAG/claim` and store one unreferenced block.
fn seed(a: &Authority, tag: &str) -> Seeded {
    let cas = a.cas();
    let root = put_text(&*cas, format!("{tag}: claimed\n").as_bytes()).unwrap();
    let junk = put_text(&*cas, format!("{tag}: unreferenced\n").as_bytes()).unwrap();
    a.retain(&format!("{tag}/claim"), root).unwrap();
    Seeded {
        id: a.id().unwrap(),
        root,
        junk,
    }
}

/// Reopen `dir`: it has `seeded`'s identity, claim and closure, and still
/// holds the unreferenced block iff `junk`.
fn intact(dir: &Path, tag: &str, seeded: &Seeded, junk: bool) {
    let a = Authority::open(dir).unwrap();
    assert_eq!(a.id().unwrap(), seeded.id, "{tag}: identity");
    let claim = a.claim(&format!("{tag}/claim")).unwrap().unwrap();
    assert_eq!(claim.root, seeded.root, "{tag}: claim");
    closure(&*a.cas(), seeded.root).unwrap();
    closure(&*a.cas(), claim.receipt).unwrap();
    assert_eq!(
        a.cas().has(&seeded.junk.into()).unwrap(),
        junk,
        "{tag}: junk"
    );
}

/// Collection through `a` reclaims only its own unreferenced block.
fn collects_own(a: &mut Authority, seeded: &Seeded) {
    let collected = a.collect().unwrap();
    // The claimed root and its receipt; the receipt links to the root.
    assert_eq!(collected.roots, 2);
    assert_eq!((collected.before.0, collected.after.0), (3, 2));
    assert_eq!(a.id().unwrap(), seeded.id);
    assert!(!a.cas().has(&seeded.junk.into()).unwrap());
    closure(&*a.cas(), seeded.root).unwrap();
}

fn displaced(result: Result<impl std::fmt::Debug, Error>) {
    assert!(
        matches!(result, Err(Error::Displaced { .. })),
        "expected Displaced, got {result:?}"
    );
}

/// The only test in this binary that changes the working directory.
#[test]
fn relative_open_then_chdir_acts_on_the_original() {
    let tmp = tempfile::tempdir().unwrap();
    let (one, two, empty) = (
        tmp.path().join("one"),
        tmp.path().join("two"),
        tmp.path().join("empty"),
    );
    let b = {
        let b = Authority::open(&two).unwrap();
        seed(&b, "b")
    };
    fs::create_dir(&one).unwrap();
    fs::create_dir(&empty).unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(&one).unwrap();
    let mut a = Authority::open(".").unwrap();
    let seeded = seed(&a, "a");

    // Into a closed authority's directory: a collection and a receipt still
    // act on `one`.
    std::env::set_current_dir(&two).unwrap();
    collects_own(&mut a, &seeded);
    a.retain("a/again", seeded.root).unwrap();
    // Into an empty directory: nothing is created there.
    std::env::set_current_dir(&empty).unwrap();
    a.collect().unwrap();
    assert_eq!(a.id().unwrap(), seeded.id);
    assert!(a.claim("a/again").unwrap().is_some());
    std::env::set_current_dir(&cwd).unwrap();
    drop(a);

    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    intact(&one, "a", &seeded, false);
    intact(&two, "b", &b, true);
}

#[test]
fn renamed_or_replaced_directory_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let (path, moved) = (tmp.path().join("store"), tmp.path().join("moved"));
    let mut a = Authority::open(&path).unwrap();
    let seeded = seed(&a, "a");

    // Renamed: nothing to act on at the path, and nothing is created there.
    fs::rename(&path, &moved).unwrap();
    displaced(a.collect());
    displaced(a.retain("a/late", seeded.root));
    assert!(!path.exists());

    // Replaced by another store, closed so its lock is free.
    let b = {
        let b = Authority::open(&path).unwrap();
        seed(&b, "b")
    };
    displaced(a.collect());
    displaced(a.retain("a/late", seeded.root));
    // The handle keeps its own open store for everything else.
    assert_eq!(a.id().unwrap(), seeded.id);
    closure(&*a.cas(), seeded.root).unwrap();
    assert!(a.claim("a/late").unwrap().is_none());
    drop(a);

    intact(&moved, "a", &seeded, true);
    intact(&path, "b", &b, true);
}

#[test]
fn symlink_swap_acts_on_the_original_or_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let (real, other, link) = (
        tmp.path().join("a"),
        tmp.path().join("b"),
        tmp.path().join("link"),
    );
    let b = {
        let b = Authority::open(&other).unwrap();
        seed(&b, "b")
    };
    fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();
    let mut a = Authority::open(&link).unwrap();
    let seeded = seed(&a, "a");

    // The link now points at the other store: the authority keeps `a`.
    fs::remove_file(&link).unwrap();
    symlink(&other, &link).unwrap();
    collects_own(&mut a, &seeded);

    // The opened directory itself becomes a symlink to the other store.
    fs::rename(&real, tmp.path().join("a.moved")).unwrap();
    symlink(&other, &real).unwrap();
    displaced(a.collect());
    displaced(a.retain("a/late", seeded.root));
    drop(a);

    intact(&tmp.path().join("a.moved"), "a", &seeded, false);
    intact(&other, "b", &b, true);
}

#[test]
fn replaced_store_file_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let (path, other) = (tmp.path().join("a"), tmp.path().join("b"));
    let mut a = Authority::open(&path).unwrap();
    let seeded = seed(&a, "a");
    let b = {
        let b = Authority::open(&other).unwrap();
        seed(&b, "b")
    };

    // Same directory, another store's block file. (SQLite names the old
    // file's journal after the path, so only the bytes are compared.)
    let blocks = path.join("blocks.sqlite");
    fs::rename(&blocks, tmp.path().join("a.blocks.sqlite")).unwrap();
    fs::copy(other.join("blocks.sqlite"), &blocks).unwrap();
    let copied = fs::read(&blocks).unwrap();
    displaced(a.collect());
    displaced(a.retain("a/late", seeded.root));
    assert_eq!(fs::read(&blocks).unwrap(), copied);
    assert_eq!(a.id().unwrap(), seeded.id);
    closure(&*a.cas(), seeded.root).unwrap();
    drop(a);

    intact(&other, "b", &b, true);
}
