//! What a policy can require, and what a provider can do beyond the contract.
//!
//! Each trait here is optional. [`SandboxProvider`] is what every provider has.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU16, NonZeroU32},
    time::Duration,
};

use covalence_lib_serde::{Deserialize, Serialize};
use covalence_lib_webtransport::Service;
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};

use crate::{
    ContentRef, EnvironmentRef, RelativeName, Timestamp, invalid,
    launch::{Name, SandboxSpec},
    provider::{Error, SandboxProvider},
    sandbox::{AbsolutePath, Child, Command},
};

/// Accelerator allocation in the provider's vocabulary.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Gpu {
    /// Accelerator model.
    pub model: String,
    /// Number of devices.
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub count: NonZeroU32,
}

/// Storage whose lifetime is independent of the sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Mount {
    /// Logical volume grant. Never interpret this as a path on the host.
    pub volume: String,
    /// Absolute location in the guest.
    #[cfg_attr(feature = "typescript", tsify(type = "string"))]
    pub target: AbsolutePath,
    /// Forbid writes through this mount.
    pub read_only: bool,
}

/// Additional launch requirements. A provider must refuse unsupported ones.
#[derive(Clone, Default, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Requirements {
    /// Guest writable disk capacity in GiB, excluding mounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub disk_gib: Option<NonZeroU32>,
    /// Accelerator allocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Gpu>,
    /// Require a Docker daemon inside the guest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested_docker: bool,
    /// Request general outbound network access instead of an HTTPS allowlist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internet: bool,
    /// Persistent volume grants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    /// End the sandbox after this long without activity. The provider decides
    /// what counts as activity.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub idle_seconds: Option<NonZeroU32>,
    /// Suspend an idle sandbox instead of ending it, and keep at least this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_on_idle: Option<Continuity>,
    /// Allow reuse of a clean prepared environment. False requires fresh setup.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reuse_setup: bool,
    /// Requirements this crate does not define, such as a provider's region.
    /// Prefix each name with its owner, as in `example.com/region`. A provider
    /// must refuse a name it does not enforce.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "typescript", tsify(type = "Record<string, string>"))]
    pub extensions: BTreeMap<String, String>,
}

impl Requirements {
    pub(crate) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub(crate) fn validate(&self) -> Result<(), crate::Error> {
        if self
            .gpu
            .as_ref()
            .is_some_and(|g| g.model.trim().is_empty() || g.model.contains('\0'))
        {
            return Err(invalid("gpu", "expected a model"));
        }
        if self.suspend_on_idle.is_some() && self.idle_seconds.is_none() {
            return Err(invalid("suspend_on_idle", "expected idle_seconds too"));
        }
        if !self.extensions.keys().all(|name| is_extension(name)) {
            return Err(invalid("extension", "expected an owner and a name"));
        }
        let mut targets = BTreeSet::new();
        for mount in &self.mounts {
            if mount.volume.trim().is_empty()
                || mount.volume.contains('\0')
                || mount.target.as_str() == "/"
                || !targets.insert(mount.target.as_str())
            {
                return Err(invalid("mount", "invalid grant or target"));
            }
        }
        for path in &targets {
            if path
                .match_indices('/')
                .any(|(end, _)| targets.contains(&path[..end]))
            {
                return Err(invalid("mount", "overlapping targets"));
            }
        }
        Ok(())
    }
}

/// Whether a name has an owner, as in `example.com/region`.
pub(crate) fn is_extension(name: &str) -> bool {
    name.split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty())
}

/// Run commands with separate input, output and diagnostic streams.
pub trait Exec: SandboxProvider {
    /// A supervised process.
    type Child: Child;
    /// Launch with explicit arguments and environment.
    fn spawn(
        &self,
        name: &Name,
        command: Command,
    ) -> impl Future<Output = Result<Self::Child, Error>> + Send;
}

