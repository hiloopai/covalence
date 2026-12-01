//! Replay the checked model's detached snapshots, local aliases and reads.
use std::num::NonZeroU64;

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{Commit, DomainId, Error, Limits, ObjectId, ObjectIndex};
use covalence_cas_trait::Cas;
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;
use serde_json::json;

fn object(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}

fn domain(n: u8) -> DomainId {
    DomainId(O256::from_array([n; 32]))
}

fn identify(state: &ObjectIndex, owner: u8, number: NonZeroU64) -> Result<Option<u8>, Error> {
    Ok(state
        .identify(domain(owner), number)?
        .map(|id| id.0.as_bytes()[0]))
}

fn read(state: &ObjectIndex, id: u8) -> Result<serde_json::Value, Error> {
    Ok(match state.get(object(id))? {
        None => json!("absent"),
        Some(Value::Null) => json!({"found": null}),
        Some(Value::String(text)) => json!({"found": text}),
        other => panic!("unexpected fixture value {other:?}"),
    })
}

#[test]
fn replay_lean_object_index() -> Result<(), Box<dyn std::error::Error>> {
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/object-index.json"
    ))?;
    let done = Value::String("done".into());
    let base = ObjectIndex::empty(MemoryCas::default().into_dyn())?
        .put(object(1), &Value::Null)?
        .put(object(2), &done)?;
    let (left, first) = base.attach(domain(11), object(1))?;
    let (right, contested) = base.attach(domain(11), object(2))?;
    let (both, second) = left.attach(domain(11), object(2))?;
    let (all, other) = both.attach(domain(12), object(2))?;
    let (_, retried) = all.attach(domain(11), object(2))?;
    let (three, third) = all
        .put(object(3), &Value::Null)?
        .attach(domain(11), object(3))?;
    let edited = all.put(object(1), &done)?;

    assert_eq!(
        json!([first, contested, second, other, retried].map(NonZeroU64::get)),
        expected["assigned"]
    );
    assert_eq!(
        json!([
            identify(&base, 11, first)?,
            identify(&left, 11, first)?,
            identify(&right, 11, contested)?,
            identify(&all, 11, second)?,
            identify(&all, 12, other)?
        ]),
        expected["identities"]
    );
    let reverse = |id| -> Result<_, Error> {
        Ok(three.slot_for(domain(11), object(id))?.map(NonZeroU64::get))
    };
    assert_eq!(
        json!({
            "assigned": third.get(),
            "before": [identify(&all, 11, first)?, identify(&all, 11, second)?],
            "after": [
                identify(&three, 11, first)?,
                identify(&three, 11, second)?,
                identify(&three, 11, third)?,
            ],
            "reverse": [reverse(1)?, reverse(2)?, reverse(3)?],
        }),
        expected["third_attachment"]
    );
    assert_eq!(
        json!([read(&all, 1)?, read(&edited, 1)?, read(&all, 9)?]),
        expected["reads"]
    );
    Ok(())
}

#[test]
fn replay_lean_ordered_commit_and_alias_collision() -> Result<(), Box<dyn std::error::Error>> {
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/arena-publication.json"
    ))?;
    let cas = MemoryCas::default().into_dyn();
    let base = ObjectIndex::empty(cas.clone())?
        .put(object(1), &Value::Integer(101))?
        .put(object(2), &Value::Integer(102))?;
    let save = |state: &ObjectIndex, parents| {
        Commit {
            state: state.root(),
            parents,
            metadata: Value::Null,
        }
        .store(&*cas)
    };
    let root = save(&base, vec![])?;
    let (winner, first) = base.attach(domain(11), object(1))?;
    let (loser, collision) = base.attach(domain(11), object(2))?;
    let (merged, second) = winner.attach(domain(11), object(2))?;
    let l = save(&winner, vec![root])?;
    let r = save(&loser, vec![root])?;
    let m = save(&merged, vec![l, r])?;
    let reopened = Commit::open(&*cas, m)?;
    let parent_order: Vec<_> = reopened
        .parents
        .into_iter()
        .map(|parent| {
            if parent == l {
                21
            } else if parent == r {
                22
            } else {
                0
            }
        })
        .collect();
    let state = ObjectIndex::open(cas.clone(), reopened.state)?;
    assert_eq!(json!(parent_order), expected["parent_order"]);
    assert_eq!(json!([first.get(), collision.get()]), expected["detached"]);
    assert_eq!(json!(second.get()), expected["replayed"]);
    assert_eq!(
        json!([identify(&state, 11, first)?, identify(&state, 11, second)?]),
        expected["identities"]
    );
    assert_eq!(identify(&loser, 11, collision)?, Some(2));
    ObjectIndex::admit_history(
        cas,
        m,
        Limits {
            blocks: 50,
            bytes: 1 << 16,
            rows: 50,
        },
    )?;
    Ok(())
}
