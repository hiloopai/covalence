//! What to launch: a name, a spec and the options the spec uses.
//!
//! These are not records. They can hold secrets, so never store them.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    num::{NonZeroU16, NonZeroU32},
    str::FromStr,
};

use crate::{
    Error, Link, Record, SandboxId,
    capabilities::{Requirements, is_extension},
    invalid,
    provider::{self, ProviderCapabilities},
    sandbox::{AbsolutePath, Command, Hostname, Policy, Startup, Workspace},
};

/// A name for a sandbox or a saved cache.
///
/// It has 1 to 63 lowercase ASCII letters, digits and hyphens, and does not
/// start with a hyphen.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

impl Name {
    /// Name the one sandbox of a record, as `prefix-link`.
    ///
    /// The same record always gives the same name, so a repeated launch finds
    /// the first sandbox. A prefix has at most three characters.
    ///
    /// ```
    /// use covalence_app_sandbox::launch::Name;
    /// use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
    ///
    /// let run = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"a run");
    /// assert_eq!(Name::of("run", run)?.as_str(), format!("run-{run}"));
    /// assert!(Name::of("Run", run).is_err());
    /// # Ok::<(), covalence_app_sandbox::Error>(())
    /// ```
    pub fn of(prefix: &str, link: impl Into<Link>) -> Result<Self, Error> {
        format!("{prefix}-{}", link.into()).parse()
    }

    /// The name text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Name {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if (1..=63).contains(&name.len()) && !name.starts_with('-') && name.bytes().all(plain) {
            Ok(Self(name.into()))
        } else {
            Err(invalid(
                "name",
                "expected at most 63 lowercase letters, digits and inner hyphens",
            ))
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<SandboxId> for Name {
    /// Name a recorded sandbox, as `sb-id`.
    fn from(id: SandboxId) -> Self {
        // A link is 59 lowercase letters and digits.
        Self(format!("sb-{id}"))
    }
}

/// Something a spec can ask for that only some providers can enforce.
///
/// Its text is the name of the field that asks for it, such as `gpu`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum LaunchOption {
    /// Start from a saved cache.
    Caches,
    /// Run the main process in a chosen directory.
    Cwd,
    /// Deny all outbound traffic. A policy asks for this unless it asks for
    /// internet access or some hosts.
    DenyEgress,
    /// Provide a disk of a given size.
    DiskGib,
    /// Attach accelerators.
    Gpu,
    /// Allow outbound traffic only to some hosts.
    HttpsHosts,
    /// Let the sandbox prove who it is to one service.
    IdentityUrl,
    /// End a sandbox that is idle.
    IdleSeconds,
    /// Allow outbound traffic.
    Internet,
    /// Attach labels.
    Labels,
    /// End a sandbox at its lifetime.
    LifetimeSeconds,
    /// Mount persistent volumes.
    Mounts,
    /// Run a Docker daemon in the guest.
    NestedDocker,
    /// Expose ports.
    Ports,
    /// Set variables that only this sandbox can ever hold.
    SecretEnv,
    /// Set variables to secrets that the provider holds.
    Secrets,
    /// Stage files and run a setup command first.
    Startup,
    /// Give up on a sandbox that takes too long to start.
    StartupSeconds,
    /// Suspend a sandbox that is idle instead of ending it.
    SuspendOnIdle,
    /// Run until stopped. A spec asks for this unless it has a lifetime.
    Unbounded,
    /// Meet a requirement of this name that this crate does not define, such
    /// as `example.com/region`.
    Extension(String),
}

/// Every option with a fixed name.
const OPTIONS: [(LaunchOption, &str); 20] = [
    (LaunchOption::Caches, "caches"),
    (LaunchOption::Cwd, "cwd"),
    (LaunchOption::DenyEgress, "deny_egress"),
    (LaunchOption::DiskGib, "disk_gib"),
    (LaunchOption::Gpu, "gpu"),
    (LaunchOption::HttpsHosts, "https_hosts"),
    (LaunchOption::IdentityUrl, "identity_url"),
    (LaunchOption::IdleSeconds, "idle_seconds"),
    (LaunchOption::Internet, "internet"),
    (LaunchOption::Labels, "labels"),
    (LaunchOption::LifetimeSeconds, "lifetime_seconds"),
    (LaunchOption::Mounts, "mounts"),
    (LaunchOption::NestedDocker, "nested_docker"),
    (LaunchOption::Ports, "ports"),
    (LaunchOption::SecretEnv, "secret_env"),
    (LaunchOption::Secrets, "secrets"),
    (LaunchOption::Startup, "startup"),
    (LaunchOption::StartupSeconds, "startup_seconds"),
    (LaunchOption::SuspendOnIdle, "suspend_on_idle"),
    (LaunchOption::Unbounded, "unbounded"),
];

impl LaunchOption {
    /// The option's name.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Extension(name) => name,
            option => OPTIONS
                .iter()
                .find_map(|(known, name)| (known == option).then_some(*name))
                .unwrap_or_default(),
        }
    }
}

