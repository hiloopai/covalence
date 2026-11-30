use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Error as MapError;
use covalence_cas_trait::{AsyncGet, AsyncPut, CasFuture, Error as CasError, Get, Put, ready};
use serde_json::{Value as Json, json};

use super::*;

#[derive(Clone, Copy)]
enum Backing {
    Missing,
    Denied,
}

#[derive(Default)]
struct CountingCas {
    inner: MemoryCas,
    gets: AtomicUsize,
    fault: Mutex<Option<(Cid<Bdasl>, Backing)>>,
}

impl Get for CountingCas {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, CasError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        if let Some((leaf, fault)) = *self.fault.lock().unwrap()
            && cid.same_multihash(&leaf.into())
        {
            return match fault {
                Backing::Missing => Ok(None),
                Backing::Denied => Err(CasError::Backend {
                    source: std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                }),
            };
        }
        self.inner.get_unchecked(cid)
    }
}

impl AsyncGet for CountingCas {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}

impl Put for CountingCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for CountingCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for CountingCas {}

#[test]
fn derived_relation_lookups_check_backing_like_reopened_snapshots() -> Result<(), Error> {
    let cas = Arc::new(CountingCas::default());
    let (from, to) = (
        ObjectId(O256::from_array([1; 32])),
        ObjectId(O256::from_array([2; 32])),
    );
    let empty = ObjectIndex::empty(cas.clone())?;
    let inserted = empty.put_relation(from, to, &Value::Null)?;
    let commit = |state: &ObjectIndex, parents| {
        Commit {
            state: state.root(),
            parents,
            metadata: Value::Null,
        }
        .store(cas.as_ref())
    };
    let base = commit(&empty, vec![])?;
    let tip = commit(&inserted, vec![base])?;
    let policy = PolicyMap::store(cas.clone(), MergeRule::Manual, MergeRule::Manual, [].into())?;

    // The base has no relation map, so merge builds it rather than inheriting
    // a read-through map from an opened parent.
    let (result, merged) = merge(
        cas.clone(),
        base,
        [base, tip],
        policy,
        MergeLimits {
            commits: 2,
            changes: 1,
        },
    )?;
    assert_eq!(merged.root(), inserted.root());
    let reopened = ObjectIndex::open(
        cas.clone(),
        Commit::open(cas.as_ref(), result.commit)?.state,
    )?;
    let leaf = merged.relations.as_ref().unwrap().root();
    let vectors: Json = serde_json::from_str(include_str!(
        "../../../../../prototypes/cas-provider-laws/vectors/arena-merge.json"
    ))
    .unwrap();
    let observe = |index: &ObjectIndex| {
        let before = cas.gets.load(Ordering::Relaxed);
        let status = match index.relation(to, from) {
            Ok(None) => "absent",
            Err(Error::Map {
                source: MapError::Missing { cid },
            }) if cid == leaf => "missing",
            Err(Error::Map {
                source:
                    MapError::Cas {
                        source: CasError::Backend { source },
                    },
            }) if source
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                "denied"
            }
            other => panic!("unexpected relation lookup: {other:?}"),
        };
        json!({"status": status, "gets": cas.gets.load(Ordering::Relaxed) - before})
    };
    // Both the fresh handles and the reopened handle have had a successful
    // lookup before the backing starts returning misses and then denials.
    for (i, fault) in [None, Some(Backing::Missing), Some(Backing::Denied)]
        .into_iter()
        .enumerate()
    {
        *cas.fault.lock().unwrap() = fault.map(|fault| (leaf, fault));
        let joined = observe(&merged);
        assert_eq!(joined, observe(&inserted));
        assert_eq!(
            json!([joined, observe(&reopened)]),
            vectors["relation_reads"][i]
        );
    }
    Ok(())
}
