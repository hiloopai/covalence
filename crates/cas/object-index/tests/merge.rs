use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{
    Commit, DomainId, Error, Limits, MergeKey, MergeLimits, MergeRule, ObjectId, ObjectIndex,
    PolicyMap,
};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, GetExt, Put, map, ready};
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use serde_json::{Value as Json, json};

const BUDGET: MergeLimits = MergeLimits {
    commits: 20,
    changes: 100,
};

fn object(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}
fn domain() -> DomainId {
    DomainId(O256::from_array([13; 32]))
}
fn save(cas: &dyn Cas, state: &ObjectIndex, parents: &[Cid<Bdasl>]) -> Result<Cid<Bdasl>, Error> {
    Commit {
        state: state.root(),
        parents: parents.to_vec(),
        metadata: Value::Null,
    }
    .store(cas)
}

fn vectors() -> Json {
    serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/arena-merge.json"
    ))
    .unwrap()
}

#[test]
fn model_manual_rows_ordered_pins_and_exact_alias_remaps() -> Result<(), Error> {
    let expected = vectors();
    let cas = MemoryCas::default().into_dyn();
    let policy = PolicyMap::store(cas.clone(), MergeRule::Manual, MergeRule::Manual, [].into())?;
    let initial = ObjectIndex::empty(cas.clone())?
        .put(object(1), &Value::Null)?
        .put(object(2), &Value::Null)?;
    let (mut left, _) = initial.attach(domain(), object(1))?;
    let (right, _) = initial.attach(domain(), object(2))?;
    let (mut right, _) = right.attach(domain(), object(1))?;
    // Unchanged second-parent alias in a different domain must not be reported.
    let (r, _) = right.attach(DomainId(O256::from_array([14; 32])), object(1))?;
    right = r;
    let mut base_state = initial;
    let other = object(99);
    let manual = expected["manual"].as_array().unwrap();
    for (i, case) in manual.iter().enumerate() {
        let key = object(20 + u8::try_from(i).unwrap());
        for (side, index) in [&mut base_state, &mut left, &mut right]
            .into_iter()
            .enumerate()
        {
            if let Some(value) = case["inputs"][side].as_i64() {
                *index = index.put_relation(key, other, &Value::Integer(value))?;
            }
        }
    }
    let base = save(&*cas, &base_state, &[])?;
    let l = save(&*cas, &left, &[base])?;
    let r = save(&*cas, &right, &[base])?;
    let result = Commit::merge(cas.clone(), base, [l, r], policy, BUDGET)?;
    assert_eq!(
        result,
        Commit::merge(cas.clone(), base, [l, r], policy, BUDGET)?
    );
    assert_ne!(
        result.commit,
        Commit::merge(cas.clone(), base, [r, l], policy, BUDGET)?.commit
    );
    let header = Commit::open(&*cas, result.commit)?;
    let Value::Map(meta) = &header.metadata else {
        panic!("merge evidence missing")
    };
    let mut pins = json!([null, null, null, null, null]);
    let known = |value: &Value, cid, symbolic| {
        if *value == Value::Link(cid) {
            json!(symbolic)
        } else {
            Json::Null
        }
    };
    pins[0] = known(&meta["base"], base, 10);
    assert_eq!(header.parents.len(), 2);
    pins[1] = known(&Value::Link(header.parents[0]), l, 11);
    pins[2] = known(&Value::Link(header.parents[1]), r, 12);
    pins[3] = known(&meta["policy"], policy, 20);
    if let Value::Integer(v) = meta["policy_version"] {
        pins[4] = json!(v);
    }
    assert_eq!(pins, expected["pins"]);

    let merged = ObjectIndex::open(cas.clone(), header.state)?;
    assert_eq!(
        json!([
            merged.slot_for(domain(), object(1))?,
            merged.slot_for(domain(), object(2))?
        ]),
        expected["aliases"]
    );
    assert_eq!(
        json!(
            result
                .remaps
                .iter()
                .map(|m| {
                    assert_eq!(m.domain, domain());
                    assert_eq!(right.identify(m.domain, m.from).unwrap(), Some(m.object));
                    assert_eq!(merged.identify(m.domain, m.to).unwrap(), Some(m.object));
                    (m.object.0.as_bytes()[0], m.from.get(), m.to.get())
                })
                .collect::<Vec<_>>()
        ),
        expected["remaps"]
    );
    let Value::List(remaps) = &meta["remaps"] else {
        panic!("bad remap encoding")
    };
    assert_eq!(remaps.len(), result.remaps.len());
    assert!(result.pending.is_empty());
    let mut checked_conflicts = 0;
    for (i, case) in manual.iter().enumerate() {
        let key = object(20 + u8::try_from(i).unwrap());
        let outcome = &case["outcome"];
        if let Some(inputs) = outcome.get("conflict") {
            let item = &result.conflicts[checked_conflicts];
            checked_conflicts += 1;
            assert_eq!(item.key, MergeKey::Relation(key, other));
            let found = item.inputs.map(|cid| {
                cid.map(|cid| {
                    let bytes = cas.get_fact(&cid.into()).unwrap().unwrap();
                    let Value::Integer(n) = Value::from_fact(&bytes).unwrap() else {
                        panic!("expected integer")
                    };
                    n
                })
            });
            assert_eq!(json!(found), *inputs);
            assert_eq!(merged.relation(key, other)?, left.relation(key, other)?);
        } else {
            let expected = outcome["value"].as_i64().map(Value::Integer);
            assert_eq!(merged.relation(key, other)?, expected);
        }
    }
    assert_eq!(checked_conflicts, result.conflicts.len());
    let Value::List(conflicts) = &meta["conflicts"] else {
        panic!("bad conflict encoding")
    };
    assert_eq!(conflicts.len(), checked_conflicts);
    assert!(matches!(
        Commit::merge(cas.clone(), base, [result.commit, r], policy, BUDGET),
        Err(Error::UnresolvedMerge)
    ));
    assert!(matches!(
        Commit::merge(cas.clone(), l, [l, r], policy, BUDGET),
        Err(Error::NotCommonBase)
    ));
    for limits in [
        MergeLimits {
            commits: 2,
            ..BUDGET
        },
        MergeLimits {
            changes: 0,
            ..BUDGET
        },
    ] {
        assert!(matches!(
            Commit::merge(cas.clone(), base, [l, r], policy, limits),
            Err(Error::MergeBudget)
        ));
    }
    ObjectIndex::admit_history(
        cas,
        result.commit,
        Limits {
            blocks: 100,
            bytes: 100_000,
            rows: 100,
        },
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Fault {
    Missing,
    Corrupt,
    Denied,
}

struct FaultStore {
    inner: Arc<dyn Cas>,
    cid: Cid,
    fault: Fault,
}

impl Get for FaultStore {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        if !key.same_multihash(&self.cid) {
            return self.inner.get_unchecked(key);
        }
        match self.fault {
            Fault::Missing => Ok(None),
            Fault::Corrupt => Ok(Some("not the requested bytes".into())),
            Fault::Denied => Err(covalence_cas_trait::Op::Get.unsupported()),
        }
    }
}
impl AsyncGet for FaultStore {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}
impl Put for FaultStore {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        self.inner.put(bytes)
    }
}
impl AsyncPut for FaultStore {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for FaultStore {}

#[test]
fn fields_pending_and_hard_read_failures_are_distinct() -> Result<(), Error> {
    let cas = MemoryCas::default().into_dyn();
    let id = object(1);
    let policy = PolicyMap::store(
        cas.clone(),
        MergeRule::Manual,
        MergeRule::Fields,
        [(id, MergeRule::Fields)].into(),
    )?;
    let initial = map([("a", Value::Null), ("b", Value::Null)]);
    let left_value = map([("b", Value::Null), ("added", Value::Bool(true))]);
    let right_value = map([("a", Value::Null), ("b", Value::Integer(2))]);
    let expected = map([("b", Value::Integer(2)), ("added", Value::Bool(true))]);
    let base = ObjectIndex::empty(cas.clone())?
        .put(id, &initial)?
        .put_relation(id, object(2), &initial)?;
    let left = base
        .put(id, &left_value)?
        .put_relation(id, object(2), &left_value)?;
    let right = base
        .put(id, &right_value)?
        .put_relation(id, object(2), &right_value)?
        .put_relation(object(2), id, &Value::Null)?;
    let b = save(&*cas, &base, &[])?;
    let l = save(&*cas, &left, &[b])?;
    let r = save(&*cas, &right, &[b])?;
    let missing = right.content_cid(id)?.unwrap();
    let store = |cid: Cid<Bdasl>, fault| {
        FaultStore {
            inner: cas.clone(),
            cid: cid.into(),
            fault,
        }
        .into_dyn()
    };

    let draft = Commit::merge(store(missing, Fault::Missing), b, [l, r], policy, BUDGET)?;
    assert!(draft.conflicts.is_empty());
    assert_eq!(draft.pending.len(), 2);
    let symbolic = |candidate, cid, token| if candidate == cid { token } else { 0 };
    let pending = &vectors()["pending"];
    let header = Commit::open(&*cas, draft.commit)?;
    let draft_state = ObjectIndex::open(cas.clone(), header.state)?;
    assert_eq!(
        json!({"draft": symbolic(draft_state.content_cid(id)?, left.content_cid(id)?, 2),
        "missing": draft.pending[0].missing.iter().map(|cid| symbolic(Some(*cid), Some(missing), 3)).collect::<Vec<_>>() }),
        *pending
    );
    let Value::Map(meta) = header.metadata else {
        panic!("expected evidence")
    };
    let Value::List(rows) = &meta["pending"] else {
        panic!("expected pending rows")
    };
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.links().eq([missing])));
    for fault in [Fault::Corrupt, Fault::Denied] {
        assert!(matches!(
            Commit::merge(store(missing, fault), b, [l, r], policy, BUDGET),
            Err(Error::Store { .. })
        ));
    }
    for cid in [l, policy, right.objects_root()] {
        assert!(
            matches!(Commit::merge(store(cid, Fault::Missing), b, [l, r], policy, BUDGET), Err(Error::MissingBlock { cid: got }) if got == cid)
        );
    }
    let clean = Commit::merge(cas.clone(), b, [l, r], policy, BUDGET)?;
    assert!(clean.pending.is_empty() && clean.conflicts.is_empty());
    let merged = ObjectIndex::open(cas.clone(), Commit::open(&*cas, clean.commit)?.state)?;
    assert_eq!(merged.get(id)?, Some(expected.clone()));
    assert_eq!(merged.relation(id, object(2))?, Some(expected));
    assert_eq!(merged.relation(object(2), id)?, Some(Value::Null));
    Ok(())
}

