//! Exercise recipe admission, exact OCI import and the x1 comparison boundary.

use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Write},
    path::Path as HostPath,
    process::{Command, Output},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{
    Builder, CanaryScanner, Change, Image, ImageError, Limits, Metadata, PinnedSerialization,
    Projection, Recipe, RecipeError, Rootfs, converge, descriptor, encode_canonical_tar,
    import_platform, ingest_recipe, ingest_recipe_with, load_recipe, parse_canonical_tar,
    runnable_identity, scan_secret_canary, to_oci_config, verify_convergence_independently,
};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, GetExt, Put};
use covalence_cas_vfs::{Path, Profile, Tree, file};
use covalence_lib_cid::{Blake3, Cid, Sha256};
use covalence_lib_data::Bytes;
use covalence_lib_serde::Deserialize;
use covalence_oci_spec::{Descriptor, Digest, Platform, media_type};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use tar::{EntryType, Header};

fn target() -> Platform {
    serde_json::from_value(json!({"os": "linux", "architecture": "amd64"})).unwrap()
}

#[derive(Default)]
struct Layout {
    blobs: BTreeMap<Digest, Bytes>,
}

impl Layout {
    fn add(&mut self, media: &str, bytes: impl Into<Bytes>) -> Descriptor {
        let bytes = bytes.into();
        let digest = Digest::sha256(&bytes);
        let size = bytes.len() as u64;
        self.blobs.insert(digest.clone(), bytes);
        Descriptor {
            digest,
            size,
            media_type: media.into(),
            urls: vec![],
            annotations: BTreeMap::new(),
            platform: None,
            extra: BTreeMap::new(),
        }
    }

    fn json(&mut self, media: &str, value: Value) -> Descriptor {
        self.add(media, serde_json::to_vec(&value).unwrap())
    }

    fn manifest(&mut self, layers: &[Vec<u8>], level: u32, config: Value) -> Descriptor {
        let diff_ids: Vec<_> = layers.iter().map(|bytes| Digest::sha256(bytes)).collect();
        let layers: Vec<_> = layers
            .iter()
            .map(|bytes| self.add(media_type::OCI_LAYER_GZIP, gzip(bytes, level)))
            .collect();
        let config = self.json(
            media_type::OCI_CONFIG,
            json!({
                "architecture": "amd64", "os": "linux", "config": config,
                "created": "1970-01-01T00:00:00Z", "author": "fixture",
                "history": [{"created_by": "test"}],
                "rootfs": {"type": "layers", "diff_ids": diff_ids}
            }),
        );
        let mut manifest = self.json(
            media_type::OCI_MANIFEST,
            json!({
                "schemaVersion": 2, "mediaType": media_type::OCI_MANIFEST,
                "config": config, "layers": layers,
            }),
        );
        manifest.platform = Some(target());
        manifest
    }

    fn import(&self, cas: Arc<dyn Cas>, root: &Descriptor) -> Image {
        import_platform(
            cas,
            root,
            &"linux/amd64".parse().unwrap(),
            |desc| {
                self.get(desc).ok_or_else(|| ImageError::NotFound {
                    digest: desc.digest.clone(),
                })
            },
            Limits::default(),
        )
        .unwrap()
    }

    fn get(&self, desc: &Descriptor) -> Option<Bytes> {
        self.blobs.get(&desc.digest).cloned()
    }

    fn write(&self, dir: &HostPath, root: &Descriptor) {
        fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
        fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
        fs::write(
            dir.join("index.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": 2, "manifests": [root]
            }))
            .unwrap(),
        )
        .unwrap();
        for (digest, bytes) in &self.blobs {
            fs::write(dir.join("blobs/sha256").join(digest.encoded()), bytes).unwrap();
        }
    }
}

fn gzip(bytes: &[u8], level: u32) -> Vec<u8> {
    let mut writer = GzEncoder::new(Vec::new(), Compression::new(level));
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

fn meta(mode: u16) -> Metadata {
    Metadata {
        uid: 0,
        gid: 0,
        mode,
        mtime_seconds: 0,
        mtime_nanos: 0,
        xattrs: BTreeMap::new(),
        hardlink: None,
    }
}

fn named(path: &str, bytes: &[u8]) -> Change {
    Change::File {
        path: Path::parse(path).unwrap(),
        bytes: Bytes::copy_from_slice(bytes),
        metadata: meta(0o644),
    }
}

fn native_layers(cas: &Arc<dyn Cas>, changes: &[Change]) -> Vec<Vec<u8>> {
    Projection::new(cas.clone())
        .record_changes(changes)
        .unwrap()
}

fn simple_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for &(path, payload) in entries {
        let mut header = Header::new_ustar();
        header.set_entry_type(EntryType::Regular);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(payload.len() as u64);
        tar.append_data(&mut header, path, payload).unwrap();
    }
    tar.into_inner().unwrap()
}

