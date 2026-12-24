//! Python views of the Rust sandbox records and providers.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU16, NonZeroU32},
    sync::Arc,
    time::Duration,
};

use covalence_app_sandbox::{
    self as sandboxes, Attachments, Link, Record, Traced,
    capabilities::{self, Continuity, Requirements},
    gateway,
    launch::{self, LaunchOption, Name},
    provider::{self, Health, SandboxProvider},
    sandbox::{self, Argv, Command},
};
use covalence_lib_python::pyo3::{
    IntoPyObjectExt as _, create_exception,
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyDict, PyFrozenSet, PyMapping, PyMappingProxy, PyTuple, PyType},
};

use crate::{
    Class, PyCid, PyValue, clients, count, errors, fail, mapping, raise_as, telemetry, to_native,
};

pub(crate) fn error(error: sandboxes::Error) -> PyErr {
    match error {
        sandboxes::Error::Store { source } => clients::cas_error(source),
        sandboxes::Error::Missing { .. } => raise_as(Class::Store, error),
        error => fail(error),
    }
}

pub(crate) fn link<T: TryFrom<Link, Error = sandboxes::Error>>(cid: &PyCid) -> PyResult<T> {
    cid.dasl()?.try_into().map_err(error)
}

pub(crate) fn cid(link: impl Into<Link>) -> PyCid {
    link.into().into()
}

pub(crate) fn attachments(items: Option<&Bound<'_, PyMapping>>) -> PyResult<Attachments> {
    let items = mapping(items, |item| link(&*item.extract::<PyRef<'_, PyCid>>()?))?;
    let items = items
        .into_iter()
        .map(|(name, item)| name.parse().map(|name| (name, item)));
    let items: Vec<_> = items.collect::<Result<_, _>>().map_err(fail)?;
    Attachments::new(items).map_err(error)
}

pub(crate) fn items<'py>(
    py: Python<'py>,
    items: &Attachments,
) -> PyResult<Bound<'py, PyMappingProxy>> {
    let dict = PyDict::new(py);
    for (name, item) in items.iter() {
        dict.set_item(name.as_str(), cid(item))?;
    }
    Ok(PyMappingProxy::new(py, dict.as_mapping()))
}

pub(crate) fn nonce(bytes: Option<PyBackedBytes>, random: [u8; 16]) -> PyResult<[u8; 16]> {
    let given = bytes.map(|bytes| bytes[..].try_into());
    given
        .unwrap_or(Ok(random))
        .map_err(|_| fail("a nonce has 16 bytes"))
}

fn argv<'py>(py: Python<'py>, argv: &Argv) -> PyResult<Bound<'py, PyTuple>> {
    let parts = std::iter::once(argv.program()).chain(argv.args().iter().map(String::as_str));
    PyTuple::new(py, parts.collect::<Vec<_>>())
}

