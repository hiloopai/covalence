use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use covalence_cas_checked::{
    Authority, Cache, Error, Evidence, Legacy, Mirrored, Operation, Provider, Query, RangeLimits,
    Scope, Unchecked, View, Vouched, WalkLimits,
};
use covalence_cas_kv::Compression;
use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::{Sha256Policy, SqliteCas};
use covalence_cas_trait::{Cas, Put, PutDrisl};
use covalence_kv_memory::MemoryKv;
use covalence_lib_cid::{Blake3, Cid, Fact, Format, Multicodec, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use covalence_cas_checked_test_vectors::{Case, VECTORS, exercise};

#[derive(Debug, PartialEq, Eq)]
struct Seen {
    principal: String,
    namespace: String,
    snapshot: String,
    version: u64,
    key: Cid,
}

#[derive(Default)]
struct Trace(Mutex<Vec<Seen>>);

impl Trace {
    fn record(&self, query: &Query<'_>) {
        let scope = query.scope();
        self.0.lock().unwrap().push(Seen {
            principal: scope.principal().into(),
            namespace: scope.namespace().into(),
            snapshot: scope.snapshot().into(),
            version: scope.policy_version(),
            key: query.key(),
        });
    }
}

struct Faults {
    base: Legacy,
    cases: HashMap<Cid, Case>,
    trace: Trace,
}

impl Faults {
    fn over(store: Arc<dyn Cas>) -> Self {
        let mut cases = HashMap::new();
        for (payload, case) in VECTORS {
            let key = Blake3::of(payload).into();
            if matches!(case, Case::Good | Case::OtherCodec) {
                assert_eq!(store.put(Bytes::from_static(payload)).unwrap(), key);
            }
            cases.insert(key, case);
        }
        Self {
            base: Legacy::local(store),
            cases,
            trace: Trace::default(),
        }
    }
}

impl Provider for Faults {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        self.trace.record(query);
        match self.cases.get(&query.key()).unwrap() {
            Case::Good => self.base.read(query),
            Case::Wrong => Ok(Some(Evidence::Vouched(Vouched(Bytes::from_static(
                b"wrong",
            ))))),
            Case::Other => Ok(Some(Evidence::Fact(
                Fact::<Blake3>::of(Bytes::from_static(b"other")).widen(),
            ))),
            Case::OtherCodec => {
                let answer = self.base.read(query)?.unwrap();
                let bytes = match answer {
                    Evidence::Fact(fact) => fact.bytes().clone(),
                    Evidence::Unchecked(Unchecked(bytes)) => bytes,
                    Evidence::Vouched(_) => panic!("wrong fixture level"),
                };
                let fact = Fact::new(query.key(), bytes)
                    .unwrap()
                    .with_codec(Multicodec::DAG_CBOR)
                    .unwrap();
                Ok(Some(Evidence::Fact(fact)))
            }
            Case::Denied => Err(Error::Denied),
            Case::Miss => self.base.read(query),
            Case::Io => Err(io::Error::other("provider broke").into()),
        }
    }
}

#[test]
fn local_retained_facts_keep_the_requested_codec_byte_limit_and_grant() {
    let store = MemoryCas::default().into_dyn();
    let bytes = Bytes::from_static(&[0xf6]);
    let key = store.put(bytes.clone()).unwrap();
    let drisl = Cid::new(Format::DRISL_BLAKE3, key.digest()).unwrap();
    let provider = Legacy::local(store);
    let revoked = Arc::new(AtomicBool::new(false));
    let view = View::new(
        scope("first", Instant::now() + Duration::from_secs(60)),
        Arc::new({
            let revoked = revoked.clone();
            move |scope: &Scope, op, key: &Cid| {
                if revoked.load(Ordering::Relaxed) {
                    return Err(Error::Denied);
                }
                allow(scope, op, key)
            }
        }),
        Arc::new(ReadWith(move |query: &Query<'_>| {
            let evidence = provider.read(query)?;
            assert!(
                matches!(&evidence, Some(Evidence::Fact(fact)) if *fact.claim() == query.key())
            );
            Ok(evidence)
        })),
    );
    assert_eq!(view.get(drisl, 1).unwrap().unwrap().bytes(), &bytes);
    assert!(matches!(view.get(drisl, 0), Err(Error::Budget)));
    revoked.store(true, Ordering::Relaxed);
    assert!(matches!(view.get(drisl, 1), Err(Error::Denied)));
}

