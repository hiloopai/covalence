//! Replay the Lean models' OCI vectors against the layer importer, the recipe
//! path and the Rosetta store: `OciLayers`, `OciRecipe` and `OciRosetta` in
//! `prototypes/cas-provider-laws`.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Change, Error, ImageError, Metadata, Projection, Rootfs, Rosetta};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};

use covalence_cas_vfs::{Entry, Path};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;
use covalence_oci_spec::{Algorithm, Digest, Reference, media_type};
use serde_json::Value;

fn vectors(name: &str) -> Value {
    let path = format!(
        "{}/../../../prototypes/cas-provider-laws/vectors/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn number(value: &Value) -> u64 {
    value.as_u64().unwrap()
}

fn path(text: &str) -> Path {
    if text.is_empty() {
        Path::root()
    } else {
        Path::parse(text).unwrap()
    }
}

fn metadata(meta: &Value) -> Metadata {
    let mut metadata = Metadata {
        uid: number(&meta["uid"]) as u32,
        gid: number(&meta["gid"]) as u32,
        mode: number(&meta["mode"]) as u16,
        mtime_seconds: number(&meta["mtime"]) as i64,
        mtime_nanos: 0,
        xattrs: BTreeMap::new(),
        hardlink: None,
    };
    metadata.hardlink = None;
    metadata
}

/// A member as the model writes it, with its raw path bytes in the header so
/// that `..`, absolute and empty components reach the importer unchanged.
fn member(tar: &mut tar::Builder<Vec<u8>>, member: &Value) {
    let raw = text(&member["path"]).as_bytes();
    let meta = metadata(&member["meta"]);
    let (kind, data, link): (_, &[u8], &[u8]) = match text(&member["type"]) {
        "dir" => (tar::EntryType::Directory, b"", b""),
        "file" => (
            tar::EntryType::Regular,
            text(&member["data"]).as_bytes(),
            b"",
        ),
        "symlink" => (
            tar::EntryType::Symlink,
            b"",
            text(&member["target"]).as_bytes(),
        ),
        "char" => (tar::EntryType::Char, b"", b""),
        "block" => (tar::EntryType::Block, b"", b""),
        "fifo" => (tar::EntryType::Fifo, b"", b""),
        other => panic!("member type {other}"),
    };
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(data.len() as u64);
    header.set_mode(meta.mode.into());
    header.set_uid(meta.uid.into());
    header.set_gid(meta.gid.into());
    header.set_mtime(meta.mtime_seconds as u64);
    header.as_old_mut().name[..raw.len()].copy_from_slice(raw);
    header.as_old_mut().linkname[..link.len()].copy_from_slice(link);
    header.set_cksum();
    tar.append(&header, data).unwrap();
}

fn layer(members: &[Value]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for entry in members {
        member(&mut tar, entry);
    }
    tar.into_inner().unwrap()
}

fn apply(projection: &mut Projection, tar: &[u8], diff_id_ok: bool) -> Result<(), Error> {
    let diff_id = if diff_id_ok {
        Digest::sha256(tar)
    } else {
        Digest::sha256(b"not this layer")
    };
    projection.apply(media_type::OCI_LAYER, tar, &diff_id, 1 << 20)
}

fn error_kind(error: &Error) -> &'static str {
    match error {
        Error::Archive { .. } => "archive",
        Error::Unsupported { .. } => "unsupported",
        Error::DiffId => "diff-id",
        Error::Absent { .. } => "missing",
        other => panic!("unexpected error {other}"),
    }
}

/// Every entry of a projected root filesystem, as the model prints it.
fn tree(rootfs: &Rootfs) -> BTreeMap<String, Value> {
    let mut tree = BTreeMap::new();
    for item in rootfs.tree().walk().unwrap() {
        let (path, entry) = item.unwrap();
        let attrs = rootfs.metadata(&path).unwrap().unwrap();
        assert_eq!(attrs.mtime_nanos, 0);
        let meta = serde_json::json!({
            "uid": attrs.uid, "gid": attrs.gid, "mode": attrs.mode, "mtime": attrs.mtime_seconds,
        });
        let name = path.to_string();
        let value = match &entry {
            Entry::Directory { .. } => {
                serde_json::json!({"path": name, "type": "dir", "meta": meta})
            }
            Entry::File { .. } => {
                let data = rootfs.tree().read(&path).unwrap();
                serde_json::json!({"path": name, "type": "file",
                    "data": std::str::from_utf8(&data).unwrap(), "meta": meta})
            }
            Entry::Symlink { target } => {
                serde_json::json!({"path": name, "type": "symlink",
                    "target": std::str::from_utf8(target).unwrap(), "meta": meta})
            }
        };
        tree.insert(name, value);
    }
    tree
}