// Each wrapper converts Python arguments and exposes read-only fields. The
// DrislModel methods use the same Rust schema as native callers.
macro_rules! record {
    ($module:literal $(#[$doc:meta])* $name:ident($inner:ty) { $($method:item)* }) => {
        $(#[$doc])*
        #[pyclass(frozen, eq, hash, module = $module)]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        #[derive(PartialEq, Eq, Hash)]
        pub(crate) struct $name(pub(crate) $inner);

        #[pymethods]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        impl $name {
            /// The CID of this record's canonical encoding.
            fn cid(&self) -> PyResult<PyCid> {
                self.0.link().map(cid).map_err(error)
            }

            /// Return the complete DRISL map with native CID links.
            #[pyo3(signature = (*, mode="python"))]
            fn model_dump(&self, py: Python<'_>, mode: &str) -> PyResult<Py<PyAny>> {
                if mode != "python" {
                    return Err(fail("expected python mode"));
                }
                to_native(py, &self.0.to_value().map_err(error)?)
            }

            /// Validate a complete DRISL map. Unknown fields are errors.
            #[classmethod]
            #[pyo3(signature = (obj, /, *, strict=true))]
            fn model_validate(_cls: &Bound<'_, PyType>, obj: &Bound<'_, PyAny>, strict: bool) -> PyResult<Self> {
                if !strict {
                    return Err(fail("records require strict validation"));
                }
                <$inner>::from_value(PyValue::new(obj)?.inner).map(Self).map_err(error)
            }

            $($method)*
        }
    };
}
pub(crate) use record;

record! {
    "covalence.sandbox"
    /// Name everything a sandbox starts from.
    Environment(sandbox::Environment) {
        #[new]
        fn new(image: &PyCid, startup: &PyCid, policy: &PyCid) -> PyResult<Self> {
            Ok(Self(sandbox::Environment {
                image: link(image)?,
                startup: link(startup)?,
                policy: link(policy)?,
            }))
        }

        /// The container image record.
        #[getter]
        fn image(&self) -> PyCid { cid(self.0.image) }

        /// The startup plan.
        #[getter]
        fn startup(&self) -> PyCid { cid(self.0.startup) }

        /// The resource and network policy.
        #[getter]
        fn policy(&self) -> PyCid { cid(self.0.policy) }
    }
}

record! {
    "covalence.sandbox"
    /// Describe how a workspace is prepared before a sandbox is ready.
    ///
    /// Inputs map relative paths to items. They are staged in cwd, then setup
    /// runs there without a shell. No path repeats or contains another.
    Startup(sandbox::Startup) {
        #[new]
        #[pyo3(signature = (cwd, *, setup=None, inputs=None))]
        fn new(
            cwd: &str,
            setup: Option<Vec<String>>,
            inputs: Option<&Bound<'_, PyMapping>>,
        ) -> PyResult<Self> {
            Ok(Self(sandbox::Startup {
                cwd: cwd.parse().map_err(fail)?,
                setup: setup.map(Argv::new).transpose().map_err(fail)?,
                inputs: attachments(inputs)?,
            }))
        }

        /// The absolute working directory.
        #[getter]
        fn cwd(&self) -> &str { self.0.cwd.as_str() }

        /// The setup program and its arguments, or None.
        #[getter]
        fn setup<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
            self.0.setup.as_ref().map(|setup| argv(py, setup)).transpose()
        }

        /// The input items by relative path.
        #[getter]
        fn inputs<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            items(py, &self.0.inputs)
        }
    }
}

fn maybe_count(value: &Bound<'_, PyAny>) -> PyResult<Option<u32>> {
    (!value.is_none()).then(|| count(value)).transpose()
}

fn positive(count: Option<u32>) -> PyResult<Option<NonZeroU32>> {
    count.map(TryInto::try_into).transpose().map_err(fail)
}

/// Name an accelerator model and how many to attach.
///
/// The model is the provider's own word for it, such as "H100".
#[pyclass(frozen, eq, hash, from_py_object, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq, Eq, Hash)]
struct Gpu(capabilities::Gpu);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Gpu {
    #[new]
    #[pyo3(signature = (model, count=1))]
    fn new(model: String, #[pyo3(from_py_with = count)] count: u32) -> PyResult<Self> {
        let count = count.try_into().map_err(fail)?;
        Ok(Self(capabilities::Gpu { model, count }))
    }

    /// The model.
    #[getter]
    fn model(&self) -> &str {
        &self.0.model
    }

    /// The number of devices.
    #[getter]
    fn count(&self) -> u32 {
        self.0.count.get()
    }
}

/// Place a persistent volume at an absolute path of the guest.
///
/// The volume is a name that the operator grants, never a path on the host.
#[pyclass(frozen, eq, hash, from_py_object, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq, Eq, Hash)]
struct Mount(capabilities::Mount);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Mount {
    #[new]
    #[pyo3(signature = (volume, target, *, read_only=false))]
    fn new(volume: String, target: &str, read_only: bool) -> PyResult<Self> {
        Ok(Self(capabilities::Mount {
            volume,
            target: target.parse().map_err(fail)?,
            read_only,
        }))
    }

    /// The granted name.
    #[getter]
    fn volume(&self) -> &str {
        &self.0.volume
    }

    /// The path in the guest.
    #[getter]
    fn target(&self) -> &str {
        self.0.target.as_str()
    }

    /// Whether writes fail.
    #[getter]
    fn read_only(&self) -> bool {
        self.0.read_only
    }
}

