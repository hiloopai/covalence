//! Single-platform import from OCI indexes, Docker manifest lists and single
//! manifests, and hardlinks in layers.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io::Write,
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Error, Image, ImageError, Limits, Projection, import_platform};
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Entry, Path};
use covalence_lib_data::Bytes;
use covalence_oci_spec::{Descriptor, Digest, Platform, PlatformSelector, media_type};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value as Json, json};

#[derive(Default)]
struct Fixture {
    blobs: BTreeMap<Digest, Bytes>,
}

impl Fixture {
    fn blob(&mut self, media_type: &str, bytes: Vec<u8>) -> Descriptor {
        let descriptor = Descriptor {
            digest: Digest::sha256(&bytes),
            size: bytes.len() as u64,
            media_type: media_type.into(),
            urls: Vec::new(),
            annotations: BTreeMap::new(),
            platform: None,
            extra: BTreeMap::new(),
        };
        self.blobs.insert(descriptor.digest.clone(), bytes.into());
        descriptor
    }

    /// A descriptor whose bytes the fixture does not have: fetching it fails.
    fn absent(&self, media_type: &str, label: &str, size: u64) -> Descriptor {
        Descriptor {
            digest: Digest::sha256(label.as_bytes()),
            size,
            media_type: media_type.into(),
            urls: Vec::new(),
            annotations: BTreeMap::new(),
            platform: None,
            extra: BTreeMap::new(),
        }
    }

    fn json(&mut self, media_type: &str, body: Json) -> Descriptor {
        self.blob(media_type, serde_json::to_vec_pretty(&body).unwrap())
    }

    fn image(
        &mut self,
        docker: bool,
        platform: &Json,
        layers: &[(Descriptor, Digest)],
    ) -> Descriptor {
        let (manifest_type, config_type) = if docker {
            (media_type::DOCKER_MANIFEST, media_type::DOCKER_CONFIG)
        } else {
            (media_type::OCI_MANIFEST, media_type::OCI_CONFIG)
        };
        let mut config = platform.clone();
        config["rootfs"] = json!({"type": "layers",
            "diff_ids": layers.iter().map(|(_, diff)| diff).collect::<Vec<_>>()});
        config["config"] = json!({"Cmd": ["/bin/sh"]});
        let config = self.json(config_type, config);
        let layers: Vec<_> = layers.iter().map(|(layer, _)| layer).collect();
        self.json(
            manifest_type,
            json!({"schemaVersion": 2, "mediaType": manifest_type, "config": config,
                   "layers": layers}),
        )
    }

    fn fetch(&self, descriptor: &Descriptor) -> Result<Bytes, ImageError> {
        self.blobs
            .get(&descriptor.digest)
            .cloned()
            .ok_or_else(|| ImageError::Transfer {
                source: format!("not fetchable: {}", descriptor.digest).into(),
            })
    }
}

fn platform(text: &str) -> Json {
    let selector: PlatformSelector = text.parse().unwrap();
    let mut json = json!({"os": selector.os, "architecture": selector.architecture});
    if let Some(variant) = selector.variant {
        json["variant"] = variant.into();
    }
    json
}

fn entry(mut descriptor: Descriptor, platform: &Json) -> Descriptor {
    descriptor.platform = Some(serde_json::from_value(platform.clone()).unwrap());
    descriptor
}

fn tar(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    build(&mut tar);
    tar.into_inner().unwrap()
}

fn header(kind: tar::EntryType, size: usize) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(size as u64);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(1_700_000_000);
    header
}

fn file(tar: &mut tar::Builder<Vec<u8>>, path: &str, bytes: &[u8]) {
    tar.append_data(
        &mut header(tar::EntryType::Regular, bytes.len()),
        path,
        bytes,
    )
    .unwrap();
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(bytes).unwrap();
    gzip.finish().unwrap()
}

fn layer(fixture: &mut Fixture, media: &str, path: &str, bytes: &[u8]) -> (Descriptor, Digest) {
    let plain = tar(|tar| file(tar, path, bytes));
    let diff_id = Digest::sha256(&plain);
    let compressed = match media {
        media_type::OCI_LAYER_ZSTD => zstd::stream::encode_all(plain.as_slice(), 0).unwrap(),
        media_type::OCI_LAYER => plain,
        _ => gzip(&plain),
    };
    (fixture.blob(media, compressed), diff_id)
}

fn cas() -> Arc<dyn Cas> {
    MemoryCas::default().into_dyn()
}