fn expected_tree(expect: &Value) -> BTreeMap<String, Value> {
    expect["tree"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| (text(&node["path"]).to_owned(), node.clone()))
        .collect()
}

fn cas() -> Arc<dyn Cas> {
    MemoryCas::default().into_dyn()
}

#[test]
fn layer_application_matches_the_model() {
    let document = vectors("oci-layers.json");
    // The model reads every member's components as it reads their text, so
    // the importer, which sees only the text, reads what the model reads.
    assert_eq!(document["canonical"], true);
    let cases = document["cases"].as_array().unwrap();
    assert!(cases.len() >= 40);
    for case in cases {
        let name = text(&case["name"]);
        let mut projection = Projection::new(cas());
        let result = case["layers"]
            .as_array()
            .unwrap()
            .iter()
            .try_for_each(|layer_case| {
                let tar = layer(layer_case["members"].as_array().unwrap());
                apply(
                    &mut projection,
                    &tar,
                    layer_case["diff_id_ok"].as_bool().unwrap(),
                )
            });
        let expect = &case["expect"];
        match result {
            Ok(()) => {
                let rootfs = projection.finish().unwrap();
                assert_eq!(tree(&rootfs), expected_tree(expect), "{name}");
            }
            Err(error) => {
                assert_eq!(
                    Some(error_kind(&error)),
                    expect["error"].as_str(),
                    "{name}: {error}"
                );
                assert!(matches!(projection.finish(), Err(Error::Incomplete)));
            }
        }
    }
}

fn change(op: &Value) -> Change {
    let target = path(text(&op["path"]));
    match text(&op["op"]) {
        "write" => Change::File {
            path: target,
            bytes: Bytes::copy_from_slice(text(&op["data"]).as_bytes()),
            metadata: metadata(&op["meta"]),
        },
        "mkdir" => Change::Directory {
            path: target,
            metadata: metadata(&op["meta"]),
        },
        "symlink" => Change::Symlink {
            path: target,
            target: Bytes::copy_from_slice(text(&op["target"]).as_bytes()),
            metadata: metadata(&op["meta"]),
        },
        "delete" => Change::Remove { path: target },
        "clear" => Change::Clear { path: target },
        "set-meta" => Change::Metadata {
            path: target,
            metadata: metadata(&op["meta"]),
        },
        other => panic!("op {other}"),
    }
}

fn changes(ops: &Value) -> Vec<Change> {
    ops.as_array().unwrap().iter().map(change).collect()
}

/// The members of a recorded layer: their paths and types, as the model's
/// layers list them.
fn recorded_members(tar: &[u8]) -> Vec<(Vec<u8>, &'static str)> {
    let mut archive = tar::Archive::new(tar);
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let kind = match entry.header().entry_type() {
                tar::EntryType::Directory => "dir",
                tar::EntryType::Regular => "file",
                tar::EntryType::Symlink => "symlink",
                other => panic!("recorded {other:?}"),
            };
            (entry.path_bytes().into_owned(), kind)
        })
        .collect()
}