record! {
    "covalence.sandbox"
    /// Ask for resources and network access. A provider refuses what it
    /// cannot enforce.
    ///
    /// Limits and sizes are positive. Hosts are lowercase DNS names. Ask for
    /// either some hosts or general internet access. Without either, all
    /// outbound traffic is denied.
    ///
    /// - gpu, disk_gib and nested_docker shape the machine. nested_docker asks
    ///   for a Docker daemon in the guest.
    /// - mounts name persistent volumes that the operator grants.
    /// - idle_seconds ends the sandbox once it is idle for that long. The
    ///   provider decides what counts as activity.
    /// - suspend_on_idle suspends it instead, and keeps at least its "files", or
    ///   its "memory" with every process too.
    /// - reuse_setup allows a prepared environment instead of a fresh setup.
    /// - extensions are your own requirements. Prefix each name with its owner,
    ///   as in example.com/region.
    Policy(sandbox::Policy) {
        #[new]
        #[pyo3(signature = (*, cpu_millis, memory_mib, https_hosts=vec![], internet=false, gpu=None, disk_gib=None, nested_docker=false, mounts=vec![], idle_seconds=None, suspend_on_idle=None, reuse_setup=false, extensions=None))]
        #[allow(clippy::too_many_arguments)]
        fn new(
            #[pyo3(from_py_with = count)] cpu_millis: u32,
            #[pyo3(from_py_with = count)] memory_mib: u32,
            https_hosts: Vec<String>,
            internet: bool,
            gpu: Option<Gpu>,
            #[pyo3(from_py_with = maybe_count)] disk_gib: Option<u32>,
            nested_docker: bool,
            mounts: Vec<Mount>,
            #[pyo3(from_py_with = maybe_count)] idle_seconds: Option<u32>,
            suspend_on_idle: Option<&str>,
            reuse_setup: bool,
            extensions: Option<BTreeMap<String, String>>,
        ) -> PyResult<Self> {
            let hosts = https_hosts.iter().map(|host| host.parse());
            let policy = sandbox::Policy {
                requirements: Requirements {
                    disk_gib: positive(disk_gib)?,
                    gpu: gpu.map(|gpu| gpu.0),
                    nested_docker,
                    internet,
                    mounts: mounts.into_iter().map(|mount| mount.0).collect(),
                    idle_seconds: positive(idle_seconds)?,
                    suspend_on_idle: suspend_on_idle.map(continuity).transpose()?,
                    reuse_setup,
                    extensions: extensions.unwrap_or_default(),
                },
                cpu_millis: cpu_millis.try_into().map_err(fail)?,
                memory_mib: memory_mib.try_into().map_err(fail)?,
                https_hosts: hosts.collect::<Result<BTreeSet<_>, _>>().map_err(error)?,
            };
            policy.validate().map_err(error)?;
            Ok(Self(policy))
        }

        /// The CPU limit in thousandths of one core.
        #[getter]
        fn cpu_millis(&self) -> u32 { self.0.cpu_millis.get() }

        /// The memory limit in MiB.
        #[getter]
        fn memory_mib(&self) -> u32 { self.0.memory_mib.get() }

        /// The hosts reachable over HTTPS, in byte order.
        #[getter]
        fn https_hosts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
            PyTuple::new(py, self.0.https_hosts.iter().map(|host| host.as_str()).collect::<Vec<_>>())
        }

        /// Whether it asks for general outbound internet access.
        #[getter]
        fn internet(&self) -> bool { self.0.requirements.internet }

        /// The accelerators, or None.
        #[getter]
        fn gpu(&self) -> Option<Gpu> { self.0.requirements.gpu.clone().map(Gpu) }

        /// The writable disk size in GiB, without mounts, or None.
        #[getter]
        fn disk_gib(&self) -> Option<u32> { self.0.requirements.disk_gib.map(Into::into) }

        /// Whether it asks for a Docker daemon in the guest.
        #[getter]
        fn nested_docker(&self) -> bool { self.0.requirements.nested_docker }

        /// The persistent volumes.
        #[getter]
        fn mounts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
            PyTuple::new(py, self.0.requirements.mounts.iter().cloned().map(Mount))
        }

        /// How long the sandbox can be idle, or None.
        #[getter]
        fn idle_seconds(&self) -> Option<u32> { self.0.requirements.idle_seconds.map(Into::into) }

        /// What to keep of an idle sandbox, "files" or "memory", or None to end it.
        #[getter]
        fn suspend_on_idle(&self) -> Option<&'static str> {
            self.0.requirements.suspend_on_idle.map(kept)
        }

        /// Whether a prepared environment can replace a fresh setup.
        #[getter]
        fn reuse_setup(&self) -> bool { self.0.requirements.reuse_setup }

        /// The requirements that have an owner, by name.
        #[getter]
        fn extensions(&self) -> BTreeMap<String, String> { self.0.requirements.extensions.clone() }
    }
}

