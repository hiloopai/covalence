use std::{fs, path::Path, process::Command, sync::Arc};

use covalence_cas_oci::{Closure, ImageError, Limits, import_from};
use covalence_cas_oci_registry::{
    Anonymous, Credential, Credentials, Layout, PushScope, Registry, RegistryConfig,
    RegistryReference,
};
use covalence_cas_oci_serve::{Auth, Basic, RegistryServer, TokenIssuer};
use covalence_cas_sqlite::SqliteCas;
use covalence_lib_error::BoxError;
use covalence_oci_spec::{Descriptor, Digest, media_type};
use serde_json::{Value, json};
use tar::{Builder, Header};

fn block(path: &Path, media: &str, bytes: &[u8]) -> Descriptor {
    let digest = Digest::sha256(bytes);
    let dest = path.join("blobs").join("sha256").join(digest.encoded());
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, bytes).unwrap();
    serde_json::from_value(json!({"mediaType":media,"digest":digest,"size":bytes.len()})).unwrap()
}

fn document(path: &Path, media: &str, json: Value) -> Descriptor {
    // Trailing whitespace is deliberate. The registry must preserve raw bytes.
    block(path, media, format!("  {json}\n").as_bytes())
}

fn test_layout(path: &Path) -> Result<(Descriptor, Descriptor, Descriptor), BoxError> {
    let file = b"verified image bytes\n";
    let mut tar = Builder::new(Vec::new());
    let mut header = Header::new_ustar();
    header.set_size(file.len() as u64);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    tar.append_data(&mut header, "hello", &file[..])?;
    let layer = block(path, media_type::OCI_LAYER, &tar.into_inner()?);
    let config = document(
        path,
        media_type::DOCKER_CONFIG,
        json!({
            "architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[layer.digest]}
        }),
    );
    let mut selected = document(
        path,
        media_type::DOCKER_MANIFEST,
        json!({
            "schemaVersion":2,"mediaType":media_type::DOCKER_MANIFEST,"config":config,"layers":[layer]
        }),
    );
    selected.platform = Some(serde_json::from_value(
        json!({"architecture":"amd64","os":"linux"}),
    )?);
    let arm_config = document(
        path,
        media_type::OCI_CONFIG,
        json!({
            "architecture":"arm64","os":"linux","variant":"v8","rootfs":{"type":"layers","diff_ids":[layer.digest]}
        }),
    );
    let mut arm = document(
        path,
        media_type::OCI_MANIFEST,
        json!({
            "schemaVersion":2,"mediaType":media_type::OCI_MANIFEST,"config":arm_config,"layers":[layer]
        }),
    );
    arm.platform = Some(serde_json::from_value(
        json!({"architecture":"arm64","os":"linux"}),
    )?);
    let mut nested = document(
        path,
        media_type::OCI_INDEX,
        json!({
            "schemaVersion":2,"mediaType":media_type::OCI_INDEX,"manifests":[arm,selected]
        }),
    );
    nested.platform = None;
    let opaque = block(path, "application/vnd.in-toto+json", b"attestation");
    let empty = block(path, "application/vnd.oci.empty.v1+json", b"{}");
    let mut attest = document(
        path,
        media_type::OCI_MANIFEST,
        json!({
            "schemaVersion":2,"mediaType":media_type::OCI_MANIFEST,"config":empty,"layers":[opaque],
            "subject":selected,"artifactType":"application/vnd.in-toto+json"
        }),
    );
    attest.platform = Some(serde_json::from_value(
        json!({"architecture":"unknown","os":"unknown"}),
    )?);
    let root = document(
        path,
        media_type::DOCKER_MANIFEST_LIST,
        json!({
            "schemaVersion":2,"mediaType":media_type::DOCKER_MANIFEST_LIST,"manifests":[nested,attest]
        }),
    );
    fs::write(path.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#)?;
    fs::write(
        path.join("index.json"),
        json!({"schemaVersion":2,"manifests":[root]}).to_string(),
    )?;
    Ok((root, selected, attest))
}

struct Login;
impl Credentials for Login {
    fn get(
        &self,
        _registry: &str,
    ) -> Result<Option<Credential>, covalence_cas_oci_registry::Error> {
        Ok(Some(Credential::Basic {
            username: "fixture".into(),
            password: "test-password".into(),
        }))
    }
}

#[test]
fn docker_reference_normalization() -> Result<(), BoxError> {
    for (given, normalized, api) in [
        (
            "python:3.13",
            "docker.io/library/python:3.13",
            "registry-1.docker.io",
        ),
        (
            "myorg/app:v1",
            "docker.io/myorg/app:v1",
            "registry-1.docker.io",
        ),
        (
            "index.docker.io/python",
            "docker.io/library/python:latest",
            "registry-1.docker.io",
        ),
        ("example.com/app", "example.com/app:latest", "example.com"),
        ("[::1]:5000/app", "[::1]:5000/app:latest", "[::1]:5000"),
    ] {
        let reference: RegistryReference = given.parse()?;
        assert_eq!(reference.to_string(), normalized);
        assert_eq!(reference.api_host(), api);
    }
    let digest = Digest::sha256(b"pin");
    let reference = format!("localhost:5000/repo:ignored@{digest}").parse::<RegistryReference>()?;
    assert_eq!(
        reference.to_string(),
        format!("localhost:5000/repo@{digest}")
    );
    assert!(
        "https://example.com/repo"
            .parse::<RegistryReference>()
            .is_err()
    );
    assert!(
        "host.example/user%2frepo"
            .parse::<RegistryReference>()
            .is_err()
    );
    Ok(())
}

#[test]
fn push_pull_layout_referrers_and_project_with_bearer_exchange() -> Result<(), BoxError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let host = listener.local_addr()?;
    let realm = format!("http://{host}/token");
    let issuer = TokenIssuer::new(
        b"token-issuer-test-key-at-least-32-bytes",
        &realm,
        "registry-fixture",
    )?
    .with_login(
        Basic::new("fixture", "test-password"),
        vec!["repository:images/demo:pull,push".into()],
    )?;
    let registry = Arc::new(RegistryServer::memory(Auth::Bearer(issuer))?);
    runtime.spawn(registry.serve(listener));
    let reference: RegistryReference = format!("{host}/images/demo:full").parse()?;
    let client = Registry::new(
        RegistryConfig::default().insecure_http(true).trust_realm(
            reference.registry(),
            &realm,
            "registry-fixture",
        )?,
        Arc::new(Login),
    );
    let fixture = tempfile::tempdir()?;
    let source_dir = fixture.path().join("source");
    let (root, selected, attest) = test_layout(&source_dir)?;
    let platform = "linux/amd64".parse()?;
    let cas = Arc::new(SqliteCas::open_in_memory()?);
    let mut layout = Layout::open(&source_dir)?;
    let selected_only = import_from(
        cas.clone(),
        &root,
        &platform,
        Closure::Selected,
        &mut layout,
        Limits::default(),
    )?;
    assert_eq!(selected_only.manifest().digest, selected.digest);
    assert!(selected_only.native_cid(&attest.digest).is_none());
    assert!(
        selected_only
            .referenced_descriptors()
            .any(|descriptor| descriptor.digest == attest.digest)
    );
    assert!(!selected_only.has_complete_closure());
    assert!(
        client
            .push(&selected_only, &reference, PushScope::WholeIndex)
            .is_err()
    );
    let whole = import_from(
        cas.clone(),
        &root,
        &platform,
        Closure::AllPlatforms,
        &mut layout,
        Limits::default(),
    )?;
    assert!(whole.native_cid(&attest.digest).is_some());
    assert!(whole.has_complete_closure());
    let arm = import_from(
        cas,
        &root,
        &"linux/arm64/v8".parse()?,
        Closure::Selected,
        &mut layout,
        Limits::default(),
    )?;
    assert_eq!(arm.platform().architecture, "arm64");
    assert_eq!(
        client
            .push(&whole, &reference, PushScope::WholeIndex)?
            .digest,
        root.digest
    );
    assert_eq!(client.resolve(&reference)?.digest, root.digest);
    let pulled = client.pull(
        Arc::new(SqliteCas::open_in_memory()?),
        &reference,
        &platform,
        Closure::AllPlatforms,
        Limits::default(),
    )?;
    assert_eq!(pulled.rootfs().root(), whole.rootfs().root());
    assert_eq!(pulled.manifest().digest, selected.digest);
    assert_eq!(pulled.blob(&root.digest)?, layout.read(&root)?);
    assert_eq!(pulled.blob(&selected.digest)?, layout.read(&selected)?);
    assert_eq!(pulled.blob(&attest.digest)?, layout.read(&attest)?);
    assert_eq!(
        client
            .referrers(
                &reference,
                &selected.digest,
                Some("application/vnd.in-toto+json")
            )?
            .iter()
            .map(|desc| &desc.digest)
            .collect::<Vec<_>>(),
        [&attest.digest]
    );
    assert!(client.referrers(&reference, &root.digest, None)?.is_empty());

    let exported = fixture.path().join("exported");
    Layout::write(&exported, &pulled, PushScope::WholeIndex)?;
    let exported = Layout::open(exported)?;
    assert_eq!(exported.roots()[0].digest, root.digest);
    for descriptor in pulled.verified_descriptors() {
        assert_eq!(exported.read(descriptor)?, layout.read(descriptor)?);
    }
    let single: RegistryReference = format!("{host}/images/demo:single").parse()?;
    assert_eq!(
        client
            .push(&pulled, &single, PushScope::SelectedManifest)?
            .digest,
        selected.digest
    );
    assert_eq!(client.resolve(&single)?.digest, selected.digest);

    #[cfg(unix)]
    {
        let auth_dir = fixture.path().join("docker");
        fs::create_dir(&auth_dir)?;
        fs::write(
            auth_dir.join("config.json"),
            json!({
                "auths":{host.to_string():{"auth":"Zml4dHVyZTp0ZXN0LXBhc3N3b3Jk"}}
            })
            .to_string(),
        )?;
        let cas = fixture.path().join("cli-cas");
        let cli = env!("CARGO_BIN_EXE_covalence-oci");
        let output = Command::new(cli)
            .env("DOCKER_CONFIG", &auth_dir)
            .args([
                "pull-referrers",
                "--ref",
                &format!("{host}/images/demo@{}", selected.digest),
                "--insecure-http",
                "--token-realm",
                &realm,
                "--token-service",
                "registry-fixture",
            ])
            .arg("--cas")
            .arg(&cas)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["referrers"][0]["digest"], attest.digest.as_str());
        assert_eq!(report["referrers"][0]["complete"], true);

        let output = Command::new(cli)
            .env("DOCKER_CONFIG", &auth_dir)
            .args([
                "pull",
                "--ref",
                &reference.to_string(),
                "--insecure-http",
                "--token-realm",
                &realm,
                "--token-service",
                "registry-fixture",
                "--closure",
                "all",
            ])
            .arg("--cas")
            .arg(&cas)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let summary: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(summary["manifest_digest"], selected.digest.as_str());
        assert_eq!(summary["rootfs_cid"], pulled.rootfs().root().to_string());
        let db = covalence_lib_sqlite::Connection::open(cas.join("images.db"))?;
        let catalog_root: String =
            db.query_one_with("SELECT root FROM rosetta WHERE id=0", (), |row| {
                row.column(0)
            })?;
        let catalog = covalence_cas_oci::Rosetta::open(
            Arc::new(SqliteCas::open(cas.join("cas.db"))?),
            catalog_root.parse()?,
        );
        let entry = catalog
            .info(&selected.digest)?
            .expect("verified manifest is cataloged");
        assert_eq!(
            entry.evidence,
            covalence_cas_oci::Evidence::Imported {
                from: format!("{host}/images/demo@{}", pulled.index().digest),
            }
        );
        assert_eq!(
            summary["verified_blob_count"],
            pulled.verified_descriptors().count()
        );
        let catalog_root = catalog_root.parse()?;
        let served = RegistryServer::open(&cas, Auth::Anonymous)?;
        let repo = "imported/demo".parse()?;
        served.admit_imported(&repo, &root.digest, catalog_root)?;
        // The artifact can also be admitted alone while its subject is absent.
        let isolated = "imported/referrer".parse()?;
        served.admit_imported(&isolated, &attest.digest, catalog_root)?;
        let serving_db = covalence_lib_sqlite::Connection::open(cas.join("refs.db"))?;
        let serving_root: String =
            serving_db.query_one_with("SELECT root FROM rosetta WHERE id=0", (), |row| {
                row.column(0)
            })?;
        let serving_map = covalence_cas_oci::Rosetta::open(
            Arc::new(SqliteCas::open(cas.join("cas.db"))?),
            serving_root.parse()?,
        );
        assert_eq!(
            serving_map.info(&selected.digest)?.unwrap().evidence,
            entry.evidence
        );
        assert_eq!(
            serving_map.info(&attest.digest)?.unwrap().evidence,
            covalence_cas_oci::Evidence::Imported {
                from: format!("{host}/images/demo@{}", attest.digest),
            }
        );
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let origin = listener.local_addr()?;
        runtime.spawn(Arc::new(served).serve(listener));
        let local = Registry::new(
            RegistryConfig::default().insecure_http(true),
            Arc::new(Anonymous),
        );
        let re_served: RegistryReference = format!("{origin}/{repo}@{}", root.digest).parse()?;
        let imported = local.pull(
            Arc::new(SqliteCas::open_in_memory()?),
            &re_served,
            &platform,
            Closure::AllPlatforms,
            Limits::default(),
        )?;
        assert_eq!(imported.rootfs().root(), pulled.rootfs().root());
        for desc in pulled.verified_descriptors() {
            assert_eq!(imported.blob(&desc.digest)?, pulled.blob(&desc.digest)?);
        }
        let referrer: RegistryReference =
            format!("{origin}/{isolated}@{}", attest.digest).parse()?;
        let referrers = local.referrers(&referrer, &selected.digest, None)?;
        assert_eq!(referrers.len(), 1);
        let artifact = local.pull_artifact(
            Arc::new(SqliteCas::open_in_memory()?),
            &referrer,
            &referrers[0],
            &selected.digest,
            Limits::default(),
        )?;
        assert_eq!(artifact.blob(&attest.digest)?, layout.read(&attest)?);
        let second: RegistryReference = format!("{origin}/imported/artifact-copy:copy").parse()?;
        assert_eq!(
            local.push_artifact(&artifact, &second)?.digest,
            attest.digest
        );
        assert!(
            local
                .pull_artifact(
                    Arc::new(SqliteCas::open_in_memory()?),
                    &referrer,
                    &referrers[0],
                    &Digest::sha256(b"wrong subject"),
                    Limits::default()
                )
                .is_err()
        );
        let out = fixture.path().join("rootfs");
        let output = Command::new(cli)
            .arg("project")
            .arg("--cas")
            .arg(&cas)
            .args(["--manifest", selected.digest.as_str()])
            .arg("--out")
            .arg(&out)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(out.join("hello"))?, b"verified image bytes\n");
    }
    Ok(())
}