#[test]
fn recipe_and_layers_converge_as_the_model_proves() {
    let document = vectors("oci-recipe.json");
    let cases = document["cases"].as_array().unwrap();
    assert!(cases.len() >= 15);
    for case in cases {
        let name = text(&case["name"]);
        let store = cas();
        let base = changes(&case["base"]);
        let step = changes(&case["ops"]);
        let expect = &case["expect"];
        let start = || {
            let mut projection = Projection::new(store.clone());
            projection.apply_changes(&base).unwrap();
            projection
        };

        // Direct application.
        let mut direct = start();
        let result = direct.apply_changes(&step);
        let Some(expected_layers) = case["layers"].as_array() else {
            let error = result.expect_err(name);
            assert_eq!(Some(error_kind(&error)), expect["error"].as_str(), "{name}");
            let mut recorder = start();
            let error = recorder.record_changes(&step).expect_err(name);
            assert_eq!(Some(error_kind(&error)), expect["error"].as_str(), "{name}");
            continue;
        };
        result.unwrap();
        let direct = direct.finish().unwrap();
        assert_eq!(tree(&direct), expected_tree(expect), "{name}: direct");

        // The model's own layers, through the importer.
        let mut imported = start();
        for members in expected_layers {
            let tar = layer(members.as_array().unwrap());
            apply(&mut imported, &tar, true).unwrap();
        }
        assert_eq!(
            imported.finish().unwrap().root(),
            direct.root(),
            "{name}: model layers"
        );

        // The layers Rust records, through the importer.
        let mut recorder = start();
        let recorded = recorder.record_changes(&step).unwrap();
        assert_eq!(
            recorder.finish().unwrap().root(),
            direct.root(),
            "{name}: recorder"
        );
        assert_eq!(recorded.len(), expected_layers.len(), "{name}: layer count");
        let mut replayed = start();
        for (tar, members) in recorded.iter().zip(expected_layers) {
            let expected: Vec<_> = members
                .as_array()
                .unwrap()
                .iter()
                .map(|member| {
                    let kind = match text(&member["type"]) {
                        "dir" => "dir",
                        "file" => "file",
                        "symlink" => "symlink",
                        other => panic!("{other}"),
                    };
                    (text(&member["path"]).as_bytes().to_vec(), kind)
                })
                .collect();
            assert_eq!(recorded_members(tar), expected, "{name}: members");
            apply(&mut replayed, tar, true).unwrap();
        }
        assert_eq!(
            replayed.finish().unwrap().root(),
            direct.root(),
            "{name}: recorded layers"
        );
    }
}

/// A CAS whose bytes the test can replace or remove, as a faulty or
/// malicious store would.
#[derive(Default)]
struct FaultCas {
    inner: MemoryCas,
    faults: Mutex<HashMap<Cid, Option<Bytes>>>,
}

impl Get for FaultCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        if let Some(fault) = self.faults.lock().unwrap().get(key) {
            return Ok(fault.clone());
        }
        self.inner.get_unchecked(key)
    }
}

impl AsyncGet for FaultCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for FaultCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        let key = self.inner.put(bytes)?;
        self.faults.lock().unwrap().remove(&key);
        Ok(key)
    }
}

impl AsyncPut for FaultCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for FaultCas {}

fn read_kind(result: Result<Option<Bytes>, ImageError>, expected: &[u8]) -> &'static str {
    match result {
        Ok(Some(bytes)) if bytes == expected => "ok",
        Ok(Some(_)) => "wrong",
        Ok(None) => "missing",
        Err(ImageError::MissingBlock { .. }) => "missing-block",
        Err(ImageError::Cid { .. }) => "corrupt",
        Err(ImageError::Spec { .. }) => "mismatch",
        Err(ImageError::Size { .. }) => "size",
        Err(other) => panic!("unexpected {other}"),
    }
}