record! {
    "covalence.sandbox"
    /// Name one sandbox. Its CID is the sandbox ID.
    ///
    /// Without a nonce, a random one makes a new sandbox. Keep the record and
    /// use it again to retry.
    SandboxRoot(sandbox::SandboxRoot) {
        #[new]
        #[pyo3(signature = (environment, *, task=None, nonce=None))]
        fn new(environment: &PyCid, task: Option<&PyCid>, nonce: Option<PyBackedBytes>) -> PyResult<Self> {
            let root = sandbox::SandboxRoot::new(link(environment)?);
            Ok(Self(sandbox::SandboxRoot {
                task: task.map(link).transpose()?,
                nonce: self::nonce(nonce, root.nonce)?,
                ..root
            }))
        }

        /// The environment the sandbox starts from.
        #[getter]
        fn environment(&self) -> PyCid { cid(self.0.environment) }

        /// The task that controls the sandbox, or None.
        #[getter]
        fn task(&self) -> Option<PyCid> { self.0.task.map(cid) }

        /// The 16 bytes that tell sandboxes of one environment apart.
        #[getter]
        fn nonce<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
            PyBytes::new(py, &self.0.nonce)
        }
    }
}

create_exception!(
    covalence.sandbox,
    SandboxRefusedError,
    errors::Error,
    "The provider will never do this, such as launch a sandbox as described.\n\nreason has the provider's words. They can repeat the spec, so do not log them."
);

create_exception!(
    covalence.sandbox,
    UnsupportedOptionsError,
    SandboxRefusedError,
    "The spec uses options that this provider does not have.\n\noptions names each one. Nothing was started."
);

create_exception!(
    covalence.sandbox,
    SandboxUnavailableError,
    errors::Error,
    "The outcome of the call is unknown. Repeat it with the same name."
);

/// The class that [`failed`] raises.
fn class(error: &provider::Error) -> &'static str {
    match error {
        provider::Error::Config { .. } => "ValueError",
        provider::Error::Unsupported { .. } => "UnsupportedOptionsError",
        error if error.is_refusal() => "SandboxRefusedError",
        _ => "SandboxUnavailableError",
    }
}

fn failed(error: provider::Error) -> PyErr {
    let message = error.to_string();
    Python::attach(|py| {
        let (raised, field, value) = match error {
            provider::Error::Config { .. } => return fail(message),
            provider::Error::Unsupported { options } => (
                UnsupportedOptionsError::new_err(message),
                "options",
                names(py, &options).map(Bound::into_any),
            ),
            provider::Error::Refused { reason } => (
                SandboxRefusedError::new_err(message),
                "reason",
                reason.into_bound_py_any(py),
            ),
            error if error.is_refusal() => return SandboxRefusedError::new_err(message),
            _ => return SandboxUnavailableError::new_err(message),
        };
        let set = value.and_then(|value| raised.value(py).setattr(field, value));
        set.err().unwrap_or(raised)
    })
}

fn names<'py>(
    py: Python<'py>,
    options: &BTreeSet<LaunchOption>,
) -> PyResult<Bound<'py, PyFrozenSet>> {
    PyFrozenSet::new(py, options.iter().map(LaunchOption::as_str))
}

fn options(names: BTreeSet<String>) -> PyResult<BTreeSet<LaunchOption>> {
    let options = names.iter().map(|name| name.parse().map_err(error));
    options.collect()
}

const HEALTH: [Health; 6] = [
    Health::Starting,
    Health::Up,
    Health::Suspending,
    Health::Suspended,
    Health::Ended,
    Health::Missing,
];

const KEPT: [(&str, Continuity); 2] =
    [("files", Continuity::Files), ("memory", Continuity::Memory)];

fn continuity(name: &str) -> PyResult<Continuity> {
    let known = KEPT.iter().find(|(known, _)| *known == name);
    let (_, keeps) = known.ok_or_else(|| fail("expected files or memory"))?;
    Ok(*keeps)
}

fn kept(keeps: Continuity) -> &'static str {
    let known = KEPT.iter().find(|(_, known)| *known == keeps);
    known.expect("every guarantee has a name").0
}