#[test]
fn malformed_diffid_is_rejected_before_an_image_is_published() -> Result<(), BoxError> {
    let dir = tempfile::tempdir()?;
    let mut tar = Builder::new(Vec::new());
    tar.finish()?;
    let layer = block(dir.path(), media_type::OCI_LAYER, &tar.into_inner()?);
    let config = document(
        dir.path(),
        media_type::OCI_CONFIG,
        json!({
            "architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[Digest::sha256(b"wrong")]}
        }),
    );
    let root = document(
        dir.path(),
        media_type::OCI_MANIFEST,
        json!({
            "schemaVersion":2,"mediaType":media_type::OCI_MANIFEST,"config":config,"layers":[layer]
        }),
    );
    fs::write(
        dir.path().join("oci-layout"),
        r#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    fs::write(
        dir.path().join("index.json"),
        json!({"schemaVersion":2,"manifests":[root]}).to_string(),
    )?;
    let mut layout = Layout::open(dir.path())?;
    let result = import_from(
        Arc::new(SqliteCas::open_in_memory()?),
        &root,
        &"linux/amd64".parse()?,
        Closure::Selected,
        &mut layout,
        Limits::default(),
    );
    assert!(matches!(
        result,
        Err(ImageError::Projection {
            source: covalence_cas_oci::Error::DiffId
        })
    ));
    Ok(())
}