fn read(image: &Image, path: &str) -> Bytes {
    image
        .rootfs()
        .tree()
        .read(&Path::parse(path).unwrap())
        .unwrap()
}

/// A Docker Hub style manifest list: Windows entries with foreign layers,
/// attestation manifests, and the selected Linux image. Only the selected
/// path is fetched.
#[test]
fn docker_manifest_list_fetches_only_the_selected_platform() {
    let mut fixture = Fixture::default();
    let amd64 = platform("linux/amd64");
    let base = layer(&mut fixture, media_type::DOCKER_LAYER, "etc/os", b"debian");
    let app = layer(&mut fixture, media_type::OCI_LAYER_ZSTD, "app", b"amd64");
    let selected = fixture.image(true, &amd64, &[base, app]);
    let windows = json!({"os": "windows", "architecture": "amd64",
        "os.version": "10.0.20348.2340"});
    let windows_entry = fixture.absent(media_type::DOCKER_MANIFEST, "windows", 4000);
    let arm_entry = fixture.absent(media_type::DOCKER_MANIFEST, "arm64", 1 << 40);
    let mut attestation = fixture.absent(media_type::OCI_MANIFEST, "attestation", 800);
    attestation.annotations.insert(
        "vnd.docker.reference.type".into(),
        "attestation-manifest".into(),
    );
    let list = fixture.json(
        media_type::DOCKER_MANIFEST_LIST,
        json!({"schemaVersion": 2, "mediaType": media_type::DOCKER_MANIFEST_LIST,
        "manifests": [
            entry(windows_entry, &windows),
            entry(arm_entry, &platform("linux/arm64/v8")),
            entry(selected.clone(), &amd64),
            entry(attestation, &json!({"os": "unknown", "architecture": "unknown"})),
        ]}),
    );
    let store = cas();
    let fetched = RefCell::new(BTreeSet::new());
    let limits = Limits {
        max_blob_bytes: 1 << 20,
        ..Limits::default()
    };
    let image = import_platform(
        store.clone(),
        &list,
        &"linux/amd64".parse().unwrap(),
        |descriptor| {
            fetched.borrow_mut().insert(descriptor.digest.clone());
            fixture.fetch(descriptor)
        },
        limits,
    )
    .unwrap();
    assert_eq!(fetched.borrow().len(), fixture.blobs.len());
    assert_eq!(image.manifest().digest, selected.digest);
    assert_eq!(image.platform().architecture, "amd64");
    assert_eq!(read(&image, "etc/os"), "debian");
    assert_eq!(read(&image, "app"), "amd64");

    let reopened = Image::open(store, image.record(), limits).unwrap();
    assert_eq!(reopened.rootfs().root(), image.rootfs().root());
    assert_eq!(reopened.index(), &list);
    let mut exported = BTreeMap::new();
    reopened
        .export(|descriptor, bytes| {
            exported.insert(descriptor.digest.clone(), bytes);
            Ok(())
        })
        .unwrap();
    assert_eq!(exported, fixture.blobs);
}

#[test]
fn oci_index_selects_variants_and_reports_selection_failures() {
    let mut fixture = Fixture::default();
    let arm = platform("linux/arm64/v8");
    let arm_layer = layer(&mut fixture, media_type::OCI_LAYER_GZIP, "arch", b"arm64");
    let arm_image = fixture.image(false, &arm, &[arm_layer]);
    let amd = platform("linux/amd64");
    let amd_layer = layer(&mut fixture, media_type::OCI_LAYER, "arch", b"amd64");
    let amd_image = fixture.image(false, &amd, &[amd_layer]);
    let other = fixture.image(false, &amd, &[]);
    let index = |fixture: &mut Fixture, entries: Vec<Descriptor>| {
        fixture.json(
            media_type::OCI_INDEX,
            json!({"schemaVersion": 2, "mediaType": media_type::OCI_INDEX, "manifests": entries}),
        )
    };
    let both = index(
        &mut fixture,
        vec![entry(amd_image.clone(), &amd), entry(arm_image, &arm)],
    );
    let ambiguous = index(
        &mut fixture,
        vec![entry(amd_image.clone(), &amd), entry(other, &amd)],
    );
    let load = |root: &Descriptor, selector: &str| {
        import_platform(
            cas(),
            root,
            &selector.parse().unwrap(),
            |descriptor| fixture.fetch(descriptor),
            Limits::default(),
        )
    };
    assert_eq!(
        read(&load(&both, "linux/arm64/v8").unwrap(), "arch"),
        "arm64"
    );
    assert_eq!(read(&load(&both, "linux/amd64").unwrap(), "arch"), "amd64");
    assert!(matches!(
        load(&both, "linux/arm64"),
        Err(ImageError::PlatformNotFound)
    ));
    assert!(matches!(
        load(&ambiguous, "linux/amd64"),
        Err(ImageError::AmbiguousPlatform)
    ));
    assert!(matches!(
        load(&both, "windows/amd64"),
        Err(ImageError::Unsupported { .. })
    ));
    // A single manifest is its own selection; its config must agree.
    let single = load(&amd_image, "linux/amd64").unwrap();
    assert_eq!(single.manifest(), &amd_image);
    assert_eq!(single.platform().os, "linux");
    assert!(matches!(
        load(&amd_image, "linux/arm64/v8"),
        Err(ImageError::Invalid { .. })
    ));
}