/// Say what a provider can do beyond the calls that every one has.
///
/// - options names the launch options it can enforce.
/// - suspend is what survives a suspend: "files", or "memory" with every
///   process too. None means that it cannot suspend a sandbox.
#[pyclass(frozen, eq, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
struct ProviderCapabilities(provider::ProviderCapabilities);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl ProviderCapabilities {
    #[new]
    #[pyo3(signature = (options, *, suspend=None))]
    fn new(options: BTreeSet<String>, suspend: Option<&str>) -> PyResult<Self> {
        let mut capabilities = provider::ProviderCapabilities::new(self::options(options)?);
        capabilities.suspend = suspend.map(continuity).transpose()?;
        Ok(Self(capabilities))
    }

    /// The launch options it can enforce.
    #[getter]
    fn options<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyFrozenSet>> {
        names(py, &self.0.options)
    }

    /// What survives a suspend, or None if it cannot suspend a sandbox.
    #[getter]
    fn suspend(&self) -> Option<&'static str> {
        self.0.suspend.map(kept)
    }

    /// Return the options the spec uses that are missing here.
    ///
    /// "suspend_on_idle" is missing too if less than it asks for would survive.
    fn missing<'py>(
        &self,
        py: Python<'py>,
        spec: &SandboxSpec,
    ) -> PyResult<Bound<'py, PyFrozenSet>> {
        names(py, &self.0.missing(&spec.0))
    }
}

/// Report on one sandbox.
///
/// - health is "starting", "up", "suspending", "suspended", "ended" or
///   "missing". Only a sandbox that is "up" accepts work.
/// - endpoints has the URL that reaches each exposed port. It is empty unless
///   the sandbox is up, and can change after it was suspended.
#[pyclass(frozen, eq, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
struct Status(provider::Status);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Status {
    #[new]
    #[pyo3(signature = (health, *, endpoints=None))]
    fn new(health: &str, endpoints: Option<BTreeMap<NonZeroU16, String>>) -> PyResult<Self> {
        let known = HEALTH.iter().find(|known| known.as_str() == health);
        let health = known.ok_or_else(|| fail("expected the health of a sandbox"))?;
        Ok(Self(provider::Status {
            health: *health,
            endpoints: endpoints.unwrap_or_default(),
        }))
    }

    /// Whether the sandbox runs.
    #[getter]
    fn health(&self) -> &'static str {
        self.0.health.as_str()
    }

    /// The URL of each exposed port.
    #[getter]
    fn endpoints(&self) -> BTreeMap<NonZeroU16, String> {
        self.0.endpoints.clone()
    }

    fn __repr__(&self) -> String {
        let health = self.health();
        if self.0.endpoints.is_empty() {
            format!("Status('{health}')")
        } else {
            format!("Status('{health}', endpoints={:?})", self.0.endpoints)
        }
    }
}

/// Return the name of the one sandbox of a record, as prefix-cid.
///
/// The same record always gives the same name, so a repeated launch finds the
/// first sandbox. The prefix has at most three lowercase letters or digits.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn sandbox_name(prefix: &str, cid: &PyCid) -> PyResult<String> {
    let name = Name::of(prefix, cid.dasl()?).map_err(error)?;
    Ok(name.to_string())
}