struct Cold {
    trace: Trace,
}

impl Provider for Cold {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        self.trace.record(query);
        Ok(None)
    }
}

struct ReadWith<F>(F);

impl<F> Provider for ReadWith<F>
where
    F: Fn(&Query<'_>) -> Result<Option<Evidence>, Error> + Send + Sync,
{
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        (self.0)(query)
    }
}

struct StageWith {
    storage: Legacy,
    fact: Fact,
}

impl Provider for StageWith {
    fn read(&self, _query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        unreachable!()
    }

    fn stage(&self, query: &Query<'_>, _fact: Fact) -> Result<(), Error> {
        self.storage.stage(query, self.fact.clone())
    }
}

fn scope(principal: &str, until: Instant) -> Scope {
    Scope::new(
        principal.into(),
        "namespace".into(),
        "snapshot".into(),
        5,
        until,
    )
}

fn allow(scope: &Scope, _: Operation, _: &Cid) -> Result<(), Error> {
    assert!(matches!(scope.principal(), "first" | "second"));
    assert_eq!(scope.namespace(), "namespace");
    assert_eq!(scope.snapshot(), "snapshot");
    assert_eq!(scope.policy_version(), 5);
    Ok(())
}

#[test]
fn same_vectors_on_each_provider_and_principal() {
    for topology in ["memory", "sqlite", "remote-cache", "mirrored"] {
        let store: Arc<dyn Cas> = if topology == "sqlite" {
            Arc::new(SqliteCas::open_in_memory().unwrap())
        } else {
            Arc::new(MemoryCas::default())
        };
        let faults = Arc::new(Faults::over(store));
        let cold = Arc::new(Cold {
            trace: Trace::default(),
        });
        let provider: Arc<dyn Provider> = if topology == "mirrored" {
            Arc::new(Mirrored::new(faults.clone(), cold.clone()))
        } else {
            faults.clone()
        };
        let until = Instant::now() + Duration::from_secs(60);
        exercise(
            topology,
            provider,
            topology != "remote-cache",
            |principal| (scope(principal, until), Arc::new(allow)),
            || faults.trace.0.lock().unwrap().len(),
            || {
                faults
                    .trace
                    .0
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .principal
                    .clone()
            },
        );
        let mirrored = cold.trace.0.lock().unwrap();
        assert_eq!(mirrored.len(), if topology == "mirrored" { 4 } else { 0 });
        assert!(
            mirrored
                .iter()
                .all(|seen| seen.key == Blake3::of(b"missing").into())
        );
    }
}

#[test]
fn fallthrough_keeps_the_query_and_checks_the_second_child() {
    let origin = Arc::new(Faults::over(Arc::new(MemoryCas::default())));
    let cache = Arc::new(Cache::new(origin.clone(), 4, 64));
    let cold = Arc::new(Cold {
        trace: Trace::default(),
    });
    let mirror = Arc::new(Mirrored::new(cold.clone(), cache.clone()));
    let until = Instant::now() + Duration::from_secs(60);
    for principal in ["first", "second"] {
        let view = View::new(scope(principal, until), Arc::new(allow), mirror.clone());
        assert!(matches!(
            view.get(Blake3::of(b"different fact").into(), 64),
            Err(Error::Corrupt)
        ));
        assert!(view.get(Blake3::of(b"good").into(), 64).unwrap().is_some());
    }
    assert_eq!(
        *cold.trace.0.lock().unwrap(),
        *origin.trace.0.lock().unwrap()
    );
    assert_eq!(cache.entries().unwrap(), 2);
}