fn launch(entrypoint: &str) -> Value {
    json!({
        "Entrypoint": [entrypoint, "fixed"], "Cmd": ["argv"],
        "Env": ["X=last", "Y=2", "X=first"], "WorkingDir": "/work",
        "User": "1001:1002", "ExposedPorts": {"8080/tcp": {}},
        "Labels": {"org.example.flag": "yes"}, "StopSignal": "SIGUSR1"
    })
}

#[test]
fn same_layout_and_layer_split_converge_but_launch_can_differ() {
    let mut layout = Layout::default();
    let cas = MemoryCas::default().into_dyn();
    // Independently assemble a one-layer tar. The recipe recorder instead
    // emits lower content, whiteout/opaque markers, and a later re-add.
    let single = vec![simple_tar(&[("keep", b"stable"), ("etc/app", b"present")])];
    let split = native_layers(
        &cas,
        &[
            named("etc/app", b"old"),
            named("etc/old", b"old"),
            named("delete", b"gone"),
            named("keep", b"stable"),
            Change::Remove {
                path: Path::parse("delete").unwrap(),
            },
            Change::Clear {
                path: Path::parse("etc").unwrap(),
            },
            named("etc/app", b"present"),
        ],
    );
    assert_eq!(split.len(), 3);
    let a_doc = layout.manifest(&single, 1, launch("/first"));
    let b_doc = layout.manifest(&split, 9, launch("/first"));
    let c_doc = layout.manifest(&split, 6, launch("/second"));
    let a = layout.import(cas.clone(), &a_doc);
    let again = layout.import(cas.clone(), &a_doc);
    let b = layout.import(cas.clone(), &b_doc);
    let c = layout.import(cas.clone(), &c_doc);
    let tar = |image: &Image| encode_canonical_tar(image.rootfs(), 0).unwrap();
    assert_eq!(a.record(), again.record());
    assert_eq!(a.manifest().digest, again.manifest().digest);
    assert_eq!(
        a.selected_config().unwrap().0.digest,
        again.selected_config().unwrap().0.digest
    );
    assert_eq!(a.diff_ids().unwrap(), again.diff_ids().unwrap());
    assert_eq!(a.rootfs().root(), again.rootfs().root());
    assert_eq!(tar(&a), tar(&again));
    assert_ne!(a.diff_ids().unwrap(), b.diff_ids().unwrap());
    assert_ne!(a.manifest().digest, b.manifest().digest);
    assert_eq!(a.rootfs().root(), b.rootfs().root());
    assert_eq!(tar(&a), tar(&b));
    for (image, runnable_equal) in [(&a, true), (&b, true), (&c, false)] {
        let summary = converge(cas.clone(), &a, image).unwrap();
        let independent =
            verify_convergence_independently(cas.clone(), a.rootfs().root(), image.rootfs().root())
                .unwrap();
        assert!(summary.rootfs_equal);
        assert_eq!(summary.runnable_equal, runnable_equal);
        assert_eq!(summary.shared_ratio(), Some(1.0));
        assert_eq!(summary.identical_files, 2);
        assert_eq!(summary.shared_blocks, summary.identical_file_blocks);
        assert_eq!(summary.shared_blocks, independent.shared_blocks);
        assert!(independent.rootfs_equal && independent.differences.is_empty());
    }
    let desc_a = descriptor(&a).unwrap();
    let desc_c = descriptor(&c).unwrap();
    assert_eq!(desc_a.rootfs_root, desc_c.rootfs_root);
    assert_ne!(
        runnable_identity(&desc_a).unwrap(),
        runnable_identity(&desc_c).unwrap()
    );
    let config = to_oci_config(&desc_a).unwrap();
    assert_eq!(config["config"], launch("/first"));
    for omitted in ["created", "author", "history", "rootfs"] {
        assert!(config.get(omitted).is_none());
    }
}

