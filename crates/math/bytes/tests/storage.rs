use std::collections::BTreeMap;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Tm};
use covalence_lib_dasl::Value;
use covalence_math_bytes::storage::{self, Error, Limits, Loader, SegmentCid};
use covalence_math_nat::{Nat, literal, nat_type, special::value};

fn put(store: &mut BTreeMap<SegmentCid, Vec<u8>>, value: Value) -> SegmentCid {
    let (cid, bytes) = storage::encode(&value).unwrap();
    store.insert(cid, bytes);
    cid
}

fn check(term: &Value) -> Result<(), String> {
    Tm::decode(&MemoryCas::default(), term)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn nat(n: u16) -> Value {
    value(literal(&Nat::from(n)))
}

fn sample() -> (BTreeMap<SegmentCid, Vec<u8>>, SegmentCid) {
    let element = value(nat_type());
    let mut store = BTreeMap::new();
    let left = put(
        &mut store,
        storage::leaf(element.clone(), vec![nat(1), nat(2)]),
    );
    let empty = put(&mut store, storage::leaf(element.clone(), vec![]));
    let right = put(&mut store, storage::leaf(element.clone(), vec![nat(3)]));
    let nested = put(&mut store, storage::node(element.clone(), &[empty, right]));
    let root = put(&mut store, storage::node(element, &[left, nested, left]));
    (store, root)
}

#[test]
fn acyclic_cid_tree_preserves_order_and_cache_only_load_still_rechecks_the_mathematical_term() {
    let (store, root) = sample();
    let element = value(nat_type());
    let mut loader = Loader::default();
    let mut reads = 0;
    let loaded = loader
        .load(
            root,
            &element,
            |cid| {
                reads += 1;
                Ok(store.get(&cid).cloned())
            },
            check,
        )
        .unwrap();
    assert_eq!(reads, 5);
    assert_eq!(loader.cached_segments(), 5);
    assert_eq!(
        loaded,
        storage::list(
            element.clone(),
            vec![nat(1), nat(2), nat(3), nat(1), nat(2)]
        )
    );
    assert_ne!(root.0, loaded.cid().unwrap());
    let again = loader
        .load(root, &element, |_| panic!("authenticated cache"), check)
        .unwrap();
    assert_eq!(again, loaded);
    let rejecting = loader.load(
        root,
        &element,
        |_| panic!("authenticated cache"),
        |_| Err("changed checking policy".into()),
    );
    assert_eq!(
        rejecting.unwrap_err(),
        Error::Validation("changed checking policy".into())
    );
    loader.clear();
    assert_eq!(loader.cached_segments(), 0);
}

#[test]
fn pinned_storage_example_has_shape_independent_mathematical_sequence_identity() {
    let element = value(nat_type());
    let mut store = BTreeMap::new();
    let a = put(
        &mut store,
        storage::leaf(element.clone(), vec![nat(1), nat(2)]),
    );
    let b = put(&mut store, storage::leaf(element.clone(), vec![nat(3)]));
    let root = put(&mut store, storage::node(element.clone(), &[a, b, a]));
    assert_eq!(
        root.0.to_string(),
        "bafyr4idrl365l6572gbmoc4i25anejbjdry4kuz3pib7xgi5hveqxghu6m"
    );
    let loaded = Loader::default()
        .load(root, &element, |cid| Ok(store.get(&cid).cloned()), check)
        .unwrap();
    assert_eq!(
        loaded.cid().unwrap().to_string(),
        "bafyr4iazzfa7ecdk5ytr2xdwt6dcnwcfzzfl3v7l3dygrvu6anqge4jvsa"
    );
    let (nested_store, nested_root) = sample();
    assert_ne!(nested_root, root);
    let nested = Loader::default()
        .load(
            nested_root,
            &element,
            |cid| Ok(nested_store.get(&cid).cloned()),
            check,
        )
        .unwrap();
    assert_eq!(nested, loaded);
}

#[test]
fn missing_wrong_bytes_wrong_types_and_claimed_lengths_are_rejected() {
    let (store, root) = sample();
    let element = value(nat_type());
    assert_eq!(
        Loader::default()
            .load(root, &element, |_| Ok(None), check)
            .unwrap_err(),
        Error::Missing(root)
    );
    assert_eq!(
        Loader::default()
            .load(root, &element, |_| Ok(Some(vec![0])), check)
            .unwrap_err(),
        Error::Authentication
    );
    let wrong = value(covalence_math_nat::bool_type());
    assert_eq!(
        Loader::default()
            .load(root, &wrong, |cid| Ok(store.get(&cid).cloned()), check)
            .unwrap_err(),
        Error::Type
    );
    let mut claimed = storage::leaf(element.clone(), vec![nat(1)]);
    let Value::Map(fields) = &mut claimed else {
        unreachable!()
    };
    fields.insert("length".into(), Value::Integer(1_000_000));
    let mut malicious = BTreeMap::new();
    let cid = put(&mut malicious, claimed);
    assert!(matches!(
        Loader::default().load(cid, &element, |cid| Ok(malicious.get(&cid).cloned()), check),
        Err(Error::Malformed(_))
    ));
    let invalid = put(
        &mut malicious,
        storage::leaf(
            element.clone(),
            vec![value(covalence_math_nat::bool_literal(true))],
        ),
    );
    assert!(matches!(
        Loader::default().load(
            invalid,
            &element,
            |cid| Ok(malicious.get(&cid).cloned()),
            check
        ),
        Err(Error::Validation(_))
    ));
    let invalid_type = Value::Null;
    let empty_node = put(&mut malicious, storage::node(invalid_type.clone(), &[]));
    let mut loader = Loader::default();
    assert!(matches!(
        loader.load(
            empty_node,
            &invalid_type,
            |cid| Ok(malicious.get(&cid).cloned()),
            check
        ),
        Err(Error::Validation(_))
    ));
    assert_eq!(loader.cached_segments(), 0);
}

#[test]
fn logical_list_of_links_is_not_a_list_of_referents_and_node_link_fields_are_strict() {
    let (mut store, root) = sample();
    let element = value(nat_type());
    let links_as_nats = put(
        &mut store,
        storage::leaf(element.clone(), vec![Value::Link(root.0)]),
    );
    assert!(matches!(
        Loader::default().load(
            links_as_nats,
            &element,
            |cid| Ok(store.get(&cid).cloned()),
            check
        ),
        Err(Error::Validation(_))
    ));
    let mut invalid = storage::node(element.clone(), &[root]);
    let Value::Map(fields) = &mut invalid else {
        unreachable!()
    };
    fields.insert("segments".into(), Value::List(vec![nat(0)]));
    let invalid = put(&mut store, invalid);
    assert!(matches!(
        Loader::default().load(invalid, &element, |cid| Ok(store.get(&cid).cloned()), check),
        Err(Error::Malformed(_))
    ));
}

#[test]
fn nested_logical_lists_are_typed_without_reordering_or_implicit_link_dereference() {
    let mut store = BTreeMap::new();
    let nat_ty = value(nat_type());
    let nested_ty = value(covalence_math_list::list_type(&nat_type()));
    let a = storage::list(nat_ty.clone(), vec![nat(1), nat(2)]);
    let b = storage::list(nat_ty, vec![nat(3)]);
    let leaf = put(
        &mut store,
        storage::leaf(nested_ty.clone(), vec![a.clone(), b.clone()]),
    );
    let root = put(&mut store, storage::node(nested_ty.clone(), &[leaf, leaf]));
    let loaded = Loader::default()
        .load(root, &nested_ty, |cid| Ok(store.get(&cid).cloned()), check)
        .unwrap();
    assert_eq!(
        loaded,
        storage::list(nested_ty, vec![a.clone(), b.clone(), a, b])
    );
    // Flatten acts on interpreted mathematical lists. Storage links never
    // enter this logical term, and balance is not part of sequence meaning.
    let cas = std::sync::Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(cas.clone());
    let loaded_json =
        serde_json::from_str::<serde_json::Value>(&loaded.to_json().unwrap()).unwrap();
    let flatten = covalence_math_list::flatten(&nat_type(), &loaded_json);
    let receipt = session
        .submit_json(
            &serde_json::json!({"$type":"vc.cov.proof#termReduce", "term":flatten}).to_string(),
        )
        .unwrap();
    let theorem = session.theorem(&receipt.proof).unwrap();
    let expected = Tm::decode(
        cas.as_ref(),
        &storage::list(
            value(nat_type()),
            vec![nat(1), nat(2), nat(3), nat(1), nat(2), nat(3)],
        ),
    )
    .unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    let covalence_kernel::TmKind::Eq(args) = theorem.seq().rhs.kind() else {
        panic!("expected equality");
    };
    assert_eq!(args.last(), Some(&expected));
    let mut fresh = KernelSession::new(std::sync::Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        fresh
            .insert_block(
                Value::decode(fact.bytes()).unwrap().cid().unwrap().into(),
                fact.bytes().clone(),
            )
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    assert_eq!(
        fresh.replay(&receipt.proof).unwrap().judgment,
        receipt.judgment
    );
}

#[test]
fn resource_limits_cover_cached_and_uncached_tree_expansion() {
    let (store, root) = sample();
    let element = value(nat_type());
    let profiles = [
        (
            Limits {
                max_depth: 2,
                ..Limits::default()
            },
            "depth",
        ),
        (
            Limits {
                max_visits: 2,
                ..Limits::default()
            },
            "visits",
        ),
        (
            Limits {
                max_elements: 4,
                ..Limits::default()
            },
            "elements",
        ),
        (
            Limits {
                max_block_bytes: 1,
                ..Limits::default()
            },
            "block bytes",
        ),
        (
            Limits {
                max_fetched_bytes: store[&root].len(),
                ..Limits::default()
            },
            "fetched bytes",
        ),
    ];
    for (profile, expected) in profiles {
        let result =
            Loader::new(profile).load(root, &element, |cid| Ok(store.get(&cid).cloned()), check);
        assert_eq!(result.unwrap_err(), Error::Limit(expected));
    }
    let mut no_cache = Loader::new(Limits {
        max_cache_bytes: 0,
        ..Limits::default()
    });
    no_cache
        .load(root, &element, |cid| Ok(store.get(&cid).cloned()), check)
        .unwrap();
    assert_eq!(no_cache.cached_segments(), 0);
    // Repeated links must count output size, even when children were cached.
    let mut retained = store.clone();
    let (cid, block) =
        storage::encode(&storage::node(element.clone(), &[root, root, root])).unwrap();
    retained.insert(cid, block);
    let mut loader = Loader::new(Limits {
        max_elements: 8,
        ..Limits::default()
    });
    loader
        .load(root, &element, |cid| Ok(retained.get(&cid).cloned()), check)
        .unwrap();
    assert_eq!(
        loader
            .load(cid, &element, |cid| Ok(retained.get(&cid).cloned()), check)
            .unwrap_err(),
        Error::Limit("elements")
    );
}
