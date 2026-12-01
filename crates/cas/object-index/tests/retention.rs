#![cfg(feature = "retention")]

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{ClaimKind, DomainServer, Limits};
use covalence_cas_trait::{Cas, Put};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;
use serde_json::Value as Json;
use tempfile::TempDir;

const LIMITS: Limits = Limits {
    blocks: 32,
    bytes: 65536,
    rows: 0,
};
const VECTORS: &str =
    include_str!("../../../../prototypes/cas-provider-laws/vectors/arena-retention.json");

fn drisl(store: &dyn Cas, value: &Value) -> Cid<Bdasl> {
    let bytes = value.encode().unwrap();
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    assert!(store.put(bytes.into()).unwrap().same_multihash(&cid.into()));
    cid
}

#[test]
fn independent_claims_replay_lean_vectors() {
    let vectors: Json = serde_json::from_str(VECTORS).unwrap();
    for case in vectors["cases"].as_array().unwrap() {
        let source = MemoryCas::default();
        let label = case["name"].as_str().unwrap();
        let bytes: &[u8] = if label.starts_with("shared-pdf") {
            include_bytes!("fixtures/shared.pdf")
        } else {
            b"fixture import"
        };
        let shared = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes);
        let _: Cid = source.put(bytes.to_vec().into()).unwrap();
        let dir = TempDir::new().unwrap();
        let mut server = DomainServer::open(dir.path().join("server.db")).unwrap();
        let kinds: Vec<_> = case["guards"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kind| match kind.as_str().unwrap() {
                "job" => ClaimKind::Job,
                "snapshot" => ClaimKind::Snapshot,
                "backup" => ClaimKind::Backup,
                "reader" => ClaimKind::Reader,
                kind => panic!("unknown Lean claim kind: {kind}"),
            })
            .collect();
        for (index, kind) in kinds.iter().enumerate() {
            let name = index.to_string();
            let root = drisl(
                &source,
                &Value::List(vec![Value::String(name.clone()), Value::Link(shared)]),
            );
            server.copy(&source, root, LIMITS, "primary").unwrap();
            server.retain(*kind, &name, root).unwrap();
            assert_eq!(
                server.read(*kind, &name, shared).unwrap().unwrap().as_ref(),
                bytes
            );
        }
        let mut active = vec![true; kinds.len()];
        for (release, delete) in case["release"]
            .as_array()
            .unwrap()
            .iter()
            .zip(case["collect"].as_array().unwrap())
        {
            let index = release.as_u64().unwrap() as usize;
            active[index] = false;
            assert!(
                server.release(kinds[index], &index.to_string()).unwrap(),
                "{label}"
            );
            assert!(
                server
                    .read(kinds[index], &index.to_string(), shared)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                server.collect(shared, "primary").unwrap(),
                delete.as_bool().unwrap(),
                "{label}"
            );
            for (index, kind) in kinds.iter().enumerate().filter(|(index, _)| active[*index]) {
                assert_eq!(
                    server
                        .read(*kind, &index.to_string(), shared)
                        .unwrap()
                        .unwrap()
                        .as_ref(),
                    bytes
                );
            }
        }
    }
}