/// Hold everything a provider needs to start a sandbox and its main process.
///
/// It is not a record: secret_env holds secrets, so never store or log it.
///
/// - image is a reference the provider can resolve. Pin a digest.
/// - command runs without a shell, in cwd or else the image's directory.
/// - The provider ends the sandbox lifetime_seconds after it starts, whatever
///   it is doing. Setup and time asleep count. With None, it runs until its
///   main process ends or it is stopped.
/// - The provider gives up unless the sandbox is up startup_seconds after the
///   launch, including any wait for capacity. The launch is then refused, or
///   the sandbox has ended if the launch had already returned.
/// - env, command and labels are never secret. A provider may keep them in
///   templates and snapshots that other sandboxes start from.
/// - secret_env has variables that only this sandbox can ever hold. A provider
///   that would keep them in anything shared refuses.
/// - secrets maps variables to the names of secrets that the provider holds.
/// - identity_url is where the sandbox proves who it is, for example to collect
///   its secrets while it runs. The provider sets the Authorization header of
///   its requests to that host to a short-lived token that it signs and that
///   names the sandbox. The sandbox never holds the token. The service must
///   check it. The policy must let the sandbox reach the host.
/// - ports are the TCP ports to expose. Status.endpoints has their URLs.
/// - labels are for the operator's own tools.
/// - caches names saved environments to start from, best first, if the
///   policy allows reuse_setup.
/// - startup stages files and runs a setup command before the main process.
///
/// Every provider enforces the CPU and memory limits and env.
/// options names everything else that the spec asks for.
#[pyclass(frozen, eq, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
struct SandboxSpec(launch::SandboxSpec);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl SandboxSpec {
    #[new]
    #[pyo3(signature = (image, command, *, policy, lifetime_seconds, startup_seconds=None, cwd=None, env=None, secret_env=None, secrets=None, identity_url=None, ports=None, labels=None, caches=vec![], startup=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        image: String,
        command: Vec<String>,
        policy: &Policy,
        #[pyo3(from_py_with = maybe_count)] lifetime_seconds: Option<u32>,
        #[pyo3(from_py_with = maybe_count)] startup_seconds: Option<u32>,
        cwd: Option<&str>,
        env: Option<BTreeMap<String, String>>,
        secret_env: Option<BTreeMap<String, String>>,
        secrets: Option<BTreeMap<String, String>>,
        identity_url: Option<String>,
        ports: Option<Vec<NonZeroU16>>,
        labels: Option<BTreeMap<String, String>>,
        caches: Vec<String>,
        startup: Option<PyRef<'_, Startup>>,
    ) -> PyResult<Self> {
        let caches = caches.iter().map(|name| name.parse());
        let command = Command {
            cwd: cwd.map(str::parse).transpose().map_err(fail)?,
            env: env.unwrap_or_default(),
            ..Command::new(Argv::new(command).map_err(fail)?)
        };
        let lifetime = positive(lifetime_seconds)?;
        let spec = launch::SandboxSpec {
            secret_env: secret_env.unwrap_or_default(),
            secrets: secrets.unwrap_or_default(),
            identity_url,
            ports: ports.into_iter().flatten().collect(),
            labels: labels.unwrap_or_default(),
            caches: caches.collect::<Result<_, _>>().map_err(error)?,
            startup: startup.map(|startup| startup.0.clone()),
            startup_seconds: positive(startup_seconds)?,
            ..launch::SandboxSpec::new(image, command, policy.0.clone(), lifetime)
        };
        spec.validate().map_err(error)?;
        Ok(Self(spec))
    }

    /// The options that the spec uses, by the name of the field that asks for
    /// each, such as "gpu" or "deny_egress".
    #[getter]
    fn options<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyFrozenSet>> {
        names(py, &self.0.options())
    }

    /// Raise UnsupportedOptionsError if capabilities is missing an option.
    ///
    /// Call this first when you write a provider, so that an option is refused
    /// rather than ignored.
    fn check(&self, capabilities: &ProviderCapabilities) -> PyResult<()> {
        self.0.check(&capabilities.0).map_err(failed)
    }

    /// The image reference.
    #[getter]
    fn image(&self) -> &str {
        &self.0.image
    }

    /// The main program and its arguments.
    #[getter]
    fn command<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        argv(py, &self.0.command.argv)
    }

    /// The directory of the main process, or None for the image's.
    #[getter]
    fn cwd(&self) -> Option<&str> {
        self.0.cwd().map(|cwd| cwd.as_str())
    }

    /// The variables of the main process that are not secret.
    #[getter]
    fn env(&self) -> BTreeMap<String, String> {
        self.0.command.env.clone()
    }

    /// The variables that only this sandbox can hold.
    #[getter]
    fn secret_env(&self) -> BTreeMap<String, String> {
        self.0.secret_env.clone()
    }

    /// The names of the secrets to set variables to, by variable.
    #[getter]
    fn secrets(&self) -> BTreeMap<String, String> {
        self.0.secrets.clone()
    }

    /// Where the sandbox proves who it is, or None.
    #[getter]
    fn identity_url(&self) -> Option<&str> {
        self.0.identity_url.as_deref()
    }

    /// The TCP ports to expose, in order.
    #[getter]
    fn ports<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.0.ports.iter().copied().collect::<Vec<_>>())
    }

    /// The labels for the operator's own tools.
    #[getter]
    fn labels(&self) -> BTreeMap<String, String> {
        self.0.labels.clone()
    }

    /// The startup plan, or None.
    #[getter]
    fn startup(&self) -> Option<Startup> {
        self.0.startup.clone().map(Startup)
    }

    /// The resources and network access.
    #[getter]
    fn policy(&self) -> Policy {
        Policy(self.0.policy.clone())
    }

    /// How long the sandbox can run, or None for until it is stopped.
    #[getter]
    fn lifetime_seconds(&self) -> Option<u32> {
        self.0.lifetime_seconds.map(Into::into)
    }

    /// How long the sandbox can take to be up, or None for no limit.
    #[getter]
    fn startup_seconds(&self) -> Option<u32> {
        self.0.startup_seconds.map(Into::into)
    }

    /// The saved environments to start from, best first.
    #[getter]
    fn caches<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(
            py,
            self.0.caches.iter().map(Name::as_str).collect::<Vec<_>>(),
        )
    }
}