#[test]
fn foreign_layers_and_oversized_selected_manifests_are_refused() {
    let mut fixture = Fixture::default();
    let amd = platform("linux/amd64");
    let foreign = fixture.blob(media_type::DOCKER_FOREIGN_LAYER, gzip(&tar(|_| {})));
    let diff_id = Digest::sha256(&tar(|_| {}));
    let image = fixture.image(true, &amd, &[(foreign, diff_id)]);
    let list = fixture.json(
        media_type::DOCKER_MANIFEST_LIST,
        json!({"schemaVersion": 2, "mediaType": media_type::DOCKER_MANIFEST_LIST,
               "manifests": [entry(image.clone(), &amd)]}),
    );
    let load = |root: &Descriptor, limits| {
        import_platform(
            cas(),
            root,
            &"linux/amd64".parse().unwrap(),
            |descriptor| fixture.fetch(descriptor),
            limits,
        )
    };
    assert!(matches!(
        load(&image, Limits::default()),
        Err(ImageError::Unsupported { .. })
    ));
    let limits = Limits {
        max_blob_bytes: image.size - 1,
        ..Limits::default()
    };
    assert!(matches!(load(&list, limits), Err(ImageError::Limit { .. })));
}

fn project(layers: &[Vec<u8>]) -> Result<covalence_cas_oci::Rootfs, Error> {
    let mut projection = Projection::new(cas());
    for layer in layers {
        projection.apply(
            media_type::OCI_LAYER,
            layer,
            &Digest::sha256(layer),
            1 << 20,
        )?;
    }
    projection.finish()
}

fn link(tar: &mut tar::Builder<Vec<u8>>, kind: tar::EntryType, path: &str, target: &str) {
    let mut header = header(kind, 0);
    header.set_mode(0o644);
    tar.append_link(&mut header, path, target).unwrap();
}

