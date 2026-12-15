use covalence_lean_export::{Dag, Export, Limits};
fn fixture() -> Vec<u8> {
    br#"{"meta":{"format":{"version":"3.1.0"},"lean":{"version":"4.35.0-rc4"},"extra":{"$link":"literal metadata"}}}
{"str":{"pre":0,"str":"P"},"in":1}
{"sort":0,"ie":0}
{"axiom":{"name":1,"levelParams":[],"type":0,"isUnsafe":false}}
"#.to_vec()
}

#[cfg(feature = "cas")]
#[test]
fn stored_export_matches_portable_manifest_and_enforces_traversal_limits() {
    use covalence_cas_client::WalkError;
    use covalence_cas_memory::MemoryCas;
    use covalence_lean_export::StoreError;

    let export = Export::parse(&fixture(), Limits::default()).unwrap();
    let expected = export.to_dag().unwrap();
    let store = MemoryCas::default();
    let root = export.put(&store).unwrap();
    assert_eq!(root.to_string(), expected.root());
    let restored = Export::get(&store, root.into(), Limits::default(), 16).unwrap();
    let actual = restored.to_dag().unwrap();
    assert_eq!(actual.root(), expected.root());
    assert_eq!(actual.blocks(), expected.blocks());
    assert!(matches!(
        Export::get(&store, root.into(), Limits::default(), 1),
        Err(StoreError::Walk {
            source: WalkError::BlockLimit
        })
    ));
}
#[test]
fn portable_dag_roundtrip_and_tamper() {
    let ex = Export::parse(&fixture(), Limits::default()).unwrap();
    let dag = ex.to_dag().unwrap();
    let rebuilt =
        Dag::from_blocks(dag.root().into(), dag.blocks().clone(), Limits::default()).unwrap();
    let decoded = Export::parse(rebuilt.to_ndjson(), Limits::default()).unwrap();
    assert_eq!(
        ex.events().iter().map(|e| e.json()).collect::<Vec<_>>(),
        decoded
            .events()
            .iter()
            .map(|e| e.json())
            .collect::<Vec<_>>()
    );
    let mut blocks = dag.blocks().clone();
    blocks.insert(dag.root().into(), covalence_lib_dasl::Value::Null);
    assert!(Dag::from_blocks(dag.root().into(), blocks, Limits::default()).is_err());
}
#[test]
fn rejects_forward_refs_duplicate_ids_keys_and_budgets() {
    let input = fixture();
    for old_new in [
        ("\"sort\":0", "\"sort\":9"),
        ("\"in\":1", "\"in\":2"),
        ("\"type\":0", "\"type\":0,\"type\":0"),
    ] {
        let s = String::from_utf8(input.clone())
            .unwrap()
            .replace(old_new.0, old_new.1);
        assert!(Export::parse(s.as_bytes(), Limits::default()).is_err());
    }
    assert!(
        Export::parse(
            &input,
            Limits {
                bytes: 4,
                ..Limits::default()
            }
        )
        .is_err()
    );
    assert!(
        Export::parse(
            &input,
            Limits {
                events: 1,
                ..Limits::default()
            }
        )
        .is_err()
    );
}