impl fmt::Display for LaunchOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

impl FromStr for LaunchOption {
    type Err = Error;

    /// Read a name. One with an owner, as in `example.com/region`, is an
    /// extension.
    fn from_str(text: &str) -> Result<Self, Error> {
        if is_extension(text) {
            return Ok(Self::Extension(text.into()));
        }
        OPTIONS
            .iter()
            .find_map(|(option, name)| (*name == text).then(|| option.clone()))
            .ok_or(invalid("option", "unknown launch option"))
    }
}

/// Everything a provider needs to start one sandbox and its main process.
///
/// Start with [`SandboxSpec::new`] and set the fields you need. No field names
/// a provider. [`SandboxSpec::options`] says what a spec asks for beyond CPU,
/// memory and variables, which every provider enforces.
///
/// Its `Debug` output leaves out the arguments and variables.
#[derive(Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    /// The image, as the provider names it. Pin a digest, so that a repeated
    /// launch starts from the same contents.
    pub image: String,
    /// The main process. The sandbox ends with it.
    ///
    /// Never put a secret in its arguments or variables. A provider may keep
    /// them in templates and snapshots that other sandboxes start from.
    pub command: Command,
    /// More variables, whose values are secret. Only this sandbox can ever hold
    /// them, so a provider that would keep them in anything shared refuses.
    pub secret_env: BTreeMap<String, String>,
    /// Variables to set to secrets that the provider holds, each by the name
    /// it was granted under. The values are never in the spec.
    pub secrets: BTreeMap<String, String>,
    /// Where the sandbox proves who it is, for example to collect its secrets
    /// while it runs.
    ///
    /// The provider sets the `Authorization` header of its requests to this
    /// host to a short-lived token that it signs and that names the sandbox.
    /// The sandbox never holds the token. The service must check it.
    ///
    /// This is an HTTPS URL with a DNS name and an optional path. The policy
    /// must let the sandbox reach the host.
    pub identity_url: Option<String>,
    /// The resources, mounts and network access.
    pub policy: Policy,
    /// The provider ends the sandbox this long after it starts, whatever it is
    /// doing. Setup and time asleep count. Without it, the sandbox runs until
    /// its main process ends or it is stopped.
    pub lifetime_seconds: Option<NonZeroU32>,
    /// The provider gives up unless the sandbox is up this long after the
    /// launch, including any wait for capacity. The launch is then refused, or
    /// the sandbox has ended if the launch had already returned.
    pub startup_seconds: Option<NonZeroU32>,
    /// TCP ports to expose. The status gives the URL of each.
    pub ports: BTreeSet<NonZeroU16>,
    /// Labels for the operator's own tools. Never put a secret here.
    pub labels: BTreeMap<String, String>,
    /// Start from the first of these saved caches that exists, else from the
    /// image. The policy must allow it with `reuse_setup`.
    pub caches: Vec<Name>,
    /// Files to stage and a command to run before the main process.
    pub startup: Option<Startup>,
}

impl SandboxSpec {
    /// Describe a sandbox that uses no option but those of its policy and
    /// command, and either ends after a lifetime or runs until stopped.
    pub fn new(
        image: impl Into<String>,
        command: Command,
        policy: Policy,
        lifetime_seconds: impl Into<Option<NonZeroU32>>,
    ) -> Self {
        Self {
            image: image.into(),
            command,
            secret_env: BTreeMap::new(),
            secrets: BTreeMap::new(),
            identity_url: None,
            policy,
            lifetime_seconds: lifetime_seconds.into(),
            startup_seconds: None,
            ports: BTreeSet::new(),
            labels: BTreeMap::new(),
            caches: Vec::new(),
            startup: None,
        }
    }

    /// Describe a sandbox of a recorded environment.
    ///
    /// The records supply the policy and the startup plan. The operator
    /// chooses the image that stands for the environment's image link.
    pub fn from_workspace(
        workspace: &Workspace,
        image: impl Into<String>,
        command: Command,
        lifetime_seconds: impl Into<Option<NonZeroU32>>,
    ) -> Self {
        let Startup { cwd, setup, inputs } = &workspace.startup;
        let mut spec = Self::new(image, command, workspace.policy.clone(), lifetime_seconds);
        if setup.is_some() || !inputs.is_empty() {
            spec.startup = Some(workspace.startup.clone());
        } else {
            spec.command.cwd.get_or_insert_with(|| cwd.clone());
        }
        spec
    }

