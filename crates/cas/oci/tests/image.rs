use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    sync::{Arc, Mutex},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Image, ImageError, Limits, import, import_with_referrers};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_cas_vfs::Path;
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_oci_spec::{Algorithm, Descriptor, Digest, Platform, media_type};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value as Json, json};

#[derive(Default)]
struct Fixture(BTreeMap<Digest, Bytes>);

impl Fixture {
    fn blob(&mut self, media_type: &str, bytes: Bytes, algorithm: Algorithm) -> Descriptor {
        let descriptor = Descriptor {
            digest: Digest::of(algorithm, &bytes),
            size: bytes.len() as u64,
            media_type: media_type.into(),
            urls: Vec::new(),
            annotations: BTreeMap::new(),
            platform: None,
            extra: BTreeMap::new(),
        };
        self.0.insert(descriptor.digest.clone(), bytes);
        descriptor
    }

    fn json(&mut self, media_type: &str, body: Json) -> Descriptor {
        let mut bytes = serde_json::to_vec_pretty(&body).unwrap();
        bytes.extend_from_slice(b"\n \n");
        self.blob(media_type, bytes.into(), Algorithm::Sha256)
    }

    fn manifest(
        &mut self,
        platform: &Platform,
        command: &str,
        layers: &[Descriptor],
        diff_ids: &[Digest],
    ) -> Descriptor {
        let config = self.json(
            media_type::OCI_CONFIG,
            json!({"architecture": platform.architecture, "os": platform.os,
                   "variant": platform.variant, "config": {"Entrypoint": [command]},
                   "rootfs": {"type": "layers", "diff_ids": diff_ids}}),
        );
        let mut manifest = self.json(
            media_type::OCI_MANIFEST,
            json!({"schemaVersion": 2, "mediaType": media_type::OCI_MANIFEST,
                   "config": config, "layers": layers}),
        );
        manifest.platform = Some(platform.clone());
        manifest
    }

    fn index(&mut self, entries: &[Descriptor]) -> Descriptor {
        self.json(
            media_type::OCI_INDEX,
            json!({"schemaVersion": 2, "mediaType": media_type::OCI_INDEX,
                   "manifests": entries, "annotations": {"example.test/custom": "preserved"}}),
        )
    }

    fn layer(&mut self, file: &[u8]) -> (Descriptor, Digest) {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(file.len() as u64);
        tar.append_data(&mut header, "file", file).unwrap();
        let tar = tar.into_inner().unwrap();
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&tar).unwrap();
        let compressed = gzip.finish().unwrap();
        (
            self.blob(
                media_type::OCI_LAYER_GZIP,
                compressed.into(),
                Algorithm::Sha512,
            ),
            Digest::sha256(&tar),
        )
    }

    fn fetch(&self, descriptor: &Descriptor) -> Result<Bytes, ImageError> {
        self.0
            .get(&descriptor.digest)
            .cloned()
            .ok_or_else(|| ImageError::Transfer {
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    descriptor.digest.to_string(),
                )
                .into(),
            })
    }
}

fn platform(architecture: &str, variant: Option<&str>) -> Platform {
    serde_json::from_value(json!({"os": "linux", "architecture": architecture, "variant": variant}))
        .unwrap()
}

