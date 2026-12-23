//! The contract every sandbox provider implements, and a choice between them.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU16,
    sync::Arc,
};

pub use async_trait::async_trait;
use covalence_lib_error::{BoxError, snafu::Snafu};

use crate::launch::{LaunchOption, Name, SandboxSpec};

/// Provider observation. An observation failure is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Waiting for capacity or setup.
    Starting,
    /// Accepting work.
    Up,
    /// Saving state.
    Suspending,
    /// Asleep.
    Suspended,
    /// Stopped unexpectedly or completed.
    Ended,
    /// No such sandbox.
    Missing,
}

/// What a provider reports about one sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// Whether it runs.
    pub health: Health,
    /// The URL that reaches each exposed port. Empty until the sandbox is up.
    pub endpoints: BTreeMap<NonZeroU16, String>,
}

impl From<Health> for Status {
    fn from(health: Health) -> Self {
        Self {
            health,
            endpoints: BTreeMap::new(),
        }
    }
}

/// Why a provider call failed.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The provider's own settings cannot be used.
    #[snafu(display("invalid provider settings: {reason}"))]
    Config {
        /// What is wrong.
        reason: &'static str,
    },
    /// The spec, or a record it links, is invalid.
    #[snafu(display("{source}"))]
    Invalid {
        /// What is wrong.
        source: crate::Error,
    },
    /// The spec uses options that this provider does not have. Nothing was
    /// started.
    #[snafu(display("the provider does not support {}", list(options)))]
    Unsupported {
        /// Each of those options.
        options: BTreeSet<LaunchOption>,
    },
    /// The provider will never launch this sandbox as described.
    #[snafu(display("the provider refused to launch the sandbox"))]
    Refused {
        /// The provider's words. They can repeat the spec, so do not log them.
        reason: String,
    },
    /// The outcome is unknown: the call may or may not have taken effect.
    /// Repeat it with the same name.
    #[snafu(display("sandbox provider unavailable: {source}"))]
    Unavailable {
        /// What failed.
        source: BoxError,
    },
}

fn list(options: &BTreeSet<LaunchOption>) -> String {
    let names: Vec<_> = options.iter().map(LaunchOption::as_str).collect();
    names.join(", ")
}

impl Error {
    /// Whether the same launch would always fail. Only then give up on it.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::Invalid { .. } | Self::Unsupported { .. } | Self::Refused { .. }
        )
    }

    pub(crate) fn refused(reason: impl Into<String>) -> Self {
        Self::Refused {
            reason: reason.into(),
        }
    }

    pub(crate) fn unavailable(source: impl Into<BoxError>) -> Self {
        Self::Unavailable {
            source: source.into(),
        }
    }
}

impl From<crate::Error> for Error {
    fn from(source: crate::Error) -> Self {
        match source {
            crate::Error::Store { .. } => Self::unavailable(source),
            source => Self::Invalid { source },
        }
    }
}

/// Runs sandboxes by name. Every call can be repeated safely.
///
/// A caller needs nothing else to run a sandbox, and never has to ask which
/// provider it has. Authorize each name and spec before calling.
///
/// - CPU and memory limits, variables and a lifetime are always enforced.
/// - Everything else a spec can ask for is a [`LaunchOption`].
///
/// More abilities, such as running further commands, are traits of their own
/// in [`crate::capabilities`].
#[async_trait]
pub trait SandboxProvider: Send + Sync {
    /// The options this provider can enforce.
    fn capabilities(&self) -> BTreeSet<LaunchOption>;

    /// Start a sandbox, unless one of this name exists, and report on it.
    ///
    /// - An existing one is returned as it is, whatever the spec says.
    /// - Call [`SandboxSpec::check`] first, so that an option is refused
    ///   rather than ignored.
    /// - A refused launch leaves nothing behind.
    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error>;

    /// Observe the sandbox of this name without waking it.
    async fn status(&self, name: &Name) -> Result<Status, Error>;

    /// End and remove the sandbox of this name, keeping independent volumes.
    /// Absence is success.
    async fn stop(&self, name: &Name) -> Result<(), Error>;
}

#[async_trait]
impl<P: SandboxProvider + ?Sized> SandboxProvider for Arc<P> {
    fn capabilities(&self) -> BTreeSet<LaunchOption> {
        (**self).capabilities()
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        (**self).launch(name, spec).await
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        (**self).status(name).await
    }

    async fn stop(&self, name: &Name) -> Result<(), Error> {
        (**self).stop(name).await
    }
}

/// The providers an operator installed, by name, best first.
///
/// A request can choose among them, but never add one.
#[derive(Clone, Default)]
pub struct Providers(Vec<(String, Arc<dyn SandboxProvider>)>);

impl Providers {
    /// The provider of this name. One that is not installed is a refusal.
    pub fn select(&self, name: &str) -> Result<&Arc<dyn SandboxProvider>, Error> {
        self.iter()
            .find_map(|(key, provider)| (key == name).then_some(provider))
            .ok_or_else(|| Error::refused("the provider is not installed"))
    }

    /// The providers that have every option the spec uses, best first.
    ///
    /// One of them can still refuse the launch, for example because an image
    /// or a volume does not exist there.
    pub fn supporting<'a>(
        &'a self,
        spec: &SandboxSpec,
    ) -> impl Iterator<Item = (&'a str, &'a Arc<dyn SandboxProvider>)> {
        let options = spec.options();
        self.iter()
            .filter(move |(_, provider)| options.is_subset(&provider.capabilities()))
    }

    /// Every provider with its name, best first.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<dyn SandboxProvider>)> {
        self.0
            .iter()
            .map(|(name, provider)| (name.as_str(), provider))
    }
}

/// A repeated name replaces the earlier provider, in its place.
impl<N: Into<String>> FromIterator<(N, Arc<dyn SandboxProvider>)> for Providers {
    fn from_iter<I: IntoIterator<Item = (N, Arc<dyn SandboxProvider>)>>(providers: I) -> Self {
        let mut installed: Vec<(String, _)> = Vec::new();
        for (name, provider) in providers {
            let name = name.into();
            match installed.iter_mut().find(|(key, _)| *key == name) {
                Some(entry) => entry.1 = provider,
                None => installed.push((name, provider)),
            }
        }
        Self(installed)
    }
}
