//! The contract every image builder implements.

use std::{collections::BTreeSet, fmt, sync::Arc};

pub use async_trait::async_trait;
use covalence_cas_client::record;
use covalence_cas_oci::{Recipe, RecipeError, load_recipe};
use covalence_cas_trait::Cas;
use covalence_lib_error::{BoxError, snafu::Snafu};
use covalence_oci_spec::PlatformSelector;
use tokio::task;

use crate::{Build, RecipeRef};

/// Something a recipe asks for that a builder may not have.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Requirement {
    /// Use this version of BuildKit.
    BuildkitVersion(String),
    /// Read named package snapshots.
    PackageSnapshots,
    /// Build for this platform.
    Platform(String),
    /// Mount the secret of this ID.
    Secret(String),
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuildkitVersion(version) => write!(f, "BuildKit {version}"),
            Self::PackageSnapshots => f.write_str("package snapshots"),
            Self::Platform(platform) => write!(f, "platform {platform}"),
            Self::Secret(id) => write!(f, "secret {id}"),
        }
    }
}

/// What a builder has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// The BuildKit version, such as `v0.35.2`.
    pub buildkit_version: String,
    /// Whether it can read named package snapshots.
    pub package_snapshots: bool,
    /// The platforms it builds for, as `os/architecture[/variant]`.
    pub platforms: BTreeSet<String>,
    /// The IDs of the secrets it was granted.
    pub secrets: BTreeSet<String>,
}

impl Capabilities {
    /// What the recipe asks for that is missing here.
    pub fn missing(&self, recipe: &Recipe) -> BTreeSet<Requirement> {
        let mut missing = BTreeSet::new();
        if recipe.builder.buildkit_version != self.buildkit_version {
            let version = recipe.builder.buildkit_version.clone();
            missing.insert(Requirement::BuildkitVersion(version));
        }
        if !recipe.package_snapshots.is_empty() && !self.package_snapshots {
            missing.insert(Requirement::PackageSnapshots);
        }
        let platform = PlatformSelector::from(&recipe.platform).to_string();
        if !self.platforms.contains(&platform) {
            missing.insert(Requirement::Platform(platform));
        }
        let secrets = recipe.secret_ids.iter();
        let secrets = secrets.filter(|id| !self.secrets.contains(*id));
        missing.extend(secrets.cloned().map(Requirement::Secret));
        missing
    }

    /// Refuse a recipe that asks for something missing here.
    pub fn check(&self, recipe: &Recipe) -> Result<(), Error> {
        let requirements = self.missing(recipe);
        if requirements.is_empty() {
            Ok(())
        } else {
            Err(Error::Unsupported { requirements })
        }
    }
}

/// Why a build did not return an image.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The builder's own settings cannot be used.
    #[snafu(display("invalid builder settings: {reason}"))]
    Config {
        /// What is wrong.
        reason: &'static str,
    },
    /// The recipe is invalid.
    #[snafu(display("{source}"))]
    Recipe {
        /// What is wrong.
        source: RecipeError,
    },
    /// The recipe asks for things that this builder does not have. Nothing was
    /// built.
    #[snafu(display("the builder does not support {}", list(requirements)))]
    Unsupported {
        /// Each of those things.
        requirements: BTreeSet<Requirement>,
    },
    /// The recipe did not build: it cannot be parsed, or one of its commands
    /// failed. A command that uses the network can succeed another time.
    #[snafu(display("the recipe did not build"))]
    Failed {
        /// The end of the builder's log. It can repeat whatever the commands
        /// printed, so show it only to those who may see the recipe.
        log: String,
    },
    /// The builder or a store failed. The build may have finished, and it is
    /// safe to repeat the call.
    #[snafu(display("image builder unavailable: {source}"))]
    Unavailable {
        /// What failed.
        source: BoxError,
    },
}

fn list(requirements: &BTreeSet<Requirement>) -> String {
    let names: Vec<_> = requirements.iter().map(ToString::to_string).collect();
    names.join(", ")
}

impl Error {
    /// Whether the same call would always fail. Only then give up on it.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Recipe { .. } | Self::Unsupported { .. })
    }

    pub(crate) fn unavailable(source: impl Into<BoxError>) -> Self {
        Self::Unavailable {
            source: source.into(),
        }
    }
}

impl From<RecipeError> for Error {
    fn from(source: RecipeError) -> Self {
        use RecipeError::*;
        match source {
            // The store failed, or does not have the record yet.
            Missing { .. } | Io { .. } | Projection { .. } | Image { .. } => {
                Self::unavailable(source)
            }
            source => Self::Recipe { source },
        }
    }
}

impl From<record::Error> for Error {
    fn from(source: record::Error) -> Self {
        Self::unavailable(source)
    }
}

/// Turns a stored recipe into an image in a registry.
///
/// A builder keeps nothing that a caller has to track. It can run anywhere, and
/// any number of them can build the same recipe. Use [`crate::Builds`] to build
/// each recipe once.
#[async_trait]
pub trait Builder: Send + Sync {
    /// What this builder has now.
    async fn capabilities(&self) -> Result<Capabilities, Error>;

    /// Build the recipe, push the image and say where it is.
    ///
    /// - `store` has the recipe and its context.
    /// - Load the recipe with [`load`] and call [`Capabilities::check`] first,
    ///   so that a requirement is refused rather than ignored.
    /// - The image is in the registry before this returns, and the result names
    ///   it by digest.
    /// - Repeating the call is safe. It can give another digest, because a
    ///   command of a recipe can depend on more than the recipe.
    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error>;
}

/// Read and check a recipe without blocking the caller's thread.
pub async fn load(store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Recipe, Error> {
    blocking(move || Ok(load_recipe(store, &recipe.link())?)).await
}

/// Run a call that blocks on a thread for blocking work.
pub(crate) async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    task::spawn_blocking(call)
        .await
        .map_err(Error::unavailable)?
}
