use std::sync::Arc;

use covalence_cas_client::record::{Error as RecordError, Record};
use covalence_cas_refs::{Error as RefError, Refs};
use covalence_cas_trait::{Cas, PutDrisl as _};

use crate::{
    Build, BuildRef, RecipeRef,
    builder::{Builder, Error, blocking},
};

/// Builds each recipe once, and remembers the image.
///
/// There is no state for a build that is running or that failed. A recipe has a
/// build, which never changes, or it has none.
///
/// - The key is the recipe's CID, which covers every declared input. Change an
///   input to build again, for example a build argument that holds a date.
/// - The build of a recipe is the ref `<prefix><recipe CID>`. Give each group of
///   callers that may share images a prefix of its own.
/// - Whoever can write these refs chooses the images that others run.
#[derive(Clone)]
pub struct Builds {
    store: Arc<dyn Cas>,
    refs: Arc<dyn Refs>,
    prefix: String,
}

impl Builds {
    /// Keep records in `store` and name them in `refs`, under `prefix`.
    pub fn new(store: Arc<dyn Cas>, refs: Arc<dyn Refs>, prefix: impl Into<String>) -> Self {
        Self {
            store,
            refs,
            prefix: prefix.into(),
        }
    }

    /// The build of a recipe, or `None` if it has none yet.
    pub async fn find(&self, recipe: RecipeRef) -> Result<Option<Build>, Error> {
        let builds = self.clone();
        blocking(move || {
            let head = builds.refs.get(&builds.name(recipe));
            let head = head.map_err(Error::unavailable)?;
            head.map(|head| builds.load(recipe, head.root.try_into()?))
                .transpose()
        })
        .await
    }

    /// The build of a recipe, made with `builder` if it has none yet.
    ///
    /// Callers that race can each run the builder. The first to finish decides,
    /// and all of them return its build. A build that fails leaves nothing
    /// behind, so the caller decides whether to try again.
    pub async fn ensure(
        &self,
        recipe: RecipeRef,
        builder: &(impl Builder + ?Sized),
    ) -> Result<Build, Error> {
        if let Some(build) = self.find(recipe).await? {
            return Ok(build);
        }
        let build = builder.build(self.store.clone(), recipe).await?;
        let builds = self.clone();
        blocking(move || builds.publish(recipe, build)).await
    }

    fn publish(&self, recipe: RecipeRef, build: Build) -> Result<Build, Error> {
        let build = expect(recipe, build)?;
        let root = self.store.put_bdasl(build.encode()?.into());
        let root = root.map_err(Error::unavailable)?;
        match self.refs.create(&self.name(recipe), root) {
            Ok(_) => Ok(build),
            Err(RefError::Conflict {
                current: Some(first),
            }) => self.load(recipe, first.root.try_into()?),
            Err(error) => Err(Error::unavailable(error)),
        }
    }

    fn load(&self, recipe: RecipeRef, build: BuildRef) -> Result<Build, Error> {
        expect(recipe, Build::load(&*self.store, build)?)
    }

    fn name(&self, recipe: RecipeRef) -> String {
        format!("{}{recipe}", self.prefix)
    }
}

fn expect(recipe: RecipeRef, build: Build) -> Result<Build, Error> {
    if build.recipe == recipe {
        Ok(build)
    } else {
        Err(Error::unavailable(RecordError::Invalid {
            field: "build",
            reason: "it is of another recipe",
        }))
    }
}