#[test]
fn basic_auth_is_accepted_on_loopback() -> Result<(), BoxError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let reference: RegistryReference = format!("{}/demo:latest", listener.local_addr()?).parse()?;
    runtime.spawn(
        Arc::new(RegistryServer::memory(Auth::Basic(Basic::new(
            "fixture",
            "test-password",
        )))?)
        .serve(listener),
    );
    let config = RegistryConfig::default().insecure_http(true);
    let client = Registry::new(config.clone(), Arc::new(Login));
    assert!(matches!(
        client.resolve(&reference),
        Err(covalence_cas_oci_registry::Error::Status { status: 404, .. })
    ));
    let client = Registry::new(config, Arc::new(Anonymous));
    assert!(matches!(
        client.resolve(&reference),
        Err(covalence_cas_oci_registry::Error::Unauthorized)
    ));
    Ok(())
}

#[test]
fn unavailable_unselected_payload_leaves_an_incomplete_closure() -> Result<(), BoxError> {
    let dir = tempfile::tempdir()?;
    let (root, selected, _) = test_layout(dir.path())?;
    let missing = Digest::sha256(b"attestation");
    fs::remove_file(dir.path().join("blobs/sha256").join(missing.encoded()))?;
    let cas = Arc::new(SqliteCas::open_in_memory()?);
    let mut layout = Layout::open(dir.path())?;
    let image = import_from(
        cas.clone(),
        &root,
        &"linux/amd64".parse()?,
        Closure::AllPlatforms,
        &mut layout,
        Limits::default(),
    )?;
    assert_eq!(image.manifest().digest, selected.digest);
    assert!(!image.has_complete_closure());
    assert!(
        image
            .referenced_descriptors()
            .any(|descriptor| descriptor.digest == missing)
    );
    let reopened = covalence_cas_oci::Image::open(cas, image.record(), Limits::default())?;
    assert_eq!(reopened.rootfs().root(), image.rootfs().root());
    assert!(!reopened.has_complete_closure());
    assert!(Layout::write(dir.path().join("whole"), &reopened, PushScope::WholeIndex).is_err());
    Layout::write(
        dir.path().join("selected"),
        &reopened,
        PushScope::SelectedManifest,
    )?;
    Ok(())
}

