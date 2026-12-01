use std::num::NonZeroU64;

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{DomainId, Error, ObjectId, ObjectIndex};
use covalence_cas_prolly::Map;
#[cfg(feature = "retention")]
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

fn object(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}

fn domain(n: u8) -> DomainId {
    DomainId(O256::from_array([n; 32]))
}

#[cfg(feature = "retention")]
#[test]
fn reopened_sqlite_preserves_local_aliases_and_historical_null()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("objects.sqlite");
    let task = object(0);
    let other = object(10);
    let (root, edited_root, first_slot, second_slot) = {
        let cas = SqliteCas::open(&path)?.into_dyn();
        let state = ObjectIndex::empty(cas)?
            .put(task, &Value::Null)?
            .put(other, &Value::Integer(9))?;
        let (a, first_slot) = state.attach(domain(2), task)?;
        let (b, _) = a.attach(domain(3), other)?;
        let (both, second_slot) = b.attach(domain(3), task)?;
        assert_eq!((first_slot.get(), second_slot.get()), (1, 2));
        assert_eq!(both.objects_root(), state.objects_root());
        let (retried, slot) = both.attach(domain(3), task)?;
        assert_eq!((retried.root(), slot), (both.root(), second_slot));
        let edited = both.put(task, &Value::String("checked".into()))?;
        assert_ne!(both.objects_root(), edited.objects_root());
        (both.root(), edited.root(), first_slot, second_slot)
    };
    let cas = SqliteCas::open(&path)?.into_dyn();
    let before = ObjectIndex::open(cas.clone(), root)?;
    assert_eq!(before.content_cid(task)?, Some(Value::Null.cid()?));
    assert_eq!(Value::Null.encode()?, [0xf6]);
    assert_eq!(
        Value::Null.cid()?.to_string(),
        "bafyr4idbvg7rb4h75xd5y52ytlrkwtfibmagzadomy3oig3aiegnr4f3yq"
    );
    assert_eq!(before.get(task)?, Some(Value::Null));
    assert_eq!(before.get(object(99))?, None);
    assert_eq!(before.resolve(domain(88), first_slot)?, None);
    let after = ObjectIndex::open(cas, edited_root)?;
    for (scope, slot) in [(domain(2), first_slot), (domain(3), second_slot)] {
        assert_eq!(before.identify(scope, slot)?, Some(task));
        assert_eq!(after.slot_for(scope, task)?, Some(slot));
        assert_eq!(
            after.resolve(scope, slot)?,
            Some((task, Value::String("checked".into())))
        );
    }
    assert_eq!(after.identify(domain(3), first_slot)?, Some(other));
    Ok(())
}

#[test]
fn branch_local_numbers_require_publication_on_the_expected_head() -> Result<(), Error> {
    let state = ObjectIndex::empty(MemoryCas::default().into_dyn())?
        .put(object(1), &Value::Null)?
        .put(object(2), &Value::Bool(true))?;
    let base_root = state.root();
    assert_eq!(state.slot_for(domain(1), object(1))?, None);
    assert_eq!(state.root(), base_root);
    let (left, first) = state.attach(domain(1), object(1))?;
    let (right, contested) = state.attach(domain(1), object(2))?;
    assert_eq!(first, contested);
    assert_ne!(left.root(), right.root());
    assert_eq!(state.slot_for(domain(1), object(1))?, None);
    assert_eq!(left.slot_for(domain(1), object(1))?, Some(first));
    assert_eq!(right.slot_for(domain(1), object(1))?, None);
    assert_eq!(state.identify(domain(1), first)?, None);
    assert_eq!(right.identify(domain(1), first)?, Some(object(2)));
    let (replayed, next) = left.attach(domain(1), object(2))?;
    assert_eq!(next.get(), 2);
    assert_eq!(replayed.identify(domain(1), first)?, Some(object(1)));
    assert!(matches!(
        state.attach(domain(1), object(3)),
        Err(Error::UnknownObject { .. })
    ));
    Ok(())
}

#[test]
fn a_link_to_an_unavailable_value_is_an_error() -> Result<(), Box<dyn std::error::Error>> {
    let cas = MemoryCas::default().into_dyn();
    let empty = ObjectIndex::empty(cas.clone())?;
    let id = object(12);
    let missing = Value::String("unavailable".into()).cid()?;
    let objects = Map::build(
        cas.clone(),
        [(
            Bytes::copy_from_slice(id.0.as_bytes()),
            Value::Link(missing),
        )],
    )?;
    let descriptor = map([
        ("$type", Value::String("vc.cov.object-index.v1".into())),
        ("names", Value::Link(empty.objects_root())),
        ("objects", Value::Link(objects.root())),
    ]);
    cas.put(descriptor.encode()?.into())?;
    let partial = ObjectIndex::open(cas, descriptor.cid()?)?;
    assert_eq!(partial.content_cid(id)?, Some(missing));
    let observation = match partial.get(id) {
        Err(Error::MissingBlock { cid }) if cid == missing => "missing",
        other => panic!("expected missing content {missing}, got {other:?}"),
    };
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/object-index.json"
    ))?;
    assert_eq!(observation, vector["incomplete"]);
    assert_eq!(partial.identify(domain(1), NonZeroU64::MIN)?, None);
    Ok(())
}