    /// The options this spec uses.
    pub fn options(&self) -> BTreeSet<LaunchOption> {
        // Name every field, so that a new requirement cannot be missed.
        let Requirements {
            disk_gib,
            gpu,
            nested_docker,
            internet,
            mounts,
            idle_seconds,
            suspend_on_idle,
            // Permission to use a cache, not a demand for one.
            reuse_setup: _,
            extensions,
        } = &self.policy.requirements;
        let hosts = !self.policy.https_hosts.is_empty();
        let used = [
            (LaunchOption::Caches, !self.caches.is_empty()),
            (LaunchOption::Cwd, self.command.cwd.is_some()),
            (LaunchOption::DenyEgress, !internet && !hosts),
            (LaunchOption::DiskGib, disk_gib.is_some()),
            (LaunchOption::Gpu, gpu.is_some()),
            (LaunchOption::HttpsHosts, hosts),
            (LaunchOption::IdentityUrl, self.identity_url.is_some()),
            (LaunchOption::IdleSeconds, idle_seconds.is_some()),
            (LaunchOption::Internet, *internet),
            (LaunchOption::Labels, !self.labels.is_empty()),
            (
                LaunchOption::LifetimeSeconds,
                self.lifetime_seconds.is_some(),
            ),
            (LaunchOption::Mounts, !mounts.is_empty()),
            (LaunchOption::NestedDocker, *nested_docker),
            (LaunchOption::Ports, !self.ports.is_empty()),
            (LaunchOption::SecretEnv, !self.secret_env.is_empty()),
            (LaunchOption::Secrets, !self.secrets.is_empty()),
            (LaunchOption::Startup, self.startup.is_some()),
            (LaunchOption::StartupSeconds, self.startup_seconds.is_some()),
            (LaunchOption::SuspendOnIdle, suspend_on_idle.is_some()),
            (LaunchOption::Unbounded, self.lifetime_seconds.is_none()),
        ];
        let extensions = extensions.keys().cloned().map(LaunchOption::Extension);
        let used = used
            .into_iter()
            .filter_map(|(option, used)| used.then_some(option));
        used.chain(extensions).collect()
    }

    /// Check the fields, and that a provider with these capabilities has every
    /// option the spec uses.
    pub fn check(&self, capabilities: &ProviderCapabilities) -> Result<(), provider::Error> {
        self.validate()?;
        let options = capabilities.missing(self);
        if options.is_empty() {
            Ok(())
        } else {
            Err(provider::Error::Unsupported { options })
        }
    }

    /// Check the fields against each other.
    pub fn validate(&self) -> Result<(), Error> {
        self.policy.validate()?;
        // A leading hyphen would make it an option of a command.
        let blank = |c: char| c.is_whitespace() || c == '\0';
        if self.image.is_empty() || self.image.starts_with('-') || self.image.contains(blank) {
            return Err(invalid("image", "expected an image reference"));
        }
        let variable = |key: &String| !key.is_empty() && !key.contains(['=', '\0']);
        let (env, secret_env) = (&self.command.env, &self.secret_env);
        let names = || {
            env.keys()
                .chain(secret_env.keys())
                .chain(self.secrets.keys())
        };
        let mut values = env.values().chain(secret_env.values());
        if !names().all(variable) || values.any(|value| value.contains('\0')) {
            return Err(invalid("env", "expected names without = and no NUL"));
        }
        if names().collect::<BTreeSet<_>>().len() < names().count() {
            return Err(invalid("env", "a variable is set twice"));
        }
        let plain = |text: &str, more: &str| {
            text.len() <= 63
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
        };
        let label = |(key, value): (&String, &String)| {
            !key.is_empty() && plain(key, "./_-") && plain(value, "._-")
        };
        if !self.labels.iter().all(label) {
            return Err(invalid("labels", "expected short plain text"));
        }
        if let Some(url) = &self.identity_url {
            let host = identity_host(url)
                .ok_or(invalid("identity_url", "expected a plain HTTPS address"))?;
            if !self.policy.requirements.internet && !self.policy.https_hosts.contains(&host) {
                return Err(invalid("identity_url", "the policy denies this host"));
            }
        }
        if !self.caches.is_empty() && !self.policy.requirements.reuse_setup {
            return Err(invalid("caches", "the policy requires a fresh setup"));
        }
        if let (Some(startup), Some(cwd)) = (&self.startup, &self.command.cwd)
            && startup.cwd != *cwd
        {
            return Err(invalid("cwd", "the startup plan has another directory"));
        }
        Ok(())
    }

    /// The directory of the main process, or `None` for the image's.
    pub fn cwd(&self) -> Option<&AbsolutePath> {
        let startup = self.startup.as_ref().map(|startup| &startup.cwd);
        startup.or(self.command.cwd.as_ref())
    }
}

/// The host of an HTTPS URL that has nothing else but a path.
fn identity_host(url: &str) -> Option<Hostname> {
    let address = url.strip_prefix("https://")?;
    let plain = |b: u8| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\');
    let (host, _) = address.split_once('/').unwrap_or((address, ""));
    address.bytes().all(plain).then(|| host.parse().ok())?
}

impl fmt::Debug for SandboxSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxSpec")
            .field("image", &self.image)
            .field("program", &self.command.argv.program())
            .field("options", &self.options())
            .field("lifetime_seconds", &self.lifetime_seconds)
            .finish_non_exhaustive()
    }
}
