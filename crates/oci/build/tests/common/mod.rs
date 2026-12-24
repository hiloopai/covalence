//! Stored recipes for tests. Not every test file uses all of this.
#![allow(dead_code)]

use std::{collections::BTreeMap, env, sync::Arc, time::Duration};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{
    Builder as Pins, PinnedSerialization, Recipe, hash_reproducible_build_context,
    ingest_recipe_with,
};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;
use covalence_oci_build::{BuildKit, RecipeRef};
use covalence_oci_spec::{Descriptor, Digest};

/// docker/dockerfile 1.29.
const FRONTEND: &str = "sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183";

const EPOCH: u64 = 1_700_000_000;

/// How long one build of a test may take.
pub const TIME: Duration = Duration::from_secs(300);

/// The daemon that `COVALENCE_TEST_BUILDKIT` names.
pub fn daemon(repository: &str) -> BuildKit {
    let address = env::var("COVALENCE_TEST_BUILDKIT").expect("set COVALENCE_TEST_BUILDKIT");
    let builder = BuildKit::new(&address, repository, TIME).unwrap();
    builder.with_insecure_registry()
}

/// A store with the files of a context.
pub struct Fixture {
    pub store: Arc<dyn Cas>,
    pub context: tempfile::TempDir,
    /// The BuildKit version that recipes name.
    pub version: String,
}

impl Fixture {
    pub fn new(version: &str) -> Self {
        let context = tempfile::tempdir().unwrap();
        std::fs::write(context.path().join("hello"), "hello\n").unwrap();
        Self {
            store: Arc::new(MemoryCas::default()),
            context,
            version: version.into(),
        }
    }

    /// Store the context without what this ignore file of it names.
    pub fn context(&self, ignore: &str) -> Cid<Bdasl> {
        let path = self.context.path();
        let store = self.store.clone();
        hash_reproducible_build_context(store, path, &path.join(ignore), EPOCH).unwrap()
    }

    /// A recipe with this Dockerfile and no other declared input.
    pub fn recipe(&self, dockerfile: &str) -> Recipe {
        Recipe {
            dockerfile: Bytes::copy_from_slice(dockerfile.as_bytes()),
            context: self.context(".dockerignore"),
            bases: Vec::new(),
            package_snapshots: Vec::new(),
            builder: Pins {
                buildkit_version: self.version.clone(),
                frontend_digest: FRONTEND.parse().unwrap(),
                serialization: PinnedSerialization::default(),
            },
            platform: serde_json::from_value(
                serde_json::json!({"os": "linux", "architecture": "amd64"}),
            )
            .unwrap(),
            build_args: BTreeMap::new(),
            secret_ids: Vec::new(),
            source_date_epoch: EPOCH,
        }
    }

    pub fn store(&self, recipe: &Recipe) -> RecipeRef {
        self.store_with(recipe, |_| None)
    }

    /// Store a recipe whose bases have these manifests.
    pub fn store_with(
        &self,
        recipe: &Recipe,
        base: impl Fn(&Descriptor) -> Option<Bytes>,
    ) -> RecipeRef {
        let recipe = ingest_recipe_with(self.store.clone(), recipe, |base_| Ok(base(base_)));
        RecipeRef::new(recipe.unwrap()).unwrap()
    }
}

pub fn digest(text: &str) -> Digest {
    Digest::sha256(text.as_bytes())
}