#[test]
fn edited_file_changes_one_chunk_and_unaffected_files_keep_all_blocks() {
    let cas = MemoryCas::default().into_dyn();
    let mut layout = Layout::default();
    let chunk = Profile::CANDIDATE.chunk_size() as usize;
    let mut edited = vec![40; chunk * 2 + 8];
    let steady = vec![77; chunk + 7];
    let a_doc = layout.manifest(
        &[simple_tar(&[("change", &edited), ("keep", &steady)])],
        1,
        json!({}),
    );
    edited[chunk] ^= 1;
    let b_doc = layout.manifest(
        &[simple_tar(&[("keep", &steady), ("change", &edited)])],
        9,
        json!({}),
    );
    let a = layout.import(cas.clone(), &a_doc);
    let b = layout.import(cas.clone(), &b_doc);
    let summary = converge(cas.clone(), &a, &b).unwrap();
    let verifier =
        verify_convergence_independently(cas.clone(), a.rootfs().root(), b.rootfs().root())
            .unwrap();
    assert!(!summary.rootfs_equal && !summary.runnable_equal);
    assert_eq!(summary.differences, [Path::parse("change").unwrap()]);
    assert_eq!(summary.differences, verifier.differences);
    assert_eq!(
        (
            summary.identical_files,
            summary.identical_file_blocks,
            summary.shared_blocks
        ),
        (1, 2, 2)
    );
    let chunks = |image: &Image, path: &str| {
        let content = image
            .rootfs()
            .tree()
            .content(&Path::parse(path).unwrap())
            .unwrap();
        let mut names = Vec::new();
        file::locate(
            &*cas,
            Profile::CANDIDATE,
            content,
            0,
            content.size,
            &mut |extent| {
                names.push(extent.chunk);
                Ok(())
            },
        )
        .unwrap();
        names
    };
    assert_eq!(chunks(&a, "keep"), chunks(&b, "keep"));
    let a = chunks(&a, "change");
    let b = chunks(&b, "change");
    assert_eq!(
        a.iter().zip(&b).map(|(a, b)| a == b).collect::<Vec<_>>(),
        [true, false, true]
    );
}

#[test]
fn empty_file_counts_only_and_missing_payload_is_an_error() {
    let cas = MemoryCas::default().into_dyn();
    let mut layout = Layout::default();
    let doc = layout.manifest(&[simple_tar(&[("empty", b"")])], 1, json!({}));
    let image = layout.import(cas.clone(), &doc);
    let report = converge(cas, &image, &image).unwrap();
    assert_eq!(report.identical_files, 1);
    assert_eq!(report.shared_ratio(), None);

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cas.db");
    let cas = Arc::new(SqliteCas::open(&db).unwrap());
    let doc = layout.manifest(
        &[simple_tar(&[("file", b"payload to corrupt")])],
        1,
        json!({}),
    );
    let image = layout.import(cas.clone(), &doc);
    let root = image.rootfs().root();
    let conn = covalence_lib_sqlite::Connection::open(db).unwrap();
    let count = conn
        .execute_changed(
            "UPDATE blobs SET data=x'00' WHERE data=?1",
            (b"payload to corrupt",),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert!(verify_convergence_independently(cas, root, root).is_err());
}

#[test]
fn canonical_pax_uses_byte_order_forward_links_and_exact_trailer() {
    let cas = MemoryCas::default().into_dyn();
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_pax_extensions([
        ("SCHILY.xattr.user.z", &b"b\0b"[..]),
        ("SCHILY.xattr.user.a", &b"a"[..]),
        ("mtime", &b"600.13"[..]),
        ("uid", &b"12345678"[..]),
        ("atime", &b"10000"[..]),
    ])
    .unwrap();
    let mut member = Header::new_gnu();
    member.set_mode(0o6751);
    member.set_uid(12345678);
    member.set_gid(300);
    member.set_mtime(600);
    member.set_size(4);
    member.set_username("builder").unwrap();
    member.set_groupname("builders").unwrap();
    tar.append_data(&mut member, "a/z", &b"data"[..]).unwrap();
    tar.append_pax_extensions([("mtime", &b"600.13"[..])])
        .unwrap();
    member.set_entry_type(EntryType::Link);
    member.set_size(0);
    tar.append_link(&mut member, "a-/f", "a/z").unwrap();
    let bytes = tar.into_inner().unwrap();
    let mut projection = Projection::new(cas.clone());
    projection
        .apply(
            media_type::OCI_LAYER,
            &bytes,
            &Digest::sha256(&bytes),
            1 << 20,
        )
        .unwrap();
    let root = projection.finish().unwrap();
    let tar = encode_canonical_tar(&root, 100).unwrap();
    let entries = tar::Archive::new(tar.as_slice())
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = entry.path_bytes().into_owned();
            let link = entry.link_name_bytes().map(|bytes| bytes.into_owned());
            assert!(entry.header().as_ustar().is_some());
            assert_eq!(entry.header().username().unwrap(), Some(""));
            assert_eq!(entry.header().groupname().unwrap(), Some(""));
            assert_eq!(entry.header().device_major().unwrap(), Some(0));
            let keys = entry
                .pax_extensions()
                .unwrap()
                .into_iter()
                .flatten()
                .map(|pax| pax.unwrap().key().unwrap().to_owned())
                .collect::<Vec<_>>();
            assert!(
                keys.iter()
                    .all(|key| !matches!(key.as_str(), "atime" | "ctime"))
            );
            assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
            (path, link)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        [
            (b"a".to_vec(), None),
            (b"a-".to_vec(), None),
            (b"a-/f".to_vec(), None),
            (b"a/z".to_vec(), Some(b"a-/f".to_vec())),
        ]
    );
    assert_eq!(&tar[tar.len() - 1024..], &[0; 1024]);
    let parsed = parse_canonical_tar(cas.clone(), &tar, 100).unwrap();
    assert_ne!(parsed.root(), root.root());
    let no_clamp = encode_canonical_tar(&root, 6000).unwrap();
    assert_eq!(
        parse_canonical_tar(cas.clone(), &no_clamp, 6000)
            .unwrap()
            .root(),
        root.root()
    );
    assert_eq!(encode_canonical_tar(&parsed, 100).unwrap(), tar);
    let attrs = parsed
        .metadata(&Path::parse("a-/f").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            attrs.uid,
            attrs.gid,
            attrs.mode,
            attrs.mtime_seconds,
            attrs.mtime_nanos
        ),
        (12345678, 300, 0o6751, 100, 0)
    );
    assert_eq!(attrs.xattrs.len(), 2);
    let mut extra = tar.clone();
    extra.extend([0; 512]);
    assert!(parse_canonical_tar(cas.clone(), &extra, 100).is_err());
    assert!(parse_canonical_tar(cas.clone(), &tar[..tar.len() - 512], 100).is_err());
    assert!(parse_canonical_tar(cas, &tar, 99).is_err());
}