#[test]
fn exact_export_reopens_the_full_index_and_keeps_launch_identity() {
    let mut fixture = Fixture::default();
    let selected = platform("arm64", Some("v8"));
    let (base, base_diff) = fixture.layer(b"base");
    let (top, top_diff) = fixture.layer(b"top");
    let layers = [base, top];
    let diff_ids = [base_diff, top_diff];
    let desired = fixture.manifest(&selected, "/first", &layers, &diff_ids);
    let other = fixture.manifest(&platform("amd64", None), "/other", &layers, &diff_ids);
    let mut alias = other.clone();
    alias
        .annotations
        .insert("example.test/alias".into(), "retained".into());
    let index = fixture.index(&[other.clone(), desired.clone(), alias]);
    let expected = fixture.0.clone();
    let cas = MemoryCas::default().into_dyn();
    let mut fetched = BTreeSet::new();
    let imported = import(
        cas.clone(),
        &index,
        &selected,
        |descriptor| {
            assert!(fetched.insert(descriptor.digest.clone()));
            fixture.fetch(descriptor)
        },
        Limits::default(),
    )
    .unwrap();
    assert_eq!(imported.manifest(), &desired);
    assert_eq!(imported.platform(), &selected);
    assert_eq!(fetched.len(), expected.len());
    assert_eq!(
        imported
            .rootfs()
            .tree()
            .read(&Path::parse("file").unwrap())
            .unwrap(),
        "top"
    );
    assert_eq!(
        imported.native_cid(&layers[0].digest),
        Some(Blake3::of(&expected[&layers[0].digest]).into())
    );

    let opened = Image::open(cas.clone(), imported.record(), Limits::default()).unwrap();
    assert_eq!(opened.index(), &index);
    assert_eq!(opened.manifest(), &desired);
    assert_eq!(opened.rootfs().root(), imported.rootfs().root());
    let mut exported = BTreeMap::new();
    opened
        .export(|descriptor, bytes| {
            if exported.is_empty() {
                assert_eq!(descriptor, &index);
            }
            assert!(exported.insert(descriptor.digest.clone(), bytes).is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(exported, expected);

    let changed = fixture.manifest(&selected, "/different", &layers, &diff_ids);
    let changed_index = fixture.index(std::slice::from_ref(&changed));
    let changed = import(
        cas,
        &changed_index,
        &selected,
        |descriptor| fixture.fetch(descriptor),
        Limits::default(),
    )
    .unwrap();
    assert_ne!(changed.manifest().digest, desired.digest);
    assert_ne!(changed.record(), imported.record());
    assert_eq!(changed.rootfs().root(), imported.rootfs().root());
}

#[test]
fn platform_selection_is_explicit_and_config_agrees() {
    let mut fixture = Fixture::default();
    let selected = platform("arm64", Some("v8"));
    let manifest = fixture.manifest(&selected, "/tool", &[], &[]);
    let mut windows = platform("amd64", None);
    windows.os = "windows".into();
    let windows_manifest = fixture.manifest(&windows, "/windows", &[], &[]);
    let index = fixture.index(&[manifest.clone(), windows_manifest]);
    let ambiguous = fixture.index(&[manifest.clone(), manifest.clone()]);
    let mut false_platform = manifest;
    false_platform.platform = Some(platform("amd64", None));
    let mislabeled = fixture.index(&[false_platform]);
    let load = |index: &Descriptor, platform: &Platform| {
        import(
            MemoryCas::default().into_dyn(),
            index,
            platform,
            |descriptor| fixture.fetch(descriptor),
            Limits::default(),
        )
    };
    assert!(matches!(
        load(&index, &platform("arm64", None)),
        Err(ImageError::PlatformNotFound)
    ));
    assert!(matches!(
        load(&index, &windows),
        Err(ImageError::Unsupported { .. })
    ));
    load(&index, &selected).unwrap();
    assert!(matches!(
        load(&ambiguous, &selected),
        Err(ImageError::AmbiguousPlatform)
    ));
    assert!(matches!(
        load(&mislabeled, &platform("amd64", None)),
        Err(ImageError::Invalid { .. })
    ));
}

#[test]
fn refuses_unselected_bad_diffids_and_unsupported_graphs() {
    let mut fixture = Fixture::default();
    let selected = platform("amd64", None);
    let desired = fixture.manifest(&selected, "/tool", &[], &[]);
    let other = platform("arm64", Some("v8"));
    let (layer, diff_id) = fixture.layer(b"payload");
    let bad_diff = fixture.manifest(
        &other,
        "/tool",
        std::slice::from_ref(&layer),
        &[Digest::sha256(b"wrong")],
    );
    let bad_count = fixture.manifest(&other, "/tool", std::slice::from_ref(&layer), &[]);
    let valid = fixture.manifest(&other, "/tool", &[layer], &[diff_id]);
    let bad_diff_index = fixture.index(&[desired.clone(), bad_diff]);
    let bad_count_index = fixture.index(&[desired.clone(), bad_count]);
    let nested_index = fixture.index(&[desired.clone(), bad_diff_index.clone()]);
    let valid_index = fixture.index(&[desired, valid]);
    let load = |index, limits| {
        import(
            MemoryCas::default().into_dyn(),
            index,
            &selected,
            |descriptor| fixture.fetch(descriptor),
            limits,
        )
    };
    assert!(matches!(
        load(&bad_diff_index, Limits::default()),
        Err(ImageError::Projection {
            source: covalence_cas_oci::Error::DiffId
        })
    ));
    assert!(matches!(
        load(&bad_count_index, Limits::default()),
        Err(ImageError::Invalid { .. })
    ));
    assert!(matches!(
        load(&nested_index, Limits::default()),
        Err(ImageError::Unsupported { .. })
    ));
    assert!(matches!(
        load(
            &valid_index,
            Limits {
                max_uncompressed_layer_bytes: 1024,
                ..Limits::default()
            }
        ),
        Err(ImageError::Projection {
            source: covalence_cas_oci::Error::LayerSize { .. }
        })
    ));
}

#[test]
fn checks_descriptor_bytes_and_budget_before_admitting() {
    let mut fixture = Fixture::default();
    let selected = platform("amd64", None);
    let manifest = fixture.manifest(&selected, "/tool", &[], &[]);
    let index = fixture.index(&[manifest]);
    let cas = Arc::new(MemoryCas::default());
    let mut bad_size = index.clone();
    bad_size.size += 1;
    assert!(matches!(
        import(
            cas.clone(),
            &bad_size,
            &selected,
            |_| fixture.fetch(&index),
            Limits::default()
        ),
        Err(ImageError::Size { .. })
    ));
    assert!(matches!(
        import(
            cas.clone(),
            &index,
            &selected,
            |_| Ok(vec![0; index.size as usize].into()),
            Limits::default()
        ),
        Err(ImageError::Spec { .. })
    ));
    assert!(matches!(
        import(
            cas.clone(),
            &index,
            &selected,
            |_| panic!("over-budget fetch"),
            Limits {
                max_total_bytes: index.size - 1,
                ..Limits::default()
            }
        ),
        Err(ImageError::Limit { .. })
    ));
    assert!(cas.is_empty());
}

#[test]
fn referrers_are_explicit_opaque_blobs_bound_to_an_existing_subject() {
    let mut fixture = Fixture::default();
    let selected = platform("amd64", None);
    let manifest = fixture.manifest(&selected, "/tool", &[], &[]);
    let index = fixture.index(std::slice::from_ref(&manifest));
    let mut empty = fixture.blob(
        "application/vnd.oci.empty.v1+json",
        Bytes::from_static(b"{}"),
        Algorithm::Sha256,
    );
    empty.extra.insert("data".into(), json!("e30="));
    let artifact = fixture.blob(
        "application/example",
        Bytes::from_static(b"opaque bytes"),
        Algorithm::Sha256,
    );
    let mut make_referrer = |subject: &Descriptor, config: &Descriptor| {
        fixture.json(
            media_type::OCI_MANIFEST,
            json!({"schemaVersion": 2, "subject": subject, "config": config,
               "artifactType": "application/example", "layers": [artifact]}),
        )
    };
    let referrer = make_referrer(&manifest, &empty);
    let mut false_subject = manifest;
    false_subject.size += 1;
    let unbound = make_referrer(&false_subject, &empty);
    empty
        .extra
        .insert("data".into(), json!(STANDARD.encode(b"[]")));
    let bad_inline = make_referrer(&index, &empty);
    let cas = MemoryCas::default().into_dyn();
    let without = import(
        cas.clone(),
        &index,
        &selected,
        |descriptor| fixture.fetch(descriptor),
        Limits::default(),
    )
    .unwrap();
    assert!(without.native_cid(&referrer.digest).is_none());
    let load = |referrer| {
        import_with_referrers(
            cas.clone(),
            &index,
            &selected,
            &[referrer],
            |descriptor| fixture.fetch(descriptor),
            Limits::default(),
        )
    };
    assert!(matches!(load(unbound), Err(ImageError::Invalid { .. })));
    assert!(matches!(load(bad_inline), Err(ImageError::Invalid { .. })));
    let with = load(referrer.clone()).unwrap();
    assert_ne!(with.record(), without.record());
    assert_eq!(with.rootfs().root(), without.rootfs().root());
    let restored = Image::open(cas, with.record(), Limits::default()).unwrap();
    assert_eq!(restored.referrers(), &[referrer]);
    let mut emitted = BTreeSet::new();
    restored
        .export(|descriptor, bytes| {
            assert_eq!(bytes, fixture.fetch(descriptor)?);
            emitted.insert(descriptor.digest.clone());
            Ok(())
        })
        .unwrap();
    assert!(emitted.contains(&artifact.digest));
    assert!(emitted.contains(&empty.digest));
}

#[test]
fn reopen_rejects_forged_native_mapping_and_rootfs_binding() {
    let mut fixture = Fixture::default();
    let selected = platform("amd64", None);
    let manifest = fixture.manifest(&selected, "/tool", &[], &[]);
    let index = fixture.index(std::slice::from_ref(&manifest));
    let cas = MemoryCas::default().into_dyn();
    let imported = import(
        cas.clone(),
        &index,
        &selected,
        |descriptor| fixture.fetch(descriptor),
        Limits::default(),
    )
    .unwrap();
    let bytes = cas.get(&imported.record().into()).unwrap().unwrap();
    let Value::Map(record) = Value::decode(&bytes).unwrap() else {
        panic!("image record")
    };
    let put_record = |record| {
        cas.put(Value::Map(record).encode().unwrap().into())
            .unwrap()
            .cast::<Bdasl>()
            .unwrap()
            .with_codec(Codec::Drisl)
    };
    let mut wrong_link = record.clone();
    let Some(Value::Map(blobs)) = wrong_link.get_mut("blobs") else {
        panic!("blob map")
    };
    let different_bytes = vec![0; manifest.size as usize];
    let substitute = cas
        .put(different_bytes.into())
        .unwrap()
        .cast::<Bdasl>()
        .unwrap();
    blobs.insert(manifest.digest.to_string(), Value::Link(substitute));
    assert!(matches!(
        Image::open(cas.clone(), put_record(wrong_link), Limits::default()),
        Err(ImageError::Spec { .. })
    ));
    let mut wrong_root = record;
    wrong_root.insert("rootfs".into(), Value::Link(imported.record()));
    assert!(matches!(
        Image::open(cas.clone(), put_record(wrong_root), Limits::default()),
        Err(ImageError::Record)
    ));
}

#[derive(Default)]
struct FaultCas {
    inner: MemoryCas,
    corrupt: Mutex<Option<(Cid, Bytes)>>,
}

impl Get for FaultCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        if let Some((corrupted, bytes)) = self.corrupt.lock().unwrap().as_ref()
            && key == corrupted
        {
            return Ok(Some(bytes.clone()));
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
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for FaultCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for FaultCas {}

#[test]
fn export_never_emits_corrupted_store_bytes() {
    let mut fixture = Fixture::default();
    let selected = platform("amd64", None);
    let manifest = fixture.manifest(&selected, "/tool", &[], &[]);
    let index = fixture.index(&[manifest]);
    let cas = Arc::new(FaultCas::default());
    let imported = import(
        cas.clone(),
        &index,
        &selected,
        |descriptor| fixture.fetch(descriptor),
        Limits::default(),
    )
    .unwrap();
    *cas.corrupt.lock().unwrap() = Some((
        imported.native_cid(&index.digest).unwrap().into(),
        vec![0; index.size as usize].into(),
    ));
    assert!(matches!(
        imported.export(|_, _| panic!("corrupted index escaped")),
        Err(ImageError::Cid { .. })
    ));
}
