//! Sandboxes: what one starts from, and the interface a provider implements.
//!
//! Nothing here needs a task or an agent. [`crate::capabilities::Exec`] runs commands
//! and hands back their pipes. What the bytes on those pipes mean is up to
//! the caller.

use std::{collections::BTreeSet, num::NonZeroU32, str::FromStr};

use covalence_cas_client::record::require;
use covalence_cas_trait::Get;
pub use covalence_lib_process::{AbsolutePath, Argv, Child, Command, Exit, Pipes};
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{
    Attachments, EnvironmentRef, Error, ImageRef, PolicyRef, Record, SandboxId, StartupRef, TaskId,
    capabilities::Requirements, invalid, item::require_items,
};

/// Everything a sandbox starts from. Any number of sandboxes can share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Environment {
    /// The container image.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub image: ImageRef,
    /// The files and setup command of the workspace.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub startup: StartupRef,
    /// The resources and network access requested.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub policy: PolicyRef,
}

impl Record for Environment {
    type Ref = EnvironmentRef;
    const NAME: &'static str = "environment";
}

/// How a workspace is prepared before a sandbox is ready.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Startup {
    /// The working directory. Inputs are staged relative to it.
    #[cfg_attr(feature = "typescript", tsify(type = "string"))]
    pub cwd: AbsolutePath,
    /// A command to run in the working directory once the inputs are staged.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", tsify(type = "string[]"))]
    pub setup: Option<Argv>,
    /// Files and directory trees to stage. A Git checkout is one kind of
    /// input, so a workspace can have several or none.
    #[cfg_attr(feature = "typescript", tsify(type = "Attachment[]"))]
    pub inputs: Attachments,
}

impl Record for Startup {
    type Ref = StartupRef;
    const NAME: &'static str = "startup";
}

/// A DNS name in lowercase ASCII, without a port, wildcard or final dot.
///
/// IPv4 addresses are rejected.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", try_from = "String")]
pub struct Hostname(String);

impl Hostname {
    /// The host name text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Hostname {
    type Err = Error;

    fn from_str(host: &str) -> Result<Self, Error> {
        if rustls_pki_types::DnsName::try_from(host).is_ok()
            && !host.ends_with('.')
            && !host.contains('_')
            && !host.bytes().any(|c| c.is_ascii_uppercase())
        {
            Ok(Self(host.into()))
        } else {
            Err(invalid("host", "expected a lowercase DNS name"))
        }
    }
}

/// The resources and network access an environment asks for.
///
/// A host can grant less, never more. A provider that cannot enforce a limit
/// must refuse to create the sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    deny_unknown_fields,
    rename_all = "kebab-case"
)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Policy {
    /// The CPU limit in thousandths of one core.
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub cpu_millis: NonZeroU32,
    /// The memory limit in MiB.
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub memory_mib: NonZeroU32,
    /// The hosts the sandbox can reach over HTTPS. Unless internet access is requested, other traffic is denied,
    /// apart from what the host itself provides.
    #[cfg_attr(feature = "typescript", tsify(type = "string[]"))]
    pub https_hosts: BTreeSet<Hostname>,
    /// Additional requirements. Absent for a basic isolated environment.
    #[serde(default, skip_serializing_if = "Requirements::is_empty")]
    pub requirements: Requirements,
}

impl Record for Policy {
    type Ref = PolicyRef;
    const NAME: &'static str = "policy";
    fn validate(&self) -> Result<(), Error> {
        self.requirements.validate()?;
        if self.requirements.internet && !self.https_hosts.is_empty() {
            return Err(invalid(
                "network",
                "internet access conflicts with the host allowlist",
            ));
        }
        Ok(())
    }
}

/// An environment with the records it links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    /// The environment.
    pub environment: Environment,
    /// Its startup plan.
    pub startup: Startup,
    /// Its policy.
    pub policy: Policy,
}

impl Workspace {
    /// Read an environment, its startup plan, its policy and the item records
    /// of its inputs, checking each block against its link and schema.
    ///
    /// The image, and the schema and data of each item, only need to exist.
    pub fn load(store: &(impl Get + ?Sized), id: EnvironmentRef) -> Result<Self, Error> {
        let environment = Environment::load(store, id)?;
        let startup = Startup::load(store, environment.startup)?;
        let policy = Policy::load(store, environment.policy)?;
        require(store, "image", environment.image)?;
        require_items(store, &startup.inputs)?;
        Ok(Self {
            environment,
            startup,
            policy,
        })
    }
}

/// The record that names one sandbox.
///
/// Keep the root and use it again to retry a request: the same root is the
/// same sandbox. A new nonce makes another sandbox from the same environment.
///
/// ```
/// use covalence_app_sandbox::{EnvironmentRef, Record, sandbox::SandboxRoot};
/// use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
///
/// let block = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"an environment");
/// let environment = EnvironmentRef::new(block)?;
/// let root = SandboxRoot::new(environment);
/// assert_eq!(root.link()?, root.clone().link()?);
/// assert_ne!(root.link()?, SandboxRoot::new(environment).link()?);
/// # Ok::<(), covalence_app_sandbox::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", tag = "kind", rename = "sandbox")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct SandboxRoot {
    /// What the sandbox starts from.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub environment: EnvironmentRef,
    /// The task that controls the sandbox, if it belongs to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub task: Option<TaskId>,
    /// Random bytes that tell sandboxes of one environment apart.
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "typescript", tsify(type = "Uint8Array"))]
    pub nonce: [u8; 16],
}

impl SandboxRoot {
    /// Name a new standalone sandbox with a random nonce.
    pub fn new(environment: EnvironmentRef) -> Self {
        Self {
            environment,
            task: None,
            nonce: covalence_lib_rand::random(),
        }
    }
}

impl Record for SandboxRoot {
    type Ref = SandboxId;
    const NAME: &'static str = "sandbox";
}

impl TryFrom<String> for Hostname {
    type Error = Error;
    fn try_from(text: String) -> Result<Self, Error> {
        text.parse()
    }
}