fn recipe(cas: Arc<dyn Cas>, base: &Descriptor, snapshot: &Descriptor) -> Recipe {
    let source = format!(
        "# syntax=docker/dockerfile@{}\nFROM --platform=$BUILDPLATFORM alpine@{} AS build\nRUN --network=none --mount=type=bind,from=pkgrepo,target=/mnt/pkgs --mount=type=secret,id=build_token apk add --no-network example\nFROM \\\n build AS final\nCOPY --from=build /etc /etc\n",
        base.digest, base.digest
    );
    Recipe {
        dockerfile: source.into_bytes().into(),
        context: Tree::empty(cas, Profile::CANDIDATE).unwrap().root(),
        bases: vec![(format!("alpine@{}", base.digest), base.clone())],
        package_snapshots: vec![("pkgrepo".into(), snapshot.clone())],
        builder: Builder {
            buildkit_version: "v0.35.1".into(),
            frontend_digest: base.digest.clone(),
            serialization: PinnedSerialization::default(),
        },
        platform: target(),
        build_args: BTreeMap::from([("RELEASE".into(), "stable".into())]),
        secret_ids: vec!["build_token".into()],
        source_date_epoch: 100,
    }
}

#[test]
fn recipe_resolves_actual_blobs_and_refuses_invalid_inputs() {
    let cas = MemoryCas::default().into_dyn();
    let mut layout = Layout::default();
    let base = layout.manifest(&[], 6, json!({}));
    let snapshot = layout.manifest(
        &[simple_tar(&[
            ("repo/x86_64/APKINDEX.tar.gz", b"signed index"),
            ("repo/x86_64/example.apk", b"package"),
        ])],
        6,
        json!({}),
    );
    let recipe = recipe(cas.clone(), &base, &snapshot);
    let admit =
        |input: &Recipe| ingest_recipe_with(cas.clone(), input, |desc| Ok(layout.get(desc)));
    let first = admit(&recipe).unwrap();
    assert_eq!(first, admit(&recipe).unwrap());
    assert!(recipe == load_recipe(cas.clone(), &first).unwrap());
    let record = cas.get_fact(&first.into()).unwrap().unwrap();
    assert!(!scan_secret_canary(b"a-dummy-build-secret", record.bytes()));
    assert!(scan_secret_canary(b"build_token", record.bytes()));

    let mut changed = recipe.clone();
    changed.build_args.insert("RELEASE".into(), "next".into());
    assert_ne!(first, admit(&changed).unwrap());
    changed = recipe.clone();
    changed.dockerfile = Bytes::from_static(b"FROM alpine:latest\n");
    assert!(matches!(
        admit(&changed),
        Err(RecipeError::TagOnlyBase { line: 1 })
    ));
    changed.dockerfile = Bytes::from_static(b"FROM scratch\nFROM\x0balpine:latest\n");
    assert!(matches!(
        admit(&changed),
        Err(RecipeError::TagOnlyBase { line: 2 })
    ));
    changed.dockerfile =
        Bytes::from_static(b"#!/ignored\n# syntax=custom/frontend:latest\nFROM scratch\n");
    assert!(matches!(
        admit(&changed),
        Err(RecipeError::Dockerfile { line: 1 })
    ));
    changed.dockerfile = Bytes::from_static(b"FROM ${BASE_IMAGE}\n");
    assert!(matches!(
        admit(&changed),
        Err(RecipeError::UnresolvedBase { line: 1 })
    ));
    changed = recipe.clone();
    changed.bases.clear();
    assert!(matches!(
        admit(&changed),
        Err(RecipeError::UnresolvedBase { line: 2 })
    ));
    assert!(matches!(
        ingest_recipe(cas.clone(), &recipe),
        Err(RecipeError::UnresolvedBase { line: 2 })
    ));

    changed = recipe.clone();
    changed.package_snapshots[0].1.media_type = media_type::OCI_INDEX.into();
    assert!(matches!(
        admit(&changed),
        Err(RecipeError::PackageSnapshot { .. })
    ));
    assert!(matches!(
        ingest_recipe_with(cas.clone(), &recipe, |desc| {
            Ok(if desc.digest == snapshot.digest {
                Some(Bytes::from_static(b"wrong"))
            } else {
                layout.get(desc)
            })
        }),
        Err(RecipeError::PackageSnapshot { .. })
    ));

    let config = layout.json(media_type::OCI_CONFIG, json!({
        "architecture": "amd64", "os": "linux", "rootfs": {"type": "layers", "diff_ids": [base.digest]}
    }));
    let invalid = layout.json(
        media_type::OCI_MANIFEST,
        json!({
            "schemaVersion": 2, "config": config, "layers": []
        }),
    );
    changed.package_snapshots[0].1 = invalid;
    assert!(matches!(
        ingest_recipe_with(cas, &changed, |desc| Ok(layout.get(desc))),
        Err(RecipeError::PackageSnapshot { .. })
    ));

    let cas = Arc::new(SqliteCas::open_in_memory().unwrap());
    for bytes in layout.blobs.values() {
        Put::<Sha256>::put(&*cas, bytes.clone()).unwrap();
    }
    let context = Tree::empty(cas.clone(), Profile::CANDIDATE).unwrap().root();
    assert_eq!(
        ingest_recipe(cas, &Recipe { context, ..recipe }).unwrap(),
        first
    );
}

