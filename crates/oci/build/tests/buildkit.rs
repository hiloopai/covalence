//! What BuildKit is asked to do, and what it does.
#![cfg(all(feature = "buildkit", unix))]

use std::{fs, os::unix::fs::PermissionsExt as _, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Closure, Limits, Source as _};
use covalence_cas_oci_registry::{Anonymous, Registry, RegistryConfig, RegistryReference};
use covalence_cas_oci_serve::{Auth, RegistryServer};
use covalence_cas_trait::Cas;
use covalence_cas_vfs::Path;
use covalence_lib_data::Bytes;
use covalence_oci_build::{
    BuildKit,
    builder::{Builder, Error, Requirement},
};
use covalence_oci_spec::{Descriptor, PlatformSelector};
use tokio::{net::TcpListener, runtime::Runtime};

mod common;

use common::{Fixture, TIME, daemon};

const VERSION: &str = "v0.35.2";

#[test]
fn arguments_say_everything_that_a_recipe_declares() {
    let fixture = Fixture::new(VERSION);
    let mut recipe = fixture.recipe("FROM scratch\n");
    recipe.build_args.insert("LIST".into(), "a,b=c".into());
    recipe.secret_ids = vec!["npm".into()];
    let builder = BuildKit::new("tcp://builder.example:1234", "ghcr.io/acme/app", TIME)
        .unwrap()
        .grant_secret("npm", "hunter2");
    assert_eq!(
        builder.arguments(&recipe),
        [
            "build",
            "--progress=plain",
            "--local=context=context",
            "--local=dockerfile=dockerfile",
            "--frontend=gateway.v0",
            "--opt=source=docker.io/docker/dockerfile@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183",
            "--opt=platform=linux/amd64",
            "--opt=build-arg:LIST=a,b=c",
            "--opt=build-arg:SOURCE_DATE_EPOCH=1700000000",
            "--secret=id=npm,src=secret-npm",
            "--output=type=image,name=ghcr.io/acme/app,push=true,push-by-digest=true,\
             registry.insecure=false,oci-mediatypes=true,compatibility-version=30,\
             compression=gzip,compression-level=6,force-compression=true,rewrite-timestamp=true",
            "--metadata-file=metadata.json",
        ]
    );
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let builder = |address, repository| BuildKit::new(address, repository, TIME);
    assert!(builder("builder.example", "ghcr.io/acme/app").is_err());
    assert!(builder("tcp://builder.example:1234", "ghcr.io/acme/app:v1").is_err());
    let builder = builder("tcp://builder.example:1234", "ghcr.io/acme/app").unwrap();
    assert!(builder.clone().with_tls("certificates").is_err());
    assert!(builder.with_program("buildctl").is_err());
}

#[test]
fn package_snapshots_are_refused() {
    let fixture = Fixture::new(VERSION);
    let mut recipe = fixture.recipe("FROM scratch\n");
    let snapshot = serde_json::from_value(serde_json::json!({
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "digest": common::digest("a snapshot"),
        "size": 10,
    }));
    recipe.package_snapshots = vec![("packages".into(), snapshot.unwrap())];
    let has = covalence_oci_build::builder::Capabilities {
        buildkit_version: VERSION.into(),
        platforms: ["linux/amd64".into()].into(),
        ..Default::default()
    };
    assert_eq!(has.missing(&recipe), [Requirement::PackageSnapshots].into());
}

#[test]
fn a_daemon_that_does_not_answer_is_unavailable() {
    let fixture = Fixture::new(VERSION);
    let recipe = fixture.store(&fixture.recipe("FROM scratch\n"));
    let builder = BuildKit::new("tcp://127.0.0.1:1", "registry.example/app", TIME).unwrap();
    let built = builder.build(fixture.store, recipe);
    let error = Runtime::new().unwrap().block_on(built).unwrap_err();
    assert!(matches!(error, Error::Unavailable { .. }), "{error}");
}