#[test]
fn field_conflicts_do_not_wait_for_unused_payloads() -> Result<(), Error> {
    let cas = MemoryCas::default().into_dyn();
    let policy = PolicyMap::store(cas.clone(), MergeRule::Manual, MergeRule::Fields, [].into())?;
    let (from, to) = (object(1), object(2));
    let original = map([("x", Value::Integer(0)), ("y", Value::Integer(0))]);
    let edited = map([("x", Value::Integer(0)), ("y", Value::Integer(1))]);
    let cids = [original.cid()?, Value::Null.cid()?, edited.cid()?];
    let initial = ObjectIndex::empty(cas.clone())?.put_relation(from, to, &original)?;
    let b = save(&*cas, &initial, &[])?;
    let deleted = save(&*cas, &initial.remove_relation(from, to)?, &[b])?;
    let non_map = save(&*cas, &initial.put_relation(from, to, &Value::Null)?, &[b])?;
    let edited = save(&*cas, &initial.put_relation(from, to, &edited)?, &[b])?;

    let vectors = vectors();
    for (parents, expected) in [
        ([deleted, edited], &vectors["delete_edit"][0]),
        ([edited, deleted], &vectors["delete_edit"][1]),
        ([non_map, edited], &vectors["non_map"]),
    ] {
        let complete = Commit::merge(cas.clone(), b, parents, policy, BUDGET)?;
        for fault in [Fault::Missing, Fault::Corrupt, Fault::Denied] {
            let scoped = FaultStore {
                inner: cas.clone(),
                cid: cids[2].into(),
                fault,
            };
            let result = Commit::merge(scoped.into_dyn(), b, parents, policy, BUDGET)?;
            assert_eq!(result, complete);
            assert!(result.pending.is_empty());
            let [conflict] = result.conflicts.as_slice() else {
                panic!("expected one conflict, got {:?}", result.conflicts);
            };
            assert_eq!(conflict.key, MergeKey::Relation(from, to));
            assert_eq!(
                json!({"conflict": conflict.inputs.map(|cid| cid.map(|cid|
                    1 + cids.iter().position(|&known| known == cid).unwrap()))}),
                *expected
            );
        }
    }

    // A missing base observed *before* a non-map does not hide the conflict.
    let scoped = FaultStore {
        inner: cas.clone(),
        cid: cids[0].into(),
        fault: Fault::Missing,
    };
    let parents = [non_map, edited];
    assert_eq!(
        Commit::merge(scoped.into_dyn(), b, parents, policy, BUDGET)?,
        Commit::merge(cas, b, parents, policy, BUDGET)?
    );
    Ok(())
}