#[cfg(unix)]
#[test]
fn dockerignore_matches_parents_globs_and_last_rule_wins() {
    use covalence_cas_oci::hash_build_context;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let cas = MemoryCas::default().into_dyn();
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    fs::create_dir_all(path.join("build/deep")).unwrap();
    fs::create_dir_all(path.join("nested")).unwrap();
    fs::write(path.join(".dockerignore"), "\u{feff}# comment\n /build/\n!build/**/keep\n**/*.tmp\n!nested/ok.tmp\nfile[0-9]\n\\#literal\n.\n").unwrap();
    fs::write(path.join("build/deep/keep"), b"keep").unwrap();
    for name in [
        "build/deep/ignored",
        "top.tmp",
        "nested/other.tmp",
        "file4",
        "#literal",
    ] {
        fs::write(path.join(name), b"drop").unwrap();
    }
    fs::write(path.join("nested/ok.tmp"), b"keep too").unwrap();
    symlink("/outside/context", path.join("link")).unwrap();
    let first = hash_build_context(cas.clone(), path).unwrap();
    let capture = Rootfs::open(cas.clone(), first).unwrap();
    let tree = capture.tree();
    let paths = tree
        .walk()
        .unwrap()
        .map(|item| item.unwrap().0.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            ".dockerignore",
            "build",
            "build/deep",
            "build/deep/keep",
            "link",
            "nested",
            "nested/ok.tmp"
        ]
    );
    fs::write(path.join("top.tmp"), b"change ignored bytes").unwrap();
    assert_eq!(first, hash_build_context(cas.clone(), path).unwrap());
    fs::set_permissions(
        path.join("build/deep/keep"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert_ne!(first, hash_build_context(cas, path).unwrap());
}

#[cfg(unix)]
#[test]
fn checkouts_of_the_same_files_share_a_reproducible_context() {
    use covalence_cas_oci::{hash_build_context, hash_reproducible_build_context};
    use std::time::{Duration, SystemTime};

    let cas = MemoryCas::default().into_dyn();
    let checkout = |seconds| {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        fs::write(&path, b"the same").unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
        directory
    };
    let (first, second) = (checkout(200), checkout(300));
    let hash = |directory: &tempfile::TempDir, epoch| {
        let path = directory.path();
        let ignore = path.join(".dockerignore");
        hash_reproducible_build_context(cas.clone(), path, &ignore, epoch).unwrap()
    };
    assert_ne!(
        hash_build_context(cas.clone(), first.path()).unwrap(),
        hash_build_context(cas.clone(), second.path()).unwrap()
    );
    assert_eq!(hash(&first, 100), hash(&second, 100));
    // A time that the build would see still counts.
    assert_ne!(hash(&first, 250), hash(&second, 250));
}

#[test]
fn canary_encodings_and_compression_are_scanned() {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
    };

    let canary = b"\xfe\xff\xca\xfa";
    let scanner = CanaryScanner::new(canary).unwrap();
    let mut spellings = vec![canary.to_vec(), b"feffcafa".to_vec(), b"FEFFCAFA".to_vec()];
    spellings.extend(
        [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
            .map(|encoding| encoding.encode(canary).into_bytes()),
    );
    for spelling in spellings {
        assert!(scan_secret_canary(canary, &spelling));
        let mut data = vec![b'x'; 65534];
        data.extend(&spelling);
        assert!(scanner.scan_reader(data.as_slice()).unwrap());
        for encoded in [
            gzip(&data, 6),
            zstd::stream::encode_all(data.as_slice(), 1).unwrap(),
        ] {
            assert!(scanner.scan_blob(Cursor::new(encoded)).unwrap());
        }
    }
    assert!(!scan_secret_canary(
        canary,
        b"clean and source-date-epoch=0"
    ));
    assert!(!scan_secret_canary(b"", canary));
    assert!(!scanner.scan_blob(Cursor::new(gzip(b"clean", 1))).unwrap());
}

fn cli(db: &HostPath, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_covalence-oci-recipe"))
        .arg("--cas")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

fn json_out(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn cli_ingests_imports_reopens_and_scans_sqlite_and_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let db = path.join("cas.db");
    let layout_dir = path.join("layout");
    let context = path.join("context");
    fs::create_dir(&context).unwrap();
    let dockerfile = context.join("Dockerfile");
    let params = path.join("params.json");
    let mut layout = Layout::default();
    let doc = layout.manifest(&[simple_tar(&[("file", b"payload")])], 6, launch("/file"));
    layout.write(&layout_dir, &doc);

    let memory = MemoryCas::default().into_dyn();
    let recipe = recipe(memory, &doc, &doc);
    fs::write(&dockerfile, recipe.dockerfile).unwrap();
    fs::write(
        &params,
        serde_json::to_vec(&json!({
            "bases": recipe.bases, "package_snapshots": recipe.package_snapshots,
            "builder": recipe.builder, "platform": recipe.platform,
            "build_args": recipe.build_args, "secret_ids": recipe.secret_ids,
            "source_date_epoch": recipe.source_date_epoch
        }))
        .unwrap(),
    )
    .unwrap();
    let args = [
        "ingest-recipe",
        "--recipe",
        params.to_str().unwrap(),
        "--dockerfile",
        dockerfile.to_str().unwrap(),
        "--context",
        context.to_str().unwrap(),
        "--input-layout",
        layout_dir.to_str().unwrap(),
    ];
    let admitted = json_out(cli(&db, &args));
    assert_eq!(admitted, json_out(cli(&db, &args)));
    let receipt = json_out(cli(
        &db,
        &[
            "import-layout",
            "--layout",
            layout_dir.to_str().unwrap(),
            "--recipe-cid",
            admitted["recipe_cid"].as_str().unwrap(),
        ],
    ));
    assert_eq!(receipt["manifest_digest"], doc.digest.to_string());
    assert_eq!(receipt["recipe_cid"], admitted["recipe_cid"]);
    assert_eq!(receipt["canonical_tar_sha256"].as_str().unwrap().len(), 64);
    let single_layout = path.join("single");
    let mut platformless = doc.clone();
    platformless.platform = None;
    platformless
        .extra
        .insert("artifactType".into(), json!(media_type::OCI_CONFIG));
    layout.write(&single_layout, &platformless);
    let imported_single = json_out(cli(
        &db,
        &[
            "import-layout",
            "--layout",
            single_layout.to_str().unwrap(),
            "--platform",
            "linux/amd64",
            "--source-date-epoch",
            "100",
        ],
    ));
    for field in [
        "manifest_digest",
        "rootfs_root_cid",
        "runnable_identity_cid",
        "canonical_tar_sha256",
    ] {
        assert_eq!(receipt[field], imported_single[field]);
    }
    let wrong_platform = cli(
        &db,
        &[
            "import-layout",
            "--layout",
            single_layout.to_str().unwrap(),
            "--platform",
            "linux/arm64",
            "--source-date-epoch",
            "100",
        ],
    );
    assert_eq!(wrong_platform.status.code(), Some(2));
    let id = receipt["record_cid"].as_str().unwrap();
    let report = json_out(cli(&db, &["converge", "--a", id, "--b", id]));
    assert_eq!(report["independently_verified"], true);
    assert_eq!(report["shared_ratio"], 1.0);

    let canary_file = path.join("canary");
    let log = path.join("build.log");
    let canary = b"dummy-canary-J69mmB";
    fs::write(&canary_file, canary).unwrap();
    fs::write(&log, b"build succeeded").unwrap();
    let scans = [
        "scan-canary",
        "--canary-file",
        canary_file.to_str().unwrap(),
        "--layout",
        layout_dir.to_str().unwrap(),
        "--log",
        log.to_str().unwrap(),
        "--recipe-cid",
        admitted["recipe_cid"].as_str().unwrap(),
    ];
    assert_eq!(json_out(cli(&db, &scans))["canary_found"], false);
    fs::write(&log, gzip(canary, 1)).unwrap();
    assert_eq!(cli(&db, &scans).status.code(), Some(1));
    fs::write(&log, b"build succeeded").unwrap();

    // A leaky, unreferenced gzip object must be found in the SQLite CAS.
    let store = SqliteCas::open(&db).unwrap();
    let _: Cid = Put::<Blake3>::put(&store, gzip(canary, 1).into())
        .unwrap()
        .into();
    let output = cli(&db, &scans);
    assert_eq!(output.status.code(), Some(1));
    assert!(!scan_secret_canary(canary, &output.stdout));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["canary_found"],
        true
    );
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Vector {
    name: String,
    epoch: u64,
    a: Vec<Layer>,
    b: Vec<Layer>,
    entrypoint_a: Vec<String>,
    entrypoint_b: Vec<String>,
    normalised_a: Vec<Member>,
    normalised_b: Vec<Member>,
    trailers: usize,
    identical_files: u64,
    identical_file_blocks: u64,
    shared_blocks: u64,
    rootfs_equal: bool,
    tar_equal: bool,
    runnable_equal: bool,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Layer {
    put: Vec<Member>,
    erase: Vec<Erase>,
}

#[derive(Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "kind",
    rename_all = "lowercase"
)]
enum Erase {
    Whiteout { path: String },
    Opaque { path: String },
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Member {
    path: String,
    mode: u16,
    uid: u32,
    gid: u32,
    seconds: i64,
    nanos: u32,
    #[serde(flatten)]
    kind: Kind,
}

#[derive(Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "kind",
    rename_all = "lowercase"
)]
enum Kind {
    File { bytes: Vec<u8> },
    Symlink { target: String },
    Directory,
}

