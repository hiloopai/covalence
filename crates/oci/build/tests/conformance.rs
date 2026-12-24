//! One suite for every builder: what a caller may rely on without knowing
//! which builder it has.
//!
//! A new builder needs one more test at the end of this file. The one with a
//! real daemon is ignored by default and reads `COVALENCE_TEST_BUILDKIT`, the
//! daemon's address.
#![cfg(all(feature = "buildkit", unix))]

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use covalence_cas_oci_serve::{Auth, RegistryServer};
use covalence_cas_refs::{MemoryRefs, Refs as _};
use covalence_cas_trait::Cas;
use covalence_oci_build::{
    Build, BuildKit, Builds, RecipeRef, Record as _,
    builder::{Builder, Capabilities, Error, Requirement, async_trait, load},
};
use covalence_oci_spec::media_type;
use tokio::{net::TcpListener, sync::Barrier};

mod common;

use common::{Fixture, TIME, daemon, digest};

const VERSION: &str = "v0.35.2";
const GOOD: &str = "FROM scratch\nCOPY hello /hello\n";
const BROKEN: &str = "FROM scratch\nNONSENSE\n";

/// Counts builds, and passes them on.
struct Counted<B> {
    inner: B,
    builds: AtomicUsize,
}

impl<B> Counted<B> {
    fn new(inner: B) -> Self {
        let builds = AtomicUsize::new(0);
        Self { inner, builds }
    }

    fn take(&self) -> usize {
        self.builds.swap(0, Ordering::SeqCst)
    }
}

#[async_trait]
impl<B: Builder> Builder for Counted<B> {
    async fn capabilities(&self) -> Result<Capabilities, Error> {
        self.inner.capabilities().await
    }

    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        self.inner.build(store, recipe).await
    }
}

async fn suite(builder: impl Builder) {
    let builder = Counted::new(builder);
    let has = builder.capabilities().await.unwrap();
    let fixture = Fixture::new(&has.buildkit_version);
    let refs = Arc::new(MemoryRefs::default());
    let builds = Builds::new(fixture.store.clone(), refs.clone(), "images/");

    // A recipe has no build, then one that never changes.
    let good = fixture.recipe(GOOD);
    let recipe = fixture.store(&good);
    assert_eq!(builds.find(recipe).await.unwrap(), None);
    let build = builds.ensure(recipe, &builder).await.unwrap();
    assert_eq!(build.recipe, recipe);
    assert!(media_type::MANIFESTS.contains(&build.media_type.as_str()));
    assert_eq!(builds.ensure(recipe, &builder).await.unwrap(), build);
    assert_eq!(builds.find(recipe).await.unwrap(), Some(build.clone()));
    assert_eq!(builder.take(), 1);
    // Rust and Python find each other's builds by this name.
    let head = refs.get(&format!("images/{recipe}")).unwrap().unwrap();
    assert_eq!(head.root, build.link().unwrap().link());

    // Another prefix shares nothing, and building again is safe.
    let others = Builds::new(fixture.store.clone(), refs, "others/");
    assert_eq!(others.find(recipe).await.unwrap(), None);
    let again = others.ensure(recipe, &builder).await.unwrap();
    assert_eq!(again.image.repository(), build.image.repository());
    assert_eq!(builder.take(), 1);

    // A changed input is another recipe.
    let mut changed = good.clone();
    changed.build_args.insert("DAY".into(), "2026-01-01".into());
    let changed = fixture.store(&changed);
    assert_eq!(builds.find(changed).await.unwrap(), None);

    // A builder names every requirement that it does not have.
    let mut foreign = good.clone();
    foreign.builder.buildkit_version = "v0.0.1".into();
    foreign.platform.architecture = "pdp11".into();
    foreign.secret_ids = vec!["absent".into()];
    let error = builds.ensure(fixture.store(&foreign), &builder).await;
    let error = error.unwrap_err();
    assert!(error.is_refusal());
    let Error::Unsupported { requirements } = error else {
        panic!("{error}")
    };
    assert_eq!(
        requirements,
        [
            Requirement::BuildkitVersion("v0.0.1".into()),
            Requirement::Platform("linux/pdp11".into()),
            Requirement::Secret("absent".into()),
        ]
        .into()
    );

    // A failed build says why and leaves nothing, so the next call builds.
    let broken = fixture.store(&fixture.recipe(BROKEN));
    builder.take();
    for _ in 0..2 {
        let error = builds.ensure(broken, &builder).await.unwrap_err();
        assert!(!error.is_refusal());
        let Error::Failed { log } = error else {
            panic!("{error}")
        };
        assert!(log.contains("NONSENSE"), "{log}");
        assert_eq!(builds.find(broken).await.unwrap(), None);
    }
    assert_eq!(builder.take(), 2);

    // A store without the recipe can still get it.
    let elsewhere = Fixture::new("v0.0.0").store;
    let error = builder.build(elsewhere, recipe).await.unwrap_err();
    assert!(matches!(error, Error::Unavailable { .. }), "{error}");
}