#[test]
fn levels_leases_and_live_grants_do_not_collapse() {
    let origin = Arc::new(Faults::over(Arc::new(MemoryCas::default())));
    let blocked = Arc::new(AtomicBool::new(false));
    let until = Instant::now() + Duration::from_secs(60);
    let direct = View::new(scope("first", until), Arc::new(allow), origin.clone());
    let key = Blake3::of(b"wrong payload").into();
    let Unchecked(raw) = direct.get_unchecked(key, 64).unwrap().unwrap();
    let Vouched(vouched) = direct.get_vouched(key, 64).unwrap().unwrap();
    assert_eq!(raw, "wrong");
    assert_eq!(vouched, raw);
    assert!(matches!(direct.get(key, 64), Err(Error::Corrupt)));

    let cache = Arc::new(Cache::new(origin.clone(), 1, 4));
    let authority = {
        let blocked = blocked.clone();
        Arc::new(move |scope: &Scope, operation: Operation, key: &Cid| {
            allow(scope, operation, key)?;
            if blocked.load(Ordering::Relaxed) {
                Err(Error::Denied)
            } else {
                Ok(())
            }
        })
    };
    let view = View::new(scope("first", until), authority.clone(), cache.clone());
    let key = Blake3::of(b"good").into();
    assert!(view.get(key, 4).unwrap().is_some());
    assert!(matches!(view.get(key, 3), Err(Error::Budget)));
    blocked.store(true, Ordering::Relaxed);
    let before = origin.trace.0.lock().unwrap().len();
    assert!(matches!(view.get_unchecked(key, 4), Err(Error::Denied)));
    assert!(matches!(view.get_vouched(key, 4), Err(Error::Denied)));
    assert!(matches!(view.get(key, 4), Err(Error::Denied)));
    assert_eq!(cache.entries().unwrap(), 1);
    assert_eq!(origin.trace.0.lock().unwrap().len(), before);

    blocked.store(false, Ordering::Relaxed);
    let expired = view.with_scope(scope("first", Instant::now()));
    assert!(matches!(expired.get(key, 4), Err(Error::Denied)));
    let renewed = view.with_scope(scope("second", until));
    assert!(renewed.get(key, 4).unwrap().is_some());
    assert_eq!(cache.entries().unwrap(), 1);
    assert_eq!(origin.trace.0.lock().unwrap().len(), before + 1);
}

#[test]
fn a_read_query_cannot_stage_and_a_wrong_fact_cannot_write() {
    let store = Arc::new(MemoryCas::default());
    let payload = b"requested";
    let fact: Fact = Fact::<Blake3>::of(Bytes::from_static(payload)).widen();
    let key = *fact.claim();
    let access = scope("first", Instant::now() + Duration::from_secs(60));
    let read_only = {
        let storage = Legacy::local(store.clone());
        let fact = fact.clone();
        View::new(
            access.clone(),
            Arc::new(|_: &Scope, operation, _: &Cid| match operation {
                Operation::Read => Ok(()),
                Operation::Stage => Err(Error::Denied),
            }),
            Arc::new(ReadWith(move |query: &Query<'_>| {
                storage.stage(query, fact.clone())?;
                Ok(None)
            })),
        )
    };
    assert!(matches!(read_only.get(key, 64), Err(Error::Denied)));
    assert!(store.is_empty());

    for wrong_fact in [
        Fact::<Blake3>::of(Bytes::from_static(b"other")).widen(),
        fact.clone().with_codec(Multicodec::DAG_CBOR).unwrap(),
    ] {
        let staged = View::new(
            access.clone(),
            Arc::new(allow),
            Arc::new(StageWith {
                storage: Legacy::local(store.clone()),
                fact: wrong_fact,
            }),
        );
        assert!(matches!(
            staged.stage(key, payload.len() as u64, &payload[..], 64),
            Err(Error::Corrupt)
        ));
        assert!(store.is_empty());
    }

    let record = Fact::<Blake3>::of(Bytes::from_static(&[0xf6]))
        .widen()
        .with_codec(Multicodec::DAG_CBOR)
        .unwrap();
    let record_key = *record.claim();
    let view = View::new(access, Arc::new(allow), Arc::new(Legacy::local(store)));
    view.stage(record_key, 1, record.bytes().as_ref(), 64)
        .unwrap();
    assert_eq!(view.get(record_key, 64).unwrap(), Some(record));
}