fn vector_tar(layer: &Layer) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for marker in &layer.erase {
        let path = match marker {
            Erase::Opaque { path } => format!("{path}/.wh..wh..opq"),
            Erase::Whiteout { path } => {
                let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
                if parent.is_empty() {
                    format!(".wh.{name}")
                } else {
                    format!("{parent}/.wh.{name}")
                }
            }
        };
        let mut header = Header::new_ustar();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        tar.append_data(&mut header, path, &[][..]).unwrap();
    }
    for member in &layer.put {
        let mut header = Header::new_ustar();
        header.set_mode(member.mode.into());
        header.set_uid(member.uid.into());
        header.set_gid(member.gid.into());
        header.set_mtime(member.seconds.max(0) as u64);
        if (member.seconds, member.nanos) == (-1, 500000000) {
            tar.append_pax_extensions([("mtime", &b"-0.5"[..])])
                .unwrap();
        } else if member.nanos != 0 {
            let mtime = format!("{}.{:09}", member.seconds, member.nanos);
            tar.append_pax_extensions([("mtime", mtime.as_bytes())])
                .unwrap();
        }
        match &member.kind {
            Kind::File { bytes } => {
                header.set_entry_type(EntryType::Regular);
                header.set_size(bytes.len() as u64);
                tar.append_data(&mut header, &member.path, bytes.as_slice())
                    .unwrap();
            }
            Kind::Directory => {
                header.set_entry_type(EntryType::Directory);
                header.set_size(0);
                tar.append_data(&mut header, &member.path, &[][..]).unwrap();
            }
            Kind::Symlink { target } => {
                header.set_entry_type(EntryType::Symlink);
                header.set_size(0);
                tar.append_link(&mut header, &member.path, target).unwrap();
            }
        }
    }
    tar.into_inner().unwrap()
}