/// A sandbox provider built into Covalence, such as Gateway or Docker.
///
/// Calls block and release the GIL. Threads can share a provider.
#[pyclass(frozen, subclass, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct NativeProvider {
    inner: Arc<dyn SandboxProvider>,
    runtime: tokio::runtime::Runtime,
}

impl NativeProvider {
    fn new(inner: impl SandboxProvider + 'static, name: &'static str) -> PyResult<Self> {
        Ok(Self {
            inner: Arc::new(Traced::new(inner, name).with_error_type(class)),
            runtime: runtime()?,
        })
    }

    fn run<T: Send>(
        &self,
        py: Python<'_>,
        call: impl Future<Output = Result<T, provider::Error>> + Send,
    ) -> PyResult<T> {
        let result = py.detach(|| self.runtime.block_on(call));
        telemetry::interrupted(result.map_err(failed))
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl NativeProvider {
    /// Return what this provider can do.
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities(self.inner.capabilities())
    }

    /// Start a sandbox, unless one of this name exists, and report on it.
    ///
    /// An existing one is returned as it is, whatever the spec says, even if it
    /// is suspended. This can return while the sandbox is starting. Only
    /// SandboxRefusedError is final. After SandboxUnavailableError, repeat the
    /// call with the same name.
    fn launch(&self, py: Python<'_>, name: &str, spec: &SandboxSpec) -> PyResult<Status> {
        let name = name.parse().map_err(error)?;
        self.run(py, self.inner.launch(&name, &spec.0)).map(Status)
    }

    /// Report on the sandbox of this name without waking it.
    fn status(&self, py: Python<'_>, name: &str) -> PyResult<Status> {
        let name = name.parse().map_err(error)?;
        self.run(py, self.inner.status(&name)).map(Status)
    }

    /// End and remove the sandbox of this name. Absence is success.
    fn stop(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        let name = name.parse().map_err(error)?;
        self.run(py, self.inner.stop(&name))
    }

    /// Ask for a sandbox that is up to be suspended, and report on it.
    ///
    /// This can return while state is being saved. A sandbox that is not up is
    /// returned as it is. Raise SandboxRefusedError if capabilities().suspend is
    /// None.
    fn suspend(&self, py: Python<'_>, name: &str) -> PyResult<Status> {
        let name = name.parse().map_err(error)?;
        self.run(py, self.inner.suspend(&name)).map(Status)
    }

    /// Ask for a suspended sandbox to continue, and report on it.
    ///
    /// The same rules hold as for suspend.
    fn resume(&self, py: Python<'_>, name: &str) -> PyResult<Status> {
        let name = name.parse().map_err(error)?;
        self.run(py, self.inner.resume(&name)).map(Status)
    }
}

/// Runs the calls of one object. Threads take turns at its events.
pub(crate) fn runtime() -> PyResult<tokio::runtime::Runtime> {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    Ok(runtime.enable_all().build()?)
}

pub(crate) fn seconds(seconds: f64) -> PyResult<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(fail)
}

/// Run sandboxes through an HTTP sandbox gateway.
///
/// The url needs HTTPS, except on a loopback IP address. Each call is one
/// request that takes at most timeout seconds.
///
/// - options names what the service enforces: by default "caches", "disk_gib",
///   "gpu", "internet" and "lifetime_seconds". It can have any option but
///   "startup". A spec that uses another raises UnsupportedOptionsError before
///   any request.
/// - suspend says what the service keeps of a suspended sandbox, "files" or
///   "memory". By default it cannot suspend one.
#[pyclass(frozen, extends = NativeProvider, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Gateway;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Gateway {
    #[new]
    #[pyo3(signature = (url, token, *, options=None, suspend=None, timeout=30.0))]
    fn new(
        url: &str,
        token: &str,
        options: Option<BTreeSet<String>>,
        suspend: Option<&str>,
        timeout: f64,
    ) -> PyResult<PyClassInitializer<Self>> {
        let mut inner = gateway::Gateway::new(url, token, seconds(timeout)?).map_err(failed)?;
        if let Some(names) = options {
            inner = inner.with_options(self::options(names)?).map_err(failed)?;
        }
        if let Some(keeps) = suspend {
            inner = inner.with_suspend(continuity(keeps)?);
        }
        Ok(PyClassInitializer::from(NativeProvider::new(inner, "gateway")?).add_subclass(Self))
    }
}