/// An interactive terminal. Output includes diagnostics.
pub trait Terminal: Child {
    /// Notify the process of a new terminal size.
    fn resize(
        &self,
        rows: NonZeroU16,
        columns: NonZeroU16,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
}

/// Allocate a pseudo-terminal for an interactive process.
pub trait Pty: SandboxProvider {
    /// Resizable terminal with streamed input and output.
    type Terminal: Terminal;
    /// Start with the given terminal size.
    fn open(
        &self,
        name: &Name,
        command: Command,
        rows: NonZeroU16,
        columns: NonZeroU16,
    ) -> impl Future<Output = Result<Self::Terminal, Error>> + Send;
}

/// State guaranteed to survive a successful operation. Excludes mounts.
///
/// More is greater: a provider that keeps memory also keeps files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub enum Continuity {
    /// Writable filesystem only. Processes must restart.
    Files,
    /// Files, memory and processes. External connections may break.
    Memory,
}

/// Capture and restore a private filesystem independently of live suspension.
pub trait Snapshots: SandboxProvider {
    /// Opaque snapshot handle, including retention details when applicable.
    type Snapshot: Send + Sync;
    /// Capture the writable filesystem, excluding external mounts.
    fn snapshot(&self, name: &Name) -> impl Future<Output = Result<Self::Snapshot, Error>> + Send;
    /// Start a new authorized sandbox from a compatible snapshot.
    fn restore(
        &self,
        name: &Name,
        spec: &SandboxSpec,
        snapshot: &Self::Snapshot,
    ) -> impl Future<Output = Result<(), Error>> + Send;
    /// Release a snapshot.
    fn discard(&self, snapshot: &Self::Snapshot) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Cache setup by immutable environment identity before adding private inputs.
pub trait Preparation: SandboxProvider {
    /// Prepare a clean environment and report what is cached.
    fn prepare(
        &self,
        env: EnvironmentRef,
    ) -> impl Future<Output = Result<Continuity, Error>> + Send;
    /// Evict prepared state without disrupting running sandboxes.
    fn evict(&self, env: EnvironmentRef) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Extend an absolute deadline, possibly replacing the guest.
pub trait Renew: SandboxProvider {
    /// Renew with at least the requested continuity or fail.
    fn renew(
        &self,
        name: &Name,
        until: Timestamp,
        keep: Continuity,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Stream files relative to the workspace. Providers must confine symlink resolution.
pub trait Files: SandboxProvider {
    /// Write a file from the supplied stream.
    fn upload(
        &self,
        name: &Name,
        path: &RelativeName,
        source: impl AsyncRead + Unpin + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send;
    /// Stream a file to the destination.
    fn download(
        &self,
        name: &Name,
        path: &RelativeName,
        destination: impl AsyncWrite + Unpin + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Synchronize a workspace using immutable content-addressed tree roots.
pub trait SyncTree: SandboxProvider {
    /// Capture the current tree.
    fn capture(&self, name: &Name) -> impl Future<Output = Result<ContentRef, Error>> + Send;
    /// Replace the tree only if it still matches the supplied base.
    fn apply(
        &self,
        name: &Name,
        base: ContentRef,
        next: ContentRef,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// A private route to a guest port.
#[non_exhaustive]
pub enum Endpoint {
    /// Private HTTP preview address.
    Preview(String),
    /// Local TCP forward.
    Tcp(std::net::SocketAddr),
    /// Named WebSocket or WebTransport service.
    Tunnel(Service),
}

/// Forward ports without granting public ingress.
pub trait Ports: SandboxProvider {
    /// Open a route scoped to the caller and sandbox.
    fn forward(
        &self,
        name: &Name,
        port: NonZeroU16,
    ) -> impl Future<Output = Result<Endpoint, Error>> + Send;
    /// Revoke a route.
    fn revoke(
        &self,
        name: &Name,
        port: NonZeroU16,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Live measurements. Missing values mean unknown.
#[derive(Debug, Clone)]
pub struct Sample {
    /// Measurement time.
    pub at: Timestamp,
    /// CPU usage in cores.
    pub cpu: Option<f64>,
    /// Resident bytes.
    pub rss: Option<u64>,
    /// Writable disk bytes in use.
    pub disk: Option<u64>,
    /// GPU utilization fraction per device.
    pub gpu: Option<Vec<f64>>,
}

/// Subscribe to live resource observations independently of health checks.
pub trait Telemetry: SandboxProvider {
    /// Stream measurements until the subscriber drops the stream.
    fn watch(
        &self,
        name: &Name,
        interval: Duration,
    ) -> impl Stream<Item = Result<Sample, Error>> + Send;
}