#[test]
fn first_parent_aliases_are_not_rewritten_to_fit_an_older_second_parent() -> Result<(), Error> {
    let cas = MemoryCas::default().into_dyn();
    let policy = PolicyMap::store(cas.clone(), MergeRule::Manual, MergeRule::Manual, [].into())?;
    let initial = ObjectIndex::empty(cas.clone())?
        .put(object(1), &Value::Null)?
        .put(object(2), &Value::Null)?;
    let base = save(&*cas, &initial, &[])?;
    let (left, _) = initial.attach(domain(), object(1))?;
    let (right, _) = initial.attach(domain(), object(2))?;
    let l = save(&*cas, &left, &[base])?;
    let r = save(&*cas, &right, &[base])?;
    let merged = Commit::merge(cas.clone(), base, [l, r], policy, BUDGET)?.commit;
    let another = save(&*cas, &right.put(object(2), &Value::Bool(true))?, &[r])?;
    // r is an ancestor of both but its #1 has already been remapped on merged.
    let replay = Commit::merge(cas, r, [merged, another], policy, BUDGET)?;
    assert_eq!(replay.remaps.len(), 1);
    assert_eq!(replay.remaps[0].object, object(2));
    assert_eq!(
        (replay.remaps[0].from.get(), replay.remaps[0].to.get()),
        (1, 2)
    );
    Ok(())
}