/// Run sandboxes as containers of the local Docker daemon.
///
/// It uses the docker command and local images, and never pulls one. Every
/// container can have labels, a cwd, secret_env, no network, any lifetime and a
/// startup limit. A suspend keeps its files and ends its processes. Grant more here:
///
/// - network is a Docker network, such as "bridge". It allows internet access
///   and ports, which are published on 127.0.0.1.
/// - volumes maps the names that a policy can mount to named Docker volumes.
/// - secrets maps the names that a spec can use to their values.
/// - cap_add lists Linux capabilities for root in every container, which has none
///   by default. An entrypoint that changes user needs ["SETUID", "SETGID"], and
///   "KILL" to get SIGTERM on suspend. Only those Docker gives by default are valid.
/// - store is any CasClient. It allows startup plans, whose inputs it holds. A
///   setup command can run for at most setup_timeout seconds.
///
/// Use one Docker for each daemon. A container ends at its deadline, but its
/// processes could prevent that. Call remove_expired regularly.
#[cfg(unix)]
#[pyclass(frozen, extends = NativeProvider, module = "covalence.sandbox")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Docker(Arc<sandboxes::Docker>);

#[cfg(unix)]
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Docker {
    #[new]
    #[pyo3(signature = (*, network=None, volumes=None, secrets=None, cap_add=vec![], store=None, setup_timeout=600.0))]
    fn new(
        network: Option<&str>,
        volumes: Option<BTreeMap<String, String>>,
        secrets: Option<BTreeMap<String, String>>,
        cap_add: Vec<String>,
        store: Option<Bound<'_, PyAny>>,
        setup_timeout: f64,
    ) -> PyResult<PyClassInitializer<Self>> {
        let mut docker = sandboxes::Docker::new();
        if let Some(network) = network {
            docker = docker.with_network(network).map_err(failed)?;
        }
        for (alias, volume) in volumes.unwrap_or_default() {
            docker = docker.grant_volume(&alias, &volume).map_err(failed)?;
        }
        for (name, value) in secrets.unwrap_or_default() {
            docker = docker.grant_secret(&name, &value);
        }
        for capability in cap_add {
            docker = docker.cap_add(&capability).map_err(failed)?;
        }
        if let Some(store) = store {
            docker = docker.with_store(clients::store(store), seconds(setup_timeout)?);
        }
        let docker = Arc::new(docker);
        let provider = NativeProvider::new(docker.clone(), "docker")?;
        Ok(PyClassInitializer::from(provider).add_subclass(Self(docker)))
    }

    /// Remove the sandboxes whose lifetime has ended and return their names.
    fn remove_expired(slf: &Bound<'_, Self>) -> PyResult<Vec<String>> {
        let now = std::time::SystemTime::now().into();
        let provider = slf.as_super().get();
        let removed = provider.run(slf.py(), slf.get().0.remove_expired(now))?;
        Ok(removed.iter().map(ToString::to_string).collect())
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let refused = m.py().get_type::<SandboxRefusedError>();
    refused.setattr("reason", "")?;
    m.add("SandboxRefusedError", refused)?;
    let unsupported = m.py().get_type::<UnsupportedOptionsError>();
    unsupported.setattr("options", PyFrozenSet::empty(m.py())?)?;
    m.add("UnsupportedOptionsError", unsupported)?;
    m.add(
        "SandboxUnavailableError",
        m.py().get_type::<SandboxUnavailableError>(),
    )?;
    m.add_function(wrap_pyfunction!(sandbox_name, m)?)?;
    m.add_class::<Environment>()?;
    m.add_class::<Startup>()?;
    m.add_class::<Policy>()?;
    m.add_class::<SandboxRoot>()?;
    m.add_class::<SandboxSpec>()?;
    m.add_class::<Gpu>()?;
    m.add_class::<Mount>()?;
    m.add_class::<ProviderCapabilities>()?;
    m.add_class::<Status>()?;
    m.add_class::<NativeProvider>()?;
    #[cfg(unix)]
    m.add_class::<Docker>()?;
    m.add_class::<Gateway>()
}
