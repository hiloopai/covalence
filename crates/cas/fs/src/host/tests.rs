use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

use covalence_cas_trait::{self as cas, AsyncGet, AsyncPut, CasFuture, Get, Put, ready};
use covalence_lib_data::Bytes;

use super::*;

#[derive(Default)]
struct Counted {
    inner: MemoryCas,
    puts: AtomicUsize,
    bytes: AtomicUsize,
    on_put: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Get for Counted {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, cas::Error> {
        self.inner.get_unchecked(cid)
    }
}
impl AsyncGet for Counted {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}
impl Put for Counted {
    fn put(&self, bytes: Bytes) -> Result<Cid, cas::Error> {
        self.puts.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes.len(), Relaxed);
        if let Some(f) = self.on_put.lock().unwrap().take() {
            f();
        }
        self.inner.put(bytes)
    }
}
impl AsyncPut for Counted {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for Counted {}

fn tree_vectors() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../../prototypes/cas-provider-laws/vectors/tree-api.json"
    ))
    .unwrap()
}

#[test]
fn hash_matches_import_without_a_destination() {
    let fixture = tempfile::tempdir().unwrap();
    fs::write(fixture.path().join("data"), b"some source bytes").unwrap();
    let dest = Arc::new(Counted::default());
    let subject = || hash(fixture.path(), Require::PointInTime, true, false).unwrap();
    let one = subject();
    assert_eq!(one, subject());
    let vectors = tree_vectors();
    assert_eq!(
        dest.puts.load(Relaxed) as u64,
        vectors["hash_puts"].as_u64().unwrap()
    );
    assert_eq!(dest.bytes.load(Relaxed), 0);
    let store: Arc<dyn Cas> = dest.clone();
    assert_eq!(one.cid, import_dir(&store, fixture.path()).unwrap().root());
    assert!(dest.puts.load(Relaxed) > 0 && dest.bytes.load(Relaxed) > 0);
}

#[cfg(feature = "sqlite-copy")]
#[test]
fn volatile_sqlite_cannot_claim_durability() {
    let fixture = tempfile::tempdir().unwrap();
    let result = copy_to(
        Path::new(":memory:"),
        Source::Host(fixture.path()),
        "local-only",
        Require::Scan,
        false,
    );
    assert_eq!(result.is_ok(), tree_vectors()["volatile_succeeds"]);
    assert!(matches!(result, Err(Error::Unsupported { .. })));
}

#[cfg(feature = "sqlite-copy")]
#[test]
fn first_copy_checks_resolved_destination_before_creating_it() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let stores = fixture.path().join("stores");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&stores).unwrap();
    fs::write(source.join("file"), b"fixture").unwrap();
    let copy = |destination: &Path, id: &str| {
        copy_to(destination, Source::Host(&source), id, Require::Scan, false)
    };
    let vectors = tree_vectors();
    let outside = copy(&source.join("../stores/outside.db"), "outside");
    assert_eq!(outside.is_ok(), vectors["first_outside_succeeds"]);
    assert_eq!(
        outside.unwrap().root,
        hash(&source, Require::Scan, false, false).unwrap().cid
    );

    let inside = copy(&stores.join("../source/inside.db"), "inside");
    assert_eq!(inside.is_ok(), vectors["first_nested_succeeds"]);
    assert!(matches!(
        inside,
        Err(Error::Unsupported {
            reason: "destination is inside the source directory"
        })
    ));
    assert!(!source.join("inside.db").exists());

    // Collapsing `..` lexically would land outside; following the symlink
    // first makes its parent the source directory.
    fs::create_dir(source.join("child")).unwrap();
    std::os::unix::fs::symlink(source.join("child"), stores.join("alias")).unwrap();
    assert!(matches!(
        copy(&stores.join("alias/../alias.db"), "alias"),
        Err(Error::Unsupported { .. })
    ));
    assert!(!source.join("alias.db").exists());
}

#[test]
fn rename_and_rewrite_during_walk_do_not_earn_a_cut() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().to_owned();
    fs::write(base.join("old"), b"old bytes").unwrap();
    let scratch = Counted::default();
    *scratch.on_put.lock().unwrap() = Some(Box::new(move || {
        // This runs at the first file payload put, before the tree is built.
        std::thread::spawn(move || {
            fs::rename(base.join("old"), base.join("new")).unwrap();
            assert!(matches!(
                snapshot(Source::Host(&base), Require::PointInTime, false),
                Err(Error::Unsupported { .. })
            ));
            fs::write(base.join("new"), b"new bytes").unwrap();
        })
        .join()
        .unwrap();
    }));
    let cut = snapshot_with(Source::Host(fixture.path()), Require::Scan, false, |path| {
        import_dir(&scratch.into_dyn(), path)
    })
    .unwrap();
    assert_eq!(fs::read(fixture.path().join("new")).unwrap(), b"new bytes");
    assert_eq!(cut.consistency(), Consistency::Scan);
    assert!(matches!(
        snapshot(Source::Captured(&cut), Require::PointInTime, true),
        Err(Error::Unsupported { .. })
    ));
}