#[test]
fn typed_writes_validate_before_storing_and_raw_writes_keep_their_bytes() {
    let stores: [Arc<dyn Cas>; 3] = [
        Arc::new(MemoryCas::default()),
        Arc::new(SqliteCas::open_in_memory().unwrap()),
        Arc::new(covalence_cas_kv::KvCas::new(Arc::new(MemoryKv::default()))),
    ];
    let link = Value::Link(Blake3::of(b"link target").into());
    let bytes: Bytes = link.encode().unwrap().into();
    let raw = Fact::<Blake3>::of(bytes.clone()).widen();
    let typed = raw.clone().with_codec(Multicodec::DAG_CBOR).unwrap();
    for store in stores {
        assert!(store.put_drisl(bytes.clone()).is_err());
        let overlong = Bytes::from_static(&[0x18, 0x00]);
        assert!(store.put_bdasl(overlong.clone()).is_err());
        assert!(!store.has(&Blake3::of(&overlong).into()).unwrap());
        assert!(!store.has(typed.claim()).unwrap());
        let scope = scope("first", Instant::now() + Duration::from_secs(60));
        let view = View::new(
            scope,
            Arc::new(allow),
            Arc::new(Legacy::local(store.clone())),
        );
        assert!(matches!(
            view.stage(
                *typed.claim(),
                bytes.len() as u64,
                bytes.as_ref(),
                bytes.len()
            ),
            Err(Error::MalformedRecord)
        ));
        assert!(!store.has(typed.claim()).unwrap());
        let invalid = Fact::<Blake3>::of(overlong.clone())
            .widen()
            .with_codec(Multicodec::DAG_CBOR)
            .unwrap();
        assert!(matches!(
            view.stage_bdasl(
                *invalid.claim(),
                overlong.len() as u64,
                overlong.as_ref(),
                overlong.len()
            ),
            Err(Error::MalformedRecord)
        ));
        assert!(!store.has(invalid.claim()).unwrap());
        view.stage_bdasl(
            *typed.claim(),
            bytes.len() as u64,
            bytes.as_ref(),
            bytes.len(),
        )
        .unwrap();
        let fact = view.get(*typed.claim(), bytes.len()).unwrap().unwrap();
        assert_eq!(Value::from_fact(&fact).unwrap(), link);

        let opaque = Bytes::from_static(b"\xffopaque bytes");
        let raw = Fact::<Blake3>::of(opaque.clone()).widen();
        view.stage(
            *raw.claim(),
            opaque.len() as u64,
            opaque.as_ref(),
            opaque.len(),
        )
        .unwrap();
        assert_eq!(view.get(*raw.claim(), opaque.len()).unwrap(), Some(raw));
        assert_eq!(
            Cid::from(store.put_bdasl(bytes.clone()).unwrap()),
            *typed.claim()
        );
    }
}

#[test]
fn a_shared_issuer_admits_each_principal_separately() {
    let origin = Arc::new(Faults::over(Arc::new(MemoryCas::default())));
    let cache = Arc::new(Cache::new(origin.clone(), 4, 64));
    let second_allowed = Arc::new(AtomicBool::new(false));
    let authority = {
        let second_allowed = second_allowed.clone();
        Arc::new(move |scope: &Scope, operation: Operation, key: &Cid| {
            allow(scope, operation, key)?;
            if scope.principal() == "second" && !second_allowed.load(Ordering::Relaxed) {
                return Err(Error::Denied);
            }
            Ok(())
        })
    };
    let until = Instant::now() + Duration::from_secs(60);
    let first = View::new(scope("first", until), authority, cache.clone());
    let second = first.with_scope(scope("second", until));
    let key = Blake3::of(b"good").into();
    assert!(first.get(key, 4).unwrap().is_some());
    assert!(matches!(second.get(key, 4), Err(Error::Denied)));
    assert_eq!(cache.entries().unwrap(), 1);
    second_allowed.store(true, Ordering::Relaxed);
    for view in [&second, &first, &second] {
        assert_eq!(*view.get(key, 4).unwrap().unwrap().claim(), key);
    }
    assert_eq!(cache.entries().unwrap(), 2);
    let calls = origin.trace.0.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].principal, "first");
    assert_eq!(calls[1].principal, "second");
}