fn assert_members(rootfs: &Rootfs, members: &[Member]) {
    let paths = rootfs
        .tree()
        .walk()
        .unwrap()
        .map(|entry| entry.unwrap().0.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        members.iter().map(|m| m.path.as_str()).collect::<Vec<_>>()
    );
    for member in members {
        let path = Path::parse(&member.path).unwrap();
        let attrs = rootfs.metadata(&path).unwrap().unwrap();
        assert_eq!(
            (
                attrs.uid,
                attrs.gid,
                attrs.mode,
                attrs.mtime_seconds,
                attrs.mtime_nanos
            ),
            (
                member.uid,
                member.gid,
                member.mode,
                member.seconds,
                member.nanos
            )
        );
        match &member.kind {
            Kind::File { bytes } => {
                assert_eq!(rootfs.tree().read(&path).unwrap(), bytes.as_slice())
            }
            Kind::Directory => assert!(matches!(
                rootfs.tree().lookup(&path).unwrap(),
                Some(covalence_cas_vfs::Entry::Directory { .. })
            )),
            Kind::Symlink { target } => assert_eq!(
                rootfs.tree().lookup(&path).unwrap(),
                Some(covalence_cas_vfs::Entry::symlink(
                    target.as_bytes().to_vec()
                ))
            ),
        }
    }
}

