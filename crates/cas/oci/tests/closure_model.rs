use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Closure, ImageError, Limits, Source, import_artifact, import_from};
use covalence_lib_error::BoxError;
use covalence_lib_serde::Deserialize;
use covalence_oci_spec::{Descriptor, Digest, Platform, media_type};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Vector {
    name: String,
    mode: String,
    missing: Vec<usize>,
    corrupt: Option<usize>,
    alias: usize,
    arch: usize,
    subject: usize,
    result: Value,
}

#[derive(Default)]
struct Fixture(BTreeMap<usize, (Descriptor, Vec<u8>)>);

impl Fixture {
    fn add(&mut self, id: usize, media_type: &str, bytes: Vec<u8>) -> Descriptor {
        let desc = Descriptor {
            media_type: media_type.into(),
            digest: Digest::sha256(&bytes),
            size: bytes.len() as u64,
            urls: Vec::new(),
            annotations: Default::default(),
            platform: None,
            extra: Default::default(),
        };
        assert!(self.0.insert(id, (desc.clone(), bytes)).is_none());
        desc
    }

    fn document(&mut self, id: usize, media: &str, body: Value) -> Descriptor {
        self.add(id, media, serde_json::to_vec(&body).unwrap())
    }

    fn descriptor(&self, id: usize) -> &Descriptor {
        &self.0[&id].0
    }

    fn identity(&self, desc: &Descriptor) -> usize {
        self.0
            .iter()
            .find(|(_, (entry, _))| desc.digest == entry.digest)
            .map(|(id, _)| *id)
            .expect("fixture descriptor")
    }

    fn identities<'a>(&self, descriptors: impl Iterator<Item = &'a Descriptor>) -> Vec<usize> {
        let mut ids: Vec<_> = descriptors.map(|desc| self.identity(desc)).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

fn platform(arch: &str, variant: Option<&str>) -> Platform {
    Platform {
        os: "linux".into(),
        architecture: arch.into(),
        variant: variant.map(str::to_owned),
        os_version: None,
        os_features: Vec::new(),
        extra: Default::default(),
    }
}

fn fixture(alias: usize) -> Fixture {
    let mut graph = Fixture::default();
    let layer = graph.add(6, media_type::OCI_LAYER, vec![0; 1024]);
    let config = graph.document(
        4,
        media_type::OCI_CONFIG,
        json!({
            "os": "linux", "architecture": "amd64",
            "rootfs": {"type":"layers","diff_ids":[layer.digest]},
        }),
    );
    let config_arm = graph.document(
        5,
        media_type::OCI_CONFIG,
        json!({
            "os": "linux", "architecture": "arm64", "variant": "v8",
            "rootfs": {"type":"layers","diff_ids":[layer.digest]},
        }),
    );
    let mut selected = graph.document(
        2,
        media_type::OCI_MANIFEST,
        json!({"schemaVersion":2,"config":config,"layers":[layer]}),
    );
    selected.platform = Some(platform("amd64", None));
    let mut other = graph.document(
        3,
        media_type::OCI_MANIFEST,
        json!({"schemaVersion":2,"config":config_arm,"layers":[layer]}),
    );
    other.platform = Some(platform("arm64", Some("v8")));
    let mut nested = vec![other, selected.clone()];
    if alias == 1 {
        let mut alias = selected.clone();
        alias
            .annotations
            .insert("example.alias".into(), "true".into());
        nested.push(alias);
    } else if alias == 2 {
        let mut distinct = graph.document(11, media_type::OCI_MANIFEST, json!({
            "schemaVersion":2,"config":config,"layers":[layer],"annotations":{"example.other":"true"},
        }));
        distinct.platform = selected.platform.clone();
        nested.push(distinct);
    }
    let nested = graph.document(
        1,
        media_type::OCI_INDEX,
        json!({"schemaVersion":2,"manifests":nested}),
    );
    let empty = graph.add(8, "application/vnd.oci.empty.v1+json", b"{}".to_vec());
    let payload = graph.add(
        9,
        "application/vnd.in-toto+json",
        b"verified payload".to_vec(),
    );
    let mut artifact = graph.document(
        7,
        media_type::OCI_MANIFEST,
        json!({
            "schemaVersion":2,"config":empty,"layers":[payload],"subject":selected,
            "artifactType":"application/vnd.in-toto+json",
        }),
    );
    artifact.annotations.insert(
        covalence_oci_spec::REFERENCE_TYPE.into(),
        covalence_oci_spec::ATTESTATION_MANIFEST.into(),
    );
    let mut extra = graph.document(
        10,
        media_type::OCI_INDEX,
        json!({"schemaVersion":2,"manifests":[]}),
    );
    extra.platform = Some(platform("arm64", Some("v8")));
    graph.document(
        0,
        media_type::OCI_INDEX,
        json!({"schemaVersion":2,"manifests":[nested,artifact,extra]}),
    );
    graph
}

struct Observations<'a> {
    graph: &'a Fixture,
    missing: &'a [usize],
    corrupt: Option<usize>,
    requested: Vec<usize>,
}