#[test]
fn cache_isolates_authorities_even_when_scope_fields_match() {
    let origin = Arc::new(Faults::over(Arc::new(MemoryCas::default())));
    let cache = Arc::new(Cache::new(origin.clone(), 4, 64));
    let access = scope("first", Instant::now() + Duration::from_secs(60));
    let first = View::new(access.clone(), Arc::new(allow), cache.clone());
    let second = View::new(access, Arc::new(allow), cache.clone());
    let key = Blake3::of(b"good").into();

    assert!(first.get(key, 64).unwrap().is_some());
    assert!(first.get(key, 64).unwrap().is_some());
    assert_eq!(origin.trace.0.lock().unwrap().len(), 1);
    assert!(second.get(key, 64).unwrap().is_some());
    assert!(second.get(key, 64).unwrap().is_some());
    assert_eq!(origin.trace.0.lock().unwrap().len(), 2);
    assert_eq!(cache.entries().unwrap(), 2);
}

#[test]
fn final_denial_discards_admissions_in_nested_caches() {
    let origin = Arc::new(Faults::over(Arc::new(MemoryCas::default())));
    let inner = Arc::new(Cache::new(origin.clone(), 4, 64));
    let outer = Arc::new(Cache::new(inner.clone(), 4, 64));
    let revoked = Arc::new(AtomicBool::new(false));
    let authority: Arc<dyn Authority> = {
        let revoked = revoked.clone();
        Arc::new(move |_: &Scope, _: Operation, _: &Cid| {
            if revoked.load(Ordering::Relaxed) {
                return Err(Error::Denied);
            }
            Ok(())
        })
    };
    let access = scope("first", Instant::now() + Duration::from_secs(60));
    let wrapped = {
        let outer = outer.clone();
        let revoked = revoked.clone();
        ReadWith(move |query: &Query<'_>| {
            let answer = outer.read(query)?;
            assert!(answer.is_some());
            revoked.store(true, Ordering::Relaxed);
            Ok(answer)
        })
    };
    let key = Blake3::of(b"good").into();
    let view = View::new(access.clone(), authority.clone(), Arc::new(wrapped));
    assert!(matches!(view.get(key, 64), Err(Error::Denied)));
    assert_eq!(inner.entries().unwrap(), 0);
    assert_eq!(outer.entries().unwrap(), 0);

    revoked.store(false, Ordering::Relaxed);
    let view = View::new(access, authority, outer.clone());
    assert!(matches!(
        view.get_range(
            key,
            1..5,
            RangeLimits {
                proof_bytes: 64,
                fallback_bytes: Some(64),
            },
        ),
        Err(Error::Bounds)
    ));
    assert_eq!(inner.entries().unwrap(), 0);
    assert_eq!(outer.entries().unwrap(), 0);
    assert!(view.get(key, 64).unwrap().is_some());
    assert_eq!(inner.entries().unwrap(), 1);
    assert_eq!(outer.entries().unwrap(), 1);
    assert_eq!(origin.trace.0.lock().unwrap().len(), 3);
}