#[test]
fn identical_matching_descriptors_are_aliases() -> Result<(), BoxError> {
    let dir = tempfile::tempdir()?;
    let (_, selected, _) = test_layout(dir.path())?;
    let mut alias = selected.clone();
    alias
        .annotations
        .insert("example.alias".into(), "yes".into());
    let root = document(
        dir.path(),
        media_type::OCI_INDEX,
        json!({
            "schemaVersion":2, "manifests":[selected,alias],
        }),
    );
    let hints = "linux/amd64".parse()?;
    let mut layout = Layout::open(dir.path())?;
    for closure in [Closure::Selected, Closure::AllPlatforms] {
        let cas = Arc::new(SqliteCas::open_in_memory()?);
        let image = import_from(
            cas.clone(),
            &root,
            &hints,
            closure,
            &mut layout,
            Limits::default(),
        )?;
        assert_eq!(image.manifest(), &selected);
        assert_eq!(
            covalence_cas_oci::Image::open(cas, image.record(), Limits::default())?
                .rootfs()
                .root(),
            image.rootfs().root()
        );
    }
    Ok(())
}

#[test]
fn missing_unselected_documents_and_config_leave_referenced_edges() -> Result<(), BoxError> {
    let dir = tempfile::tempdir()?;
    let (original, selected, missing_manifest) = test_layout(dir.path())?;
    let mut layout = Layout::open(dir.path())?;
    let original = covalence_oci_spec::Index::from_json(&layout.read(&original)?)?;
    let nested = covalence_oci_spec::Index::from_json(&layout.read(&original.manifests[0])?)?;
    let arm = &nested.manifests[0];
    let missing_config = covalence_oci_spec::Manifest::from_json(&layout.read(arm)?)?.config;
    let mut missing_index = document(
        dir.path(),
        media_type::OCI_INDEX,
        json!({
            "schemaVersion":2, "manifests":[arm],
        }),
    );
    missing_index.platform = Some(serde_json::from_value(
        json!({"os":"linux","architecture":"arm64"}),
    )?);
    let root = document(
        dir.path(),
        media_type::OCI_INDEX,
        json!({
            "schemaVersion":2, "manifests":[selected, arm, missing_index, missing_manifest],
        }),
    );
    for absent in [&missing_index, &missing_manifest, &missing_config] {
        fs::remove_file(
            dir.path()
                .join("blobs/sha256")
                .join(absent.digest.encoded()),
        )?;
    }
    let cas = Arc::new(SqliteCas::open_in_memory()?);
    let image = import_from(
        cas.clone(),
        &root,
        &"linux/amd64".parse()?,
        Closure::AllPlatforms,
        &mut layout,
        Limits::default(),
    )?;
    for absent in [&missing_index, &missing_manifest, &missing_config] {
        assert!(
            image
                .referenced_descriptors()
                .any(|desc| desc.digest == absent.digest)
        );
    }
    assert!(!image.has_complete_closure());
    assert!(
        !covalence_cas_oci::Image::open(cas, image.record(), Limits::default())?
            .has_complete_closure()
    );
    // Availability handling must not convert matching-length bad bytes into a reference.
    fs::write(
        dir.path()
            .join("blobs/sha256")
            .join(missing_config.digest.encoded()),
        vec![b'!'; missing_config.size as usize],
    )?;
    assert!(matches!(
        import_from(
            Arc::new(SqliteCas::open_in_memory()?),
            &root,
            &"linux/amd64".parse()?,
            Closure::AllPlatforms,
            &mut layout,
            Limits::default()
        ),
        Err(ImageError::Transfer { .. })
    ));
    Ok(())
}