/// Read a base image's manifest from its registry.
fn base(image: &str) -> (Descriptor, Bytes) {
    let registry = Registry::new(RegistryConfig::default(), Arc::new(Anonymous));
    let reference: RegistryReference = image.parse().unwrap();
    let base = registry.resolve(&reference).unwrap();
    let mut bytes = Vec::new();
    let mut source = registry.source(&reference);
    std::io::copy(&mut source.open(&base).unwrap(), &mut bytes).unwrap();
    drop(source);
    (base, bytes.into())
}

/// From a directory to an image in a CAS: build, push to a registry on one
/// store, pull into another, and read the files.
#[test]
#[ignore = "needs a BuildKit daemon"]
fn a_recipe_becomes_files_in_a_cas() {
    const ALPINE: &str =
        "alpine@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f";
    // A value with every character that some part of the way could read.
    const ODD: &str = "a, b=\"c\"\n--opt=x '$HOME' \\ é";

    let runtime = Runtime::new().unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let origin = listener.local_addr().unwrap();
    let registry = RegistryServer::memory(Auth::Anonymous).unwrap();
    runtime.spawn(Arc::new(registry).serve(listener));
    let builder = daemon(&format!("{origin}/acme/app")).grant_secret("token", "hunter2");
    let has = runtime.block_on(builder.capabilities()).unwrap();

    let fixture = Fixture::new(&has.buildkit_version);
    let file = |name: &str, text: &str| fs::write(fixture.context.path().join(name), text).unwrap();
    // This context was stored with another ignore file, so BuildKit must not
    // apply this one.
    file(".dockerignore", "hello\n");
    file("run", "#!/bin/sh\n");
    let mode = fs::Permissions::from_mode(0o750);
    fs::set_permissions(fixture.context.path().join("run"), mode).unwrap();

    let (descriptor, manifest) = base(ALPINE);
    let build = |command: &str| {
        let mut recipe = fixture.recipe(&format!(
            "FROM {ALPINE}\nARG ODD\nCOPY . /app/\nRUN --mount=type=secret,id=token,required=true {command}\n"
        ));
        recipe.context = fixture.context("other.dockerignore");
        recipe.bases = vec![(ALPINE.into(), descriptor.clone())];
        recipe.build_args.insert("ODD".into(), ODD.into());
        recipe.secret_ids = vec!["token".into()];
        let recipe = fixture.store_with(&recipe, |_| Some(manifest.clone()));
        runtime.block_on(builder.build(fixture.store.clone(), recipe))
    };

    let image =
        build("printf %s \"$ODD\" >/app/odd && wc -c </run/secrets/token >/app/secret-size");
    let image = image.unwrap().image;
    let store: Arc<dyn Cas> = Arc::new(MemoryCas::default());
    let local = RegistryConfig::default().insecure_http(true);
    let pulled = Registry::new(local, Arc::new(Anonymous)).pull(
        store,
        &image.clone().into(),
        &"linux/amd64".parse::<PlatformSelector>().unwrap(),
        Closure::Selected,
        Limits::default(),
    );
    let pulled = pulled.unwrap();
    let files = pulled.rootfs();
    let path = |text: &str| Path::parse(text).unwrap();
    let read = |name: &str| files.tree().read(&path(name)).unwrap();
    assert_eq!(read("app/hello"), b"hello\n"[..]);
    assert_eq!(read("app/odd"), ODD.as_bytes());
    assert_eq!(read("app/secret-size"), b"7\n"[..]);
    let run = files.metadata(&path("app/run")).unwrap().unwrap();
    assert_eq!((run.uid, run.gid, run.mode), (0, 0, 0o750));

    let error = build("echo said >&2; exit 3").unwrap_err();
    let Error::Failed { log } = error else {
        panic!("{error}")
    };
    assert!(
        log.contains("said") && log.ends_with("exit code: 3"),
        "{log}"
    );
}