#[test]
fn unsupported_hashes_are_not_misses_or_corruption() {
    let cold = Arc::new(Cold {
        trace: Trace::default(),
    });
    let access = scope("first", Instant::now() + Duration::from_secs(60));
    let sha256 = Sha256::of(b"indexed").into();
    for provider in [
        Legacy::local(Arc::new(MemoryCas::default())),
        Legacy::streaming(Arc::new(MemoryKv::default()), Compression::gzip(6), 64)
            .with_sha256_reads(),
    ] {
        let mirror = Arc::new(Mirrored::new(Arc::new(provider), cold.clone()));
        let view = View::new(access.clone(), Arc::new(allow), mirror);
        assert!(matches!(view.get(sha256, 64), Err(Error::Unsupported)));
    }
    assert!(cold.trace.0.lock().unwrap().is_empty());

    let sqlite = SqliteCas::open_in_memory_with(Sha256Policy::Always).unwrap();
    Put::<Blake3>::put(&sqlite, Bytes::from_static(b"indexed")).unwrap();
    let view = View::new(
        access.clone(),
        Arc::new(allow),
        Arc::new(Legacy::local(Arc::new(sqlite)).with_sha256_reads()),
    );
    assert_eq!(view.get(sha256, 64).unwrap().unwrap().claim(), &sha256);
    assert!(
        view.get(Sha256::of(b"missing").into(), 64)
            .unwrap()
            .is_none()
    );

    let unknown_hash = Cid::new(
        Format {
            codec: Multicodec::RAW,
            hash: Multicodec(0x300001),
        },
        &[0; 32],
    )
    .unwrap();
    let unchecked = ReadWith(|_: &Query<'_>| {
        Ok(Some(Evidence::Unchecked(Unchecked(Bytes::from_static(
            b"bytes",
        )))))
    });
    let cache = Arc::new(Cache::new(Arc::new(unchecked), 4, 64));
    let view = View::new(access, Arc::new(allow), cache.clone());
    assert!(matches!(
        view.get(unknown_hash, 64),
        Err(Error::Unsupported)
    ));
    assert_eq!(cache.entries().unwrap(), 0);
}

#[test]
fn batches_walks_and_staging_enforce_limits_and_grants() {
    let store = Arc::new(MemoryCas::default());
    let root = Blake3::of(b"root").into();
    let child = Blake3::of(b"child").into();
    let absent = Blake3::of(b"absent").into();
    let revoke_child = Arc::new(AtomicBool::new(false));
    let authority = {
        let revoke_child = revoke_child.clone();
        Arc::new(move |_: &Scope, _: Operation, key: &Cid| {
            if *key == child && revoke_child.load(Ordering::Relaxed) {
                Err(Error::Denied)
            } else {
                Ok(())
            }
        })
    };
    let view = View::new(
        scope("first", Instant::now() + Duration::from_secs(60)),
        authority,
        Arc::new(Legacy::local(store.clone())),
    );
    view.stage(root, 4, &b"root"[..], 4).unwrap();
    view.stage(child, 5, &b"child"[..], 5).unwrap();
    assert!(matches!(
        view.stage(root, 4, &b"rooX"[..], 4),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        view.stage(root, 4, &b"root+"[..], 4),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        view.stage(root, 4, &b"roo"[..], 4),
        Err(Error::Incomplete)
    ));
    assert_eq!(store.len(), 2);

    let keys = [child, absent, root];
    let batch = view.get_many(&keys, 3, 9).unwrap();
    assert_eq!(
        batch
            .iter()
            .map(|item| item.as_ref().map(|fact| *fact.claim()))
            .collect::<Vec<_>>(),
        [Some(child), None, Some(root)]
    );
    assert!(matches!(view.get_many(&keys, 2, 9), Err(Error::Budget)));
    assert!(matches!(view.get_many(&keys, 3, 8), Err(Error::Budget)));

    let links = |fact: &Fact, visit: &mut dyn FnMut(Cid) -> Result<(), Error>| {
        if fact.claim() == &root {
            visit(child)?;
            visit(child)?;
        }
        Ok(())
    };
    let limits = WalkLimits {
        blocks: 2,
        bytes: 9,
        depth: 1,
        references: 3,
    };
    let success = view
        .walk(&[root], limits, links)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        success.iter().map(Fact::claim).collect::<Vec<_>>(),
        [&root, &child]
    );
    let mut resumed = view.walk(&[root], limits, links).unwrap();
    assert_eq!(resumed.next().unwrap().unwrap().claim(), &root);
    revoke_child.store(true, Ordering::Relaxed);
    assert!(matches!(resumed.next(), Some(Err(Error::Denied))));
    assert!(resumed.next().is_none());
    let mut shallow = view
        .walk(
            &[root],
            WalkLimits {
                references: 1,
                ..limits
            },
            links,
        )
        .unwrap();
    assert!(matches!(shallow.next(), Some(Err(Error::Budget))));
}
