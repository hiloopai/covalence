//! Independent guarantees a host can require of a sandbox provider.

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
    ContentRef, EnvironmentRef, RelativeName, SandboxId, Timestamp, invalid,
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
    /// Maximum idle time, independent of the absolute lease deadline.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub idle_seconds: Option<NonZeroU32>,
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
        let owned = |name: &String| {
            name.split_once('/')
                .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty())
        };
        if !self.extensions.keys().all(owned) {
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

/// Minimum contract. Authorize each ID and its resources before calling.
pub trait SandboxProvider: Send + Sync {
    /// Provider-specific failure.
    type Error: std::error::Error + Send + Sync + 'static;
    /// Create once by identity. Refuse requirements that cannot be enforced.
    /// The host must arrange cleanup by the deadline.
    fn create(
        &self,
        id: SandboxId,
        until: Timestamp,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// Observe the sandbox without waking it.
    fn health(&self, id: SandboxId) -> impl Future<Output = Result<Health, Self::Error>> + Send;
    /// Remove the sandbox, retaining independent volumes. Absence is success.
    fn destroy(&self, id: SandboxId) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Run commands with separate input, output and diagnostic streams.
pub trait Exec: SandboxProvider {
    /// A supervised process.
    type Child: Child;
    /// Launch with explicit arguments and environment.
    fn spawn(
        &self,
        id: SandboxId,
        command: Command,
    ) -> impl Future<Output = Result<Self::Child, Self::Error>> + Send;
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
        id: SandboxId,
        command: Command,
        rows: NonZeroU16,
        columns: NonZeroU16,
    ) -> impl Future<Output = Result<Self::Terminal, Self::Error>> + Send;
}

/// State guaranteed to survive a successful operation. Excludes mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Continuity {
    /// Writable filesystem only. Processes must restart.
    Files,
    /// Files, memory and processes. External connections may break.
    Memory,
}

/// Sleep and wake the same sandbox without repeating setup.
pub trait Suspend: SandboxProvider {
    /// Minimum continuity. Fail if the guarantee cannot be met.
    fn continuity(&self) -> Continuity;
    /// Save and stop.
    fn suspend(&self, id: SandboxId) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// Wake a sleeping sandbox.
    fn resume(&self, id: SandboxId) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Capture and restore a private filesystem independently of live suspension.
pub trait Snapshots: SandboxProvider {
    /// Opaque snapshot handle, including retention details when applicable.
    type Snapshot: Send + Sync;
    /// Capture the writable filesystem, excluding external mounts.
    fn snapshot(
        &self,
        id: SandboxId,
    ) -> impl Future<Output = Result<Self::Snapshot, Self::Error>> + Send;
    /// Start a new authorized sandbox from a compatible snapshot.
    fn restore(
        &self,
        id: SandboxId,
        snapshot: &Self::Snapshot,
        until: Timestamp,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// Release a snapshot.
    fn discard(
        &self,
        snapshot: &Self::Snapshot,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Cache setup by immutable environment identity before adding private inputs.
pub trait Preparation: SandboxProvider {
    /// Prepare a clean environment and report what is cached.
    fn prepare(
        &self,
        env: EnvironmentRef,
    ) -> impl Future<Output = Result<Continuity, Self::Error>> + Send;
    /// Evict prepared state without disrupting running sandboxes.
    fn evict(&self, env: EnvironmentRef) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Extend an absolute deadline, possibly replacing the guest.
pub trait Renew: SandboxProvider {
    /// Renew with at least the requested continuity or fail.
    fn renew(
        &self,
        id: SandboxId,
        until: Timestamp,
        keep: Continuity,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Stream files relative to the workspace. Providers must confine symlink resolution.
pub trait Files: SandboxProvider {
    /// Write a file from the supplied stream.
    fn upload(
        &self,
        id: SandboxId,
        path: &RelativeName,
        source: impl AsyncRead + Unpin + Send,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// Stream a file to the destination.
    fn download(
        &self,
        id: SandboxId,
        path: &RelativeName,
        destination: impl AsyncWrite + Unpin + Send,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Synchronize a workspace using immutable content-addressed tree roots.
pub trait SyncTree: SandboxProvider {
    /// Capture the current tree.
    fn capture(
        &self,
        id: SandboxId,
    ) -> impl Future<Output = Result<ContentRef, Self::Error>> + Send;
    /// Replace the tree only if it still matches the supplied base.
    fn apply(
        &self,
        id: SandboxId,
        base: ContentRef,
        next: ContentRef,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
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
        id: SandboxId,
        port: NonZeroU16,
    ) -> impl Future<Output = Result<Endpoint, Self::Error>> + Send;
    /// Revoke a route.
    fn revoke(
        &self,
        id: SandboxId,
        port: NonZeroU16,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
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
        id: SandboxId,
        interval: Duration,
    ) -> impl Stream<Item = Result<Sample, Self::Error>> + Send;
}