#[test]
fn replay_lean_recipe_convergence_vectors() {
    let vectors: Vec<Vector> = serde_json::from_str(include_str!(
        "../../../../formal/models/RecipeConvergence/vectors/recipe-convergence.json"
    ))
    .unwrap();
    let cas = MemoryCas::default().into_dyn();
    for v in vectors {
        let mut layout = Layout::default();
        let layers_a = v.a.iter().map(vector_tar).collect::<Vec<_>>();
        let layers_b = v.b.iter().map(vector_tar).collect::<Vec<_>>();
        let a_doc = layout.manifest(&layers_a, 1, json!({"Entrypoint": v.entrypoint_a}));
        let b_doc = layout.manifest(&layers_b, 6, json!({"Entrypoint": v.entrypoint_b}));
        let a = layout.import(cas.clone(), &a_doc);
        let b = layout.import(cas.clone(), &b_doc);
        let result = converge(cas.clone(), &a, &b).unwrap();
        let verified =
            verify_convergence_independently(cas.clone(), a.rootfs().root(), b.rootfs().root())
                .unwrap();
        assert_eq!(result.rootfs_equal, v.rootfs_equal, "{}", v.name);
        assert_eq!(verified.rootfs_equal, v.rootfs_equal, "{}", v.name);
        assert_eq!(result.runnable_equal, v.runnable_equal, "{}", v.name);
        assert_eq!(result.identical_files, v.identical_files, "{}", v.name);
        assert_eq!(
            result.identical_file_blocks, v.identical_file_blocks,
            "{}",
            v.name
        );
        assert_eq!(result.shared_blocks, v.shared_blocks, "{}", v.name);
        assert_eq!(verified.identical_files, v.identical_files, "{}", v.name);
        assert_eq!(
            verified.identical_file_blocks, v.identical_file_blocks,
            "{}",
            v.name
        );
        assert_eq!(verified.shared_blocks, v.shared_blocks, "{}", v.name);
        assert_eq!(descriptor(&a).unwrap().entrypoint, Some(v.entrypoint_a));
        assert_eq!(descriptor(&b).unwrap().entrypoint, Some(v.entrypoint_b));
        let tar_a = encode_canonical_tar(a.rootfs(), v.epoch).unwrap();
        let tar_b = encode_canonical_tar(b.rootfs(), v.epoch).unwrap();
        assert_eq!(tar_a == tar_b, v.tar_equal, "{}", v.name);
        for (tar, members) in [(&tar_a, &v.normalised_a), (&tar_b, &v.normalised_b)] {
            assert_eq!(v.trailers, 2);
            assert!(tar[tar.len() - v.trailers * 512..].iter().all(|&b| b == 0));
            let normalised = parse_canonical_tar(cas.clone(), tar, v.epoch).unwrap();
            assert_members(&normalised, members);
        }
    }
}