#[test]
fn rosetta_store_matches_the_model() {
    let document = vectors("oci-rosetta.json");
    let scripts = document["scripts"].as_array().unwrap();
    assert!(scripts.len() >= 17);
    let repository = "library/rosetta".parse().unwrap();
    let algorithm = |name: &Value| Algorithm::from_name(text(name)).unwrap();
    let digest = |label: &Value, alg: &Value| Digest::of(algorithm(alg), text(label).as_bytes());
    // A digest the model prints as `{"blob": label, "alg": algorithm}`.
    let named = |found: &Value| digest(&found["blob"], &found["alg"]);
    let sha256 = Value::String("sha256".into());
    let bytes = |label: &Value| Bytes::copy_from_slice(text(label).as_bytes());
    for script in scripts {
        let name = text(&script["name"]);
        let cas = Arc::new(FaultCas::default());
        let mut store = Rosetta::empty(cas.clone()).unwrap();
        let mut labels = HashMap::new();
        let mut media = HashMap::new();
        for op in script["ops"].as_array().unwrap() {
            let context = format!("{name}: {op}");
            let expect = &op["expect"];
            match text(&op["op"]) {
                "put" => {
                    let claim = digest(&op["claim"], &op["alg"]);
                    let result = store.put(&claim, text(&op["media"]), bytes(&op["blob"]));
                    match result {
                        Ok(info) => {
                            assert_eq!(text(expect), "ok", "{context}");
                            let first = media
                                .entry(claim.clone())
                                .or_insert_with(|| text(&op["media"]).to_owned());
                            assert_eq!(&info.media_type, first, "{context}");
                            assert_eq!(info.cid, Blake3::of(text(&op["blob"]).as_bytes()));
                            labels.insert(claim, text(&op["blob"]).to_owned());
                        }
                        Err(ImageError::Spec { .. }) => assert_eq!(text(expect), "mismatch"),
                        Err(other) => panic!("{context}: {other}"),
                    }
                }
                "get" => {
                    let result = store.get(&digest(&op["blob"], &op["alg"]));
                    let kind = read_kind(result, text(&op["blob"]).as_bytes());
                    assert_eq!(kind, text(expect), "{context}");
                }
                "corrupt" => {
                    let cid: Cid = Blake3::of(text(&op["blob"]).as_bytes()).into();
                    cas.faults
                        .lock()
                        .unwrap()
                        .insert(cid, Some(bytes(&op["with"])));
                }
                "lose" => {
                    let cid: Cid = Blake3::of(text(&op["blob"]).as_bytes()).into();
                    cas.faults.lock().unwrap().insert(cid, None);
                }
                "tag" => {
                    let tag = text(&op["name"]).parse().unwrap();
                    match store.tag(&repository, &tag, &digest(&op["blob"], &sha256)) {
                        Ok(()) => assert_eq!(text(expect), "ok", "{context}"),
                        Err(ImageError::NotFound { .. }) => {
                            assert_eq!(text(expect), "missing", "{context}")
                        }
                        Err(ImageError::Unsupported { .. }) => {
                            assert_eq!(text(expect), "not-manifest", "{context}")
                        }
                        Err(other) => panic!("{context}: {other}"),
                    }
                }
                "resolve" => {
                    let reference = Reference::Tag(text(&op["name"]).parse().unwrap());
                    let result = store.resolve(&repository, &reference);
                    match (result, expect) {
                        (Ok(Some((info, read))), Value::Object(found)) => {
                            let label = text(&found["blob"]);
                            assert_eq!(info.digest, named(expect), "{context}");
                            assert_eq!(&read[..], label.as_bytes(), "{context}");
                        }
                        (Ok(None), _) => assert_eq!(text(expect), "missing", "{context}"),
                        (Err(ImageError::Cid { .. }), _) => {
                            assert_eq!(text(expect), "corrupt", "{context}")
                        }
                        (other, _) => panic!("{context}: {other:?}"),
                    }
                }
                "reverse" => {
                    let cid = Blake3::of(text(&op["blob"]).as_bytes());
                    let found = store.digest_of(&cid).unwrap();
                    let expected = (!expect.is_null()).then(|| named(expect));
                    assert_eq!(found, expected, "{context}");
                }
                other => panic!("op {other}"),
            }
        }
        // Reopening by root gives the same answers.
        let reopened = Rosetta::open(cas.clone(), store.root());
        for (digest, _) in labels {
            assert_eq!(
                reopened.info(&digest).unwrap(),
                store.info(&digest).unwrap(),
                "{name}"
            );
        }
    }
}

/// The reverse entry keeps the first digest the bytes were stored under,
/// across SHA-256 and SHA-512 digests of the same bytes.
#[test]
fn rosetta_reverse_keeps_the_first_digest_across_algorithms() {
    let mut store = Rosetta::empty(cas()).unwrap();
    let bytes = Bytes::from_static(b"layer bytes");
    let sha256 = Digest::sha256(&bytes);
    let sha512 = Digest::of(Algorithm::Sha512, &bytes);
    let first = store
        .put(&sha256, media_type::OCI_LAYER, bytes.clone())
        .unwrap();
    let second = store
        .put(&sha512, media_type::OCI_LAYER, bytes.clone())
        .unwrap();
    assert_eq!(first.cid, second.cid);
    assert_eq!(store.digest_of(&first.cid).unwrap(), Some(sha256.clone()));
    store
        .put(&sha256, media_type::OCI_LAYER, bytes.clone())
        .unwrap();
    assert_eq!(store.digest_of(&first.cid).unwrap(), Some(sha256.clone()));
    for digest in [&sha256, &sha512] {
        assert_eq!(store.get(digest).unwrap(), Some(bytes.clone()));
    }

    let mut other = Rosetta::empty(cas()).unwrap();
    other
        .put(&sha512, media_type::OCI_LAYER, bytes.clone())
        .unwrap();
    other.put(&sha256, media_type::OCI_LAYER, bytes).unwrap();
    assert_eq!(other.digest_of(&first.cid).unwrap(), Some(sha512));
}
