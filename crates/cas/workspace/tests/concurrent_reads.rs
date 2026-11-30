use std::{
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::Duration,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put};
use covalence_cas_vfs::{Path, Profile, Tree, file};
use covalence_cas_workspace::{
    Basis, Durability, Outcome, ROOT, SnapshotRequest, Store, WorkspaceId,
};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

const PROFILE: Profile = Profile::CANDIDATE;
const ID: WorkspaceId = WorkspaceId([1; 16]);
const FILES: [(&str, &[u8]); 2] = [("a", b"first basis file"), ("b", b"second basis file")];
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Rendezvous {
    arrived: Mutex<usize>,
    both: Condvar,
}

impl Rendezvous {
    fn arrive(&self) {
        let mut arrived = self.arrived.lock().unwrap();
        *arrived += 1;
        self.both.notify_all();
        let (_arrived, timeout) = self
            .both
            .wait_timeout_while(arrived, TIMEOUT, |count| *count < 2)
            .unwrap();
        assert!(!timeout.timed_out(), "the other reader did not enter");
    }
}

struct GatedCas {
    inner: Arc<dyn Cas>,
    gated: [Cid; 2],
    rendezvous: Rendezvous,
}

impl Get for GatedCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        if self.gated.contains(key) {
            self.rendezvous.arrive();
        }
        self.inner.get_unchecked(key)
    }
}

impl AsyncGet for GatedCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        self.inner.aget_unchecked(key)
    }
}

impl Put for GatedCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for GatedCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        self.inner.aput(bytes)
    }
}

impl Cas for GatedCas {}

#[test]
fn unchanged_base_providers_and_cas_reads_each_run_in_parallel() {
    let cas = MemoryCas::default().into_dyn();
    let mut tree = Tree::empty(cas.clone(), PROFILE).unwrap();
    for (name, bytes) in FILES {
        tree = tree
            .write(&Path::parse(name).unwrap(), bytes, false)
            .unwrap();
    }
    let upstream = Arc::new(GatedCas {
        inner: cas.clone(),
        gated: FILES.map(|(_, bytes)| Blake3::of(bytes).into()),
        rendezvous: Rendezvous::default(),
    });
    let temp = tempfile::tempdir().unwrap();
    let ws = Store::open(temp.path(), Some(upstream.clone()))
        .unwrap()
        .create(ID, PROFILE, tree.root(), true)
        .unwrap();
    for with_provider in [true, false] {
        let providers = Rendezvous::default();
        thread::scope(|scope| {
            for (name, expected) in FILES {
                let ino = ws.lookup(ROOT, name.as_bytes()).unwrap().ino;
                let (ws, providers, cas) = (&ws, &providers, &cas);
                scope.spawn(move || {
                    let bytes = if with_provider {
                        ws.read_with_base(ino, 0, 4096, |content, range| {
                            assert_eq!(range, 0..expected.len() as u64);
                            providers.arrive();
                            Ok(Some(file::read_all(&**cas, PROFILE, content)?))
                        })
                    } else {
                        ws.read(ino, 0, 4096)
                    };
                    assert_eq!(bytes.unwrap().as_ref(), expected);
                });
            }
        });
    }
    assert_eq!(*upstream.rendezvous.arrived.lock().unwrap(), 2);
}

#[test]
fn in_flight_reads_keep_their_basis_across_truncate_write_and_fold() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let tree = Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .write(&Path::parse("f").unwrap(), b"original", false)
        .unwrap();
    let ws = store.create(ID, PROFILE, tree.root(), true).unwrap();
    ws.configure_local_read_cache(false, 4096).unwrap();
    let ino = ws.lookup(ROOT, b"f").unwrap().ino;

    thread::scope(|scope| {
        let readers = [true, false].map(|with_provider| {
            let (entered, wait_entered) = mpsc::channel();
            let (release, wait_release) = mpsc::channel();
            let (ws, cas) = (&ws, store.cas());
            let read = scope.spawn(move || {
                ws.read_with_base(ino, 0, 4096, |content, range| {
                    assert_eq!(range, 0..8);
                    entered.send(()).unwrap();
                    wait_release.recv_timeout(TIMEOUT).unwrap();
                    if with_provider {
                        Ok(Some(file::read_all(&**cas, PROFILE, content)?))
                    } else {
                        Ok(None)
                    }
                })
                .unwrap()
            });
            (read, wait_entered, release)
        });
        for (_, entered, _) in &readers {
            entered.recv_timeout(TIMEOUT).unwrap();
        }
        ws.setattr(ino, Some(0), None).unwrap();
        ws.write(ino, 0, b"new").unwrap();
        let request = SnapshotRequest {
            request_id: [2; 16],
            basis: Basis::Both,
            durability: Durability::Local,
        };
        ws.capture(request).unwrap();
        assert!(matches!(
            ws.snapshot(request).unwrap(),
            Outcome::Committed(_)
        ));
        for (_, _, release) in &readers {
            release.send(()).unwrap();
        }
        for (read, _, _) in readers {
            assert_eq!(read.join().unwrap().as_ref(), b"original");
        }
    });
    // An old fallback must not install the old bytes under this exact cache key.
    assert_eq!(ws.read(ino, 0, 4096).unwrap().as_ref(), b"new");
}

#[test]
fn in_flight_fallback_does_not_refill_an_invalidated_cache() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let tree = Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .write(&Path::parse("f").unwrap(), b"basis", false)
        .unwrap();
    let ws = store.create(ID, PROFILE, tree.root(), true).unwrap();
    ws.configure_local_read_cache(false, 4096).unwrap();
    let ino = ws.lookup(ROOT, b"f").unwrap().ino;
    let request = SnapshotRequest {
        request_id: [3; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };

    for boundary in ["capture", "fold", "reconfigure"] {
        thread::scope(|scope| {
            let (entered, wait_entered) = mpsc::channel();
            let (release, wait_release) = mpsc::channel();
            let ws = &ws;
            let read = scope.spawn(move || {
                ws.read_with_base(ino, 0, 4096, |_, _| {
                    entered.send(()).unwrap();
                    wait_release.recv_timeout(TIMEOUT).unwrap();
                    Ok(None)
                })
                .unwrap()
            });
            wait_entered.recv_timeout(TIMEOUT).unwrap();
            match boundary {
                "capture" => {
                    ws.capture(request).unwrap();
                }
                "fold" => {
                    assert!(matches!(
                        ws.snapshot(request).unwrap(),
                        Outcome::Committed(_)
                    ));
                }
                "reconfigure" => ws.configure_local_read_cache(false, 4096).unwrap(),
                _ => unreachable!(),
            }
            release.send(()).unwrap();
            assert_eq!(read.join().unwrap().as_ref(), b"basis");
        });

        let mut called = false;
        ws.read_with_base(ino, 0, 4096, |content, _| {
            called = true;
            Ok(Some(file::read_all(&**store.cas(), PROFILE, content)?))
        })
        .unwrap();
        assert!(
            called,
            "in-flight read repopulated the cache after {boundary}"
        );
    }
}