impl Source for Observations<'_> {
    fn open(&mut self, desc: &Descriptor) -> Result<Box<dyn Read + '_>, ImageError> {
        let id = self.graph.identity(desc);
        self.requested.push(id);
        if self.missing.contains(&id) {
            return Err(ImageError::NotFound {
                digest: desc.digest.clone(),
            });
        }
        if self.corrupt == Some(id) {
            return Ok(Box::new(Cursor::new(vec![b'!'; self.graph.0[&id].1.len()])));
        }
        Ok(Box::new(Cursor::new(&self.graph.0[&id].1)))
    }
}

#[test]
fn lean_closure_vectors_replay_in_the_importer() -> Result<(), BoxError> {
    let vectors: Vec<Vector> = serde_json::from_str(include_str!(
        "../../../../formal/models/OciClosure/vectors/oci-closure.json"
    ))?;
    for vector in vectors {
        let graph = fixture(vector.alias);
        let mut source = Observations {
            graph: &graph,
            missing: &vector.missing,
            corrupt: vector.corrupt,
            requested: Vec::new(),
        };
        let cas = Arc::new(MemoryCas::default());
        let result = if vector.mode == "artifact" {
            import_artifact(
                cas,
                graph.descriptor(7),
                &graph.descriptor(vector.subject).digest,
                &mut source,
                Limits::default(),
            )
            .map(|artifact| {
                json!({"selected":null,"checked":graph.identities(artifact.verified_descriptors()),
                        "referenced":graph.identities(artifact.referenced_descriptors()),
                        "whole":artifact.has_complete_closure()})
            })
        } else {
            let mode = match vector.mode.as_str() {
                "selected" => Closure::Selected,
                "all" => Closure::AllPlatforms,
                _ => panic!("{}", vector.name),
            };
            let select = if vector.arch == 1 {
                "linux/amd64"
            } else {
                "linux/arm64"
            }
            .parse()?;
            import_from(cas.clone(), graph.descriptor(0), &select, mode, &mut source, Limits::default())
                .map(|image| {
                    let reopened = covalence_cas_oci::Image::open(cas, image.record(), Limits::default())
                        .expect("model closure reopens");
                    assert_eq!(reopened.rootfs().root(), image.rootfs().root(), "{}", vector.name);
                    assert_eq!(reopened.has_complete_closure(), image.has_complete_closure(), "{}", vector.name);
                    json!({"selected":graph.identity(image.manifest()),"checked":graph.identities(image.verified_descriptors()),
                        "referenced":graph.identities(image.referenced_descriptors()),"whole":image.has_complete_closure()})
                })
        };
        let actual = result.unwrap_or_else(|failure| {
            let reason = match failure {
                ImageError::NotFound { .. } => "missing",
                ImageError::Spec {
                    source: covalence_oci_spec::Error::Mismatch,
                } => "digest",
                ImageError::Invalid {
                    reason: "referrer subject digest differs",
                } => "subject",
                ImageError::AmbiguousPlatform => "ambiguous",
                other => panic!("{}: {other}", vector.name),
            };
            json!({"failure":reason})
        });
        assert_eq!(actual, vector.result, "{}", vector.name);
        if let Some(expected) = vector.result["checked"].as_array() {
            let mut fetched: Vec<_> = source
                .requested
                .into_iter()
                .filter(|id| !vector.missing.contains(id))
                .collect();
            fetched.sort_unstable();
            fetched.dedup();
            assert_eq!(&json!(fetched), &json!(expected), "{}", vector.name);
        }
    }
    Ok(())
}