/// Makes up an image. No two builds give the same one.
#[derive(Default)]
struct Memory(AtomicUsize);

#[async_trait]
impl Builder for Memory {
    async fn capabilities(&self) -> Result<Capabilities, Error> {
        Ok(Capabilities {
            buildkit_version: VERSION.into(),
            platforms: ["linux/amd64".into()].into(),
            ..Default::default()
        })
    }

    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error> {
        let inputs = load(store, recipe).await?;
        self.capabilities().await?.check(&inputs)?;
        if inputs.dockerfile.ends_with(b"NONSENSE\n") {
            let log = "unknown instruction: NONSENSE".into();
            return Err(Error::Failed { log });
        }
        let count = self.0.fetch_add(1, Ordering::SeqCst);
        let digest = digest(&format!("{recipe} {count}"));
        Ok(Build {
            recipe,
            image: format!("registry.example/app@{digest}").parse().unwrap(),
            media_type: media_type::OCI_MANIFEST.into(),
            size: 1,
        })
    }
}

/// A `buildctl` that reads what it was given and builds nothing.
fn scripted(directory: &Path) -> BuildKit {
    let program = directory.join("buildctl");
    let manifest = media_type::OCI_MANIFEST;
    let digest = digest("a manifest");
    fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
test "$1 $2" = "--addr tcp://builder.example:1234"
shift 2
case "$1" in
debug)
    echo '[{{"platforms":[{{"os":"linux","architecture":"amd64"}}],"buildkitVersion":{{"version":"{VERSION}"}}}}]'
    ;;
build)
    test "$(cat context/hello)" = hello
    if grep -q NONSENSE dockerfile/Dockerfile; then
        echo '#1 [internal] load build definition from Dockerfile' >&2
        echo 'error: failed to solve: dockerfile parse error on line 2: unknown instruction: NONSENSE' >&2
        exit 1
    fi
    echo '{{"containerimage.descriptor":{{"mediaType":"{manifest}","digest":"{digest}","size":1}}}}' >metadata.json
    ;;
esac
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let builder = BuildKit::new("tcp://builder.example:1234", "registry.example/app", TIME);
    builder.unwrap().with_program(program).unwrap()
}

#[tokio::test]
async fn memory() {
    suite(Memory::default()).await;
}

#[tokio::test]
async fn buildkit_with_a_scripted_client() {
    let directory = tempfile::tempdir().unwrap();
    suite(scripted(directory.path())).await;
}

#[tokio::test]
#[ignore = "needs a BuildKit daemon"]
async fn buildkit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let repository = format!("{}/app", listener.local_addr().unwrap());
    let registry = RegistryServer::memory(Auth::Anonymous).unwrap();
    tokio::spawn(Arc::new(registry).serve(listener));
    suite(daemon(&repository)).await;
}

/// Holds each build until both callers are building.
struct Together(Memory, Barrier);

#[async_trait]
impl Builder for Together {
    async fn capabilities(&self) -> Result<Capabilities, Error> {
        self.0.capabilities().await
    }

    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error> {
        self.1.wait().await;
        self.0.build(store, recipe).await
    }
}

#[tokio::test]
async fn callers_that_race_get_one_build() {
    let fixture = Fixture::new(VERSION);
    let recipe = fixture.store(&fixture.recipe(GOOD));
    let refs = Arc::new(MemoryRefs::default());
    let builds = Builds::new(fixture.store.clone(), refs, "");
    let builder = Together(Memory::default(), Barrier::new(2));
    let (first, second) = tokio::join!(
        builds.ensure(recipe, &builder),
        builds.ensure(recipe, &builder)
    );
    assert_eq!(first.unwrap(), second.unwrap());
    assert_eq!(builder.0.0.load(Ordering::SeqCst), 2);
}

/// Returns the build of another recipe.
struct Wrong(Build);

#[async_trait]
impl Builder for Wrong {
    async fn capabilities(&self) -> Result<Capabilities, Error> {
        Ok(Capabilities::default())
    }

    async fn build(&self, _: Arc<dyn Cas>, _: RecipeRef) -> Result<Build, Error> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn a_build_of_another_recipe_is_not_kept() {
    let fixture = Fixture::new(VERSION);
    let recipe = fixture.store(&fixture.recipe(GOOD));
    let other = fixture.store(&fixture.recipe("FROM scratch\n"));
    let refs = Arc::new(MemoryRefs::default());
    let builds = Builds::new(fixture.store.clone(), refs, "");
    let build = builds.ensure(other, &Memory::default()).await.unwrap();
    builds.ensure(recipe, &Wrong(build)).await.unwrap_err();
    assert_eq!(builds.find(recipe).await.unwrap(), None);
}