#[test]
fn hardlinks_resolve_inside_the_image() {
    let base = tar(|tar| {
        file(tar, "usr/bin/perl5.36", b"perl");
        let mut symlink = header(tar::EntryType::Symlink, 0);
        tar.append_link(&mut symlink, "usr/bin/sh", "dash").unwrap();
    });
    // Absolute and `./` link names name the image root; a link to a lower
    // layer's file shares its inode; a link to a symlink copies the symlink.
    let upper = tar(|tar| {
        link(
            tar,
            tar::EntryType::Link,
            "usr/bin/perl",
            "/usr/bin/perl5.36",
        );
        link(
            tar,
            tar::EntryType::Link,
            "usr/local/perl",
            "./usr/bin/perl5.36",
        );
        link(tar, tar::EntryType::Link, "bin/sh", "usr/bin/sh");
    });
    let rootfs = project(&[base, upper]).unwrap();
    let tree = rootfs.tree();
    for name in ["usr/bin/perl", "usr/local/perl"] {
        let path = Path::parse(name).unwrap();
        assert_eq!(tree.read(&path).unwrap(), "perl");
        let attrs = rootfs.metadata(&path).unwrap().unwrap();
        assert_eq!(attrs.hardlink, Some(Path::parse("usr/bin/perl").unwrap()));
        assert_eq!(attrs.mode, 0o644);
    }
    let original = rootfs
        .metadata(&Path::parse("usr/bin/perl5.36").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(original.mode, 0o644, "hardlinks share one inode's metadata");
    assert!(matches!(
        tree.lookup(&Path::parse("bin/sh").unwrap()).unwrap(),
        Some(Entry::Symlink { target }) if target == "dash"
    ));
    let copy = rootfs
        .metadata(&Path::parse("bin/sh").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!((copy.mode, copy.hardlink), (0o777, None));

    for (target, reason) in [
        ("missing", "a missing target"),
        ("usr/../etc/passwd", "a traversing target"),
        ("usr", "a directory"),
        ("/", "the root"),
    ] {
        let bad = tar(|tar| {
            file(tar, "usr/x", b"x");
            let mut header = header(tar::EntryType::Link, 0);
            header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
            tar.append_data(&mut header, "link", &b""[..]).unwrap();
        });
        assert!(
            matches!(project(&[bad]), Err(Error::Archive { .. })),
            "{reason}"
        );
    }
}

#[test]
fn global_pax_headers_are_ignored() {
    let with_global = tar(|tar| {
        let mut global = header(tar::EntryType::XGlobalHeader, 0);
        let record = b"52 comment=e1e5b0e0c7dd0d1e4e1f5f6d1e2a3b4c5d6e7f8\n";
        global.set_size(record.len() as u64);
        tar.append_data(&mut global, "pax_global_header", &record[..])
            .unwrap();
        file(tar, "a", b"x");
    });
    let without = tar(|tar| file(tar, "a", b"x"));
    assert_eq!(
        project(&[with_global]).unwrap().root(),
        project(&[without]).unwrap().root()
    );
}

#[test]
fn platform_from_config_for_a_single_manifest() {
    let mut fixture = Fixture::default();
    let arm = platform("linux/arm/v7");
    let image = fixture.image(true, &arm, &[]);
    let imported = import_platform(
        cas(),
        &image,
        &"linux/arm/v7".parse().unwrap(),
        |descriptor| fixture.fetch(descriptor),
        Limits::default(),
    )
    .unwrap();
    let expected: Platform = serde_json::from_value(arm).unwrap();
    assert_eq!(imported.platform(), &expected);
}

/// The selector's fields are kept apart: an architecture holding a `/` is
/// not reread as a variant, so import agrees with `Index::select`.
#[test]
fn selector_fields_are_not_reparsed() {
    let mut fixture = Fixture::default();
    let arm = platform("linux/arm/v7");
    let image = fixture.image(false, &arm, &[]);
    let index = fixture.json(
        media_type::OCI_INDEX,
        json!({"schemaVersion": 2, "mediaType": media_type::OCI_INDEX,
               "manifests": [entry(image, &arm)]}),
    );
    let odd = PlatformSelector {
        os: "linux".into(),
        architecture: "arm/v7".into(),
        variant: None,
    };
    let index_json: covalence_oci_spec::Index =
        serde_json::from_slice(&fixture.blobs[&index.digest]).unwrap();
    assert!(index_json.select(&odd, 1 << 20).is_err());
    assert!(matches!(
        import_platform(
            cas(),
            &index,
            &odd,
            |descriptor| fixture.fetch(descriptor),
            Limits::default()
        ),
        Err(ImageError::PlatformNotFound)
    ));
}

/// A single manifest's config is all that names its platform, so a config
/// without a variant matches only a selector without one; from an index, the
/// entry may name the variant the config leaves out.
#[test]
fn single_manifest_config_must_name_the_variant() {
    let mut fixture = Fixture::default();
    let bare = platform("linux/arm");
    let image = fixture.image(true, &bare, &[]);
    let load = |root: &Descriptor, selector: &str| {
        import_platform(
            cas(),
            root,
            &selector.parse().unwrap(),
            |descriptor| fixture.fetch(descriptor),
            Limits::default(),
        )
    };
    assert!(matches!(
        load(&image, "linux/arm/v7"),
        Err(ImageError::Invalid { .. })
    ));
    let imported = load(&image, "linux/arm").unwrap();
    assert_eq!(imported.platform().variant, None);

    let v7 = platform("linux/arm/v7");
    let list = fixture.json(
        media_type::DOCKER_MANIFEST_LIST,
        json!({"schemaVersion": 2, "mediaType": media_type::DOCKER_MANIFEST_LIST,
               "manifests": [entry(image, &v7)]}),
    );
    let load = |root: &Descriptor, selector: &str| {
        import_platform(
            cas(),
            root,
            &selector.parse().unwrap(),
            |descriptor| fixture.fetch(descriptor),
            Limits::default(),
        )
    };
    let from_list = load(&list, "linux/arm/v7").unwrap();
    assert_eq!(from_list.platform().variant.as_deref(), Some("v7"));
}
