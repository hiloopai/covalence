//! Python views of the Rust sandbox and task records and their lifecycle.

use std::{collections::BTreeSet, time::SystemTime};

use covalence_app_tasks::{
    self as tasks, Attachments, Link, Record, RootRef,
    event::{self, Admission, Service, Transport},
    sandbox::{self, Argv},
    task,
};
use covalence_lib_python::pyo3::{
    create_exception,
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyDict, PyMapping, PyMappingProxy, PyTuple, PyType},
};

use crate::{
    Class, PyCas, PyCid, PyValue, clients, count, errors, fail, mapping, raise_as, to_native,
};

fn error(error: tasks::Error) -> PyErr {
    match error {
        tasks::Error::Store { source } => clients::cas_error(source),
        tasks::Error::Missing { .. } => raise_as(Class::Store, error),
        error => fail(error),
    }
}

/// Read a stored record: what the store holds is wrong, not the argument.
fn stored(error: tasks::Error) -> PyErr {
    match error {
        tasks::Error::Invalid { .. }
        | tasks::Error::Schema { .. }
        | tasks::Error::Encoding { .. } => raise_as(Class::Integrity, error),
        error => self::error(error),
    }
}

create_exception!(
    covalence.tasks,
    ConflictError,
    errors::Error,
    "The current state does not allow the change."
);

fn conflict(conflict: event::Conflict) -> PyErr {
    ConflictError::new_err(conflict.to_string())
}

fn link<T: TryFrom<Link, Error = tasks::Error>>(cid: &PyCid) -> PyResult<T> {
    cid.dasl()?.try_into().map_err(error)
}

fn cid(link: impl Into<Link>) -> PyCid {
    link.into().into()
}

fn attachments(items: Option<&Bound<'_, PyMapping>>) -> PyResult<Attachments> {
    let items = mapping(items, |item| link(&*item.extract::<PyRef<'_, PyCid>>()?))?;
    let items = items
        .into_iter()
        .map(|(name, item)| name.parse().map(|name| (name, item)));
    let items: Vec<_> = items.collect::<Result<_, _>>().map_err(fail)?;
    Attachments::new(items).map_err(error)
}

fn items<'py>(py: Python<'py>, items: &Attachments) -> PyResult<Bound<'py, PyMappingProxy>> {
    let dict = PyDict::new(py);
    for (name, item) in items.iter() {
        dict.set_item(name.as_str(), cid(item))?;
    }
    Ok(PyMappingProxy::new(py, dict.as_mapping()))
}

fn nonce(bytes: Option<PyBackedBytes>, random: [u8; 16]) -> PyResult<[u8; 16]> {
    let given = bytes.map(|bytes| bytes[..].try_into());
    given
        .unwrap_or(Ok(random))
        .map_err(|_| fail("a nonce has 16 bytes"))
}

// Each wrapper converts Python arguments and exposes read-only fields. The
// DrislModel methods use the same Rust schema as native callers.
macro_rules! record {
    ($(#[$doc:meta])* $name:ident($inner:ty) { $($method:item)* }) => {
        $(#[$doc])*
        #[pyclass(frozen, eq, hash, module = "covalence.tasks")]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        #[derive(PartialEq, Eq, Hash)]
        struct $name($inner);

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
                    return Err(fail("task records require strict validation"));
                }
                <$inner>::from_value(PyValue::new(obj)?.inner).map(Self).map_err(error)
            }

            $($method)*
        }
    };
}

record! {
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
            let argv = |argv: &Argv| {
                PyTuple::new(py, std::iter::once(argv.program()).chain(argv.args().iter().map(String::as_str)).collect::<Vec<_>>())
            };
            self.0.setup.as_ref().map(argv).transpose()
        }

        /// The input items by relative path.
        #[getter]
        fn inputs<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            items(py, &self.0.inputs)
        }
    }
}

record! {
    /// Ask for resources and network access. A host can grant less.
    ///
    /// Both limits are positive. Hosts are lowercase DNS names. Use
    /// model_validate for additional launch requirements.
    Policy(sandbox::Policy) {
        #[new]
        #[pyo3(signature = (*, cpu_millis, memory_mib, https_hosts=vec![]))]
        fn new(
            #[pyo3(from_py_with = count)] cpu_millis: u32,
            #[pyo3(from_py_with = count)] memory_mib: u32,
            https_hosts: Vec<String>,
        ) -> PyResult<Self> {
            let hosts = https_hosts.iter().map(|host| host.parse());
            Ok(Self(sandbox::Policy {
                requirements: Default::default(),
                cpu_millis: cpu_millis.try_into().map_err(fail)?,
                memory_mib: memory_mib.try_into().map_err(fail)?,
                https_hosts: hosts.collect::<Result<BTreeSet<_>, _>>().map_err(error)?,
            }))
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
    }
}

record! {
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

record! {
    /// Link a program that does a task's work and its public configuration.
    ///
    /// Never link a secret. Anyone who can read the task can read these.
    Harness(task::Harness) {
        #[new]
        fn new(package: &PyCid, config: &PyCid) -> PyResult<Self> {
            Ok(Self(task::Harness { package: link(package)?, config: link(config)? }))
        }

        /// The program's files.
        #[getter]
        fn package(&self) -> PyCid { cid(self.0.package) }

        /// The program's public configuration.
        #[getter]
        fn config(&self) -> PyCid { cid(self.0.config) }
    }
}

record! {
    /// Describe a task's inputs. Any number of tasks can share one spec.
    TaskSpec(task::TaskSpec) {
        #[new]
        #[pyo3(signature = (environment, harness, attachments=None))]
        fn new(
            environment: &PyCid,
            harness: &PyCid,
            attachments: Option<&Bound<'_, PyMapping>>,
        ) -> PyResult<Self> {
            Ok(Self(task::TaskSpec {
                environment: link(environment)?,
                harness: link(harness)?,
                attachments: self::attachments(attachments)?,
            }))
        }

        /// The environment of the task's sandbox.
        #[getter]
        fn environment(&self) -> PyCid { cid(self.0.environment) }

        /// The program that does the work.
        #[getter]
        fn harness(&self) -> PyCid { cid(self.0.harness) }

        /// The attached items by relative path.
        #[getter]
        fn attachments<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            items(py, &self.0.attachments)
        }
    }
}

record! {
    /// Name one run of a spec. Its CID is the task ID.
    ///
    /// Without a nonce, a random one makes a new run. Keep the record and use
    /// it again to retry.
    TaskRoot(task::TaskRoot) {
        #[new]
        #[pyo3(signature = (spec, *, nonce=None))]
        fn new(spec: &PyCid, nonce: Option<PyBackedBytes>) -> PyResult<Self> {
            let root = task::TaskRoot::new(link(spec)?);
            Ok(Self(task::TaskRoot { nonce: self::nonce(nonce, root.nonce)?, ..root }))
        }

        /// Return the root of the task's own sandbox.
        ///
        /// Pass the environment that the task's spec links.
        fn sandbox(&self, environment: &PyCid) -> PyResult<SandboxRoot> {
            self.0.sandbox(link(environment)?).map(SandboxRoot).map_err(error)
        }

        /// The task's spec.
        #[getter]
        fn spec(&self) -> PyCid { cid(self.0.spec) }

        /// The 16 bytes that tell runs of one spec apart.
        #[getter]
        fn nonce<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
            PyBytes::new(py, &self.0.nonce)
        }
    }
}

record! {
    /// Link data to the schema that says how to read it.
    Item(tasks::Item) {
        #[new]
        fn new(schema: &PyCid, data: &PyCid) -> PyResult<Self> {
            Ok(Self(tasks::Item { schema: link(schema)?, data: link(data)? }))
        }

        /// The schema of the data.
        #[getter]
        fn schema(&self) -> PyCid { cid(self.0.schema) }

        /// The data.
        #[getter]
        fn data(&self) -> PyCid { cid(self.0.data) }
    }
}

record! {
    /// Record one change to a sandbox or task.
    ///
    /// Fields that the kind of event does not have are None.
    Event(event::Event<RootRef>) {
        /// Ask for "ready", "suspended" or "closed".
        ///
        /// Closing requires a reason.
        /// The initial request needs a timezone-aware deadline.
        /// Increment epoch on each wake.
        #[staticmethod]
        #[pyo3(signature = (root, state, *, reason=None, expires_at=None, epoch=0))]
        fn requested(
            root: &PyCid,
            state: &str,
            reason: Option<&str>,
            expires_at: Option<SystemTime>,
            #[pyo3(from_py_with=count)] epoch:u32,
        ) -> PyResult<Self> {
            let event = event::Event::Requested { epoch,
                root: link(root)?,
                state: state.parse().map_err(fail)?,
                reason: reason.map(str::parse).transpose().map_err(fail)?,
                expires_at: expires_at.map(Into::into),
            };
            // Check that the reason fits the state.
            event.to_value().map_err(error)?;
            Ok(Self(event))
        }

        /// Report that the provider reached a requested state.
        #[staticmethod]
        #[pyo3(signature=(state, *, epoch=0))]
        fn settled(state: &str, #[pyo3(from_py_with=count)] epoch:u32) -> PyResult<Self> {
            Ok(Self(event::Event::Settled { epoch, state: state.parse().map_err(fail)? }))
        }

        /// Begin the next numbered turn with its input.
        #[staticmethod]
        fn began(#[pyo3(from_py_with=count)] turn:u32,input:&PyCid) -> PyResult<Self> {
            Ok(Self(event::Event::Began { turn:turn.try_into().map_err(fail)?, input:link(input)? }))
        }

        /// Finish a running turn with an optional answer.
        #[staticmethod]
        #[pyo3(signature=(turn,output=None))]
        fn finished(#[pyo3(from_py_with=count)] turn:u32,output:Option<&PyCid>) -> PyResult<Self> {
            Ok(Self(event::Event::Finished { turn:turn.try_into().map_err(fail)?, output:output.map(link).transpose()? }))
        }

        /// Record a confirmed lease extension.
        #[staticmethod]
        fn renewed(expires_at:SystemTime) -> Self {
            Self(event::Event::Renewed { expires_at:expires_at.into() })
        }

        /// Report an attached item.
        #[staticmethod]
        fn linked(item: &PyCid) -> PyResult<Self> {
            Ok(Self(event::Event::Linked { item: link(item)? }))
        }

        /// The kind of lifecycle change.
        #[getter]
        fn kind(&self) -> &'static str {
            match self.0 {
                event::Event::Requested { .. } => "requested",
                event::Event::Settled { .. } => "settled",
                event::Event::Linked { .. } => "linked",
                event::Event::Began { .. } => "began",
                event::Event::Finished { .. } => "finished",
                event::Event::Renewed { .. } => "renewed",
            }
        }

        /// The sandbox or task of a request.
        #[getter]
        fn root(&self) -> Option<PyCid> {
            match self.0 {
                event::Event::Requested { root, .. } => Some(cid(root)),
                _ => None,
            }
        }

        /// The state requested or settled.
        #[getter]
        fn state(&self) -> Option<String> {
            match self.0 {
                event::Event::Requested { state, .. } | event::Event::Settled { state, .. } => Some(state.to_string()),
                _ => None,
            }
        }

        /// Why a request closes.
        #[getter]
        fn reason(&self) -> Option<String> {
            match self.0 {
                event::Event::Requested { reason, .. } => reason.map(|reason| reason.to_string()),
                _ => None,
            }
        }

        /// The requested or renewed deadline in UTC.
        #[getter]
        fn expires_at(&self) -> Option<SystemTime> {
            match self.0 {
                event::Event::Requested { expires_at, .. } => expires_at.map(Into::into),
                event::Event::Renewed { expires_at } => Some(expires_at.into()),
                _ => None,
            }
        }

        /// The attached item.
        #[getter]
        fn item(&self) -> Option<PyCid> {
            match self.0 {
                event::Event::Linked { item } => Some(cid(item)),
                _ => None,
            }
        }
    }
}

/// Compute the state of one sandbox or task from its events in order.
///
/// One request is pending at a time. Closing overtakes a pending request and
/// takes effect at once. Closed is final.
#[pyclass(module = "covalence.tasks")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Lifecycle(event::Lifecycle<RootRef>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Lifecycle {
    #[new]
    fn new(root: &PyCid) -> PyResult<Self> {
        Ok(Self(event::Lifecycle::new(link(root)?)))
    }

    /// Return whether a request for a state is new, or repeats the last one.
    ///
    /// Append nothing for a repeat. Raise ConflictError if it is not allowed.
    fn admit(&self, state: &str) -> PyResult<bool> {
        let admission = self.0.admit(state.parse().map_err(fail)?);
        Ok(admission.map_err(conflict)? == Admission::New)
    }

    /// Apply the next event.
    ///
    /// Raise ConflictError and change nothing if the state does not allow it.
    /// When a late settled event is refused, release what it allocated.
    fn apply(&mut self, event: &Event) -> PyResult<()> {
        self.0.apply(&event.0).map_err(conflict)
    }

    /// The sandbox or task.
    #[getter]
    fn root(&self) -> PyCid {
        cid(self.0.root())
    }

    /// The current state, or None before the first request.
    #[getter]
    fn state(&self) -> Option<String> {
        self.0.state().map(|state| state.to_string())
    }

    /// Number of turns started.
    #[getter]
    fn turns(&self) -> u32 {
        self.0.turns()
    }

    /// Number of wakes requested.
    #[getter]
    fn epoch(&self) -> u32 {
        self.0.epoch()
    }

    /// The running turn, or None.
    #[getter]
    fn active(&self) -> Option<u32> {
        self.0.active().map(|n| n.get())
    }

    /// The last state asked for, or None before the first request.
    #[getter]
    fn requested(&self) -> Option<String> {
        self.0.requested().map(|goal| goal.to_string())
    }

    /// Whether the provider confirmed the last request.
    #[getter]
    fn is_settled(&self) -> bool {
        self.0.is_settled()
    }

    /// Why it closed, or None.
    #[getter]
    fn reason(&self) -> Option<String> {
        self.0.reason().map(|reason| reason.to_string())
    }

    /// When it expires, in UTC, or None before the first request.
    #[getter]
    fn expires_at(&self) -> Option<SystemTime> {
        self.0.expires_at().map(Into::into)
    }

    /// The attached items, in order and without repeats.
    #[getter]
    fn items<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let items = self.0.items().iter().map(|item| cid(*item));
        PyTuple::new(py, items.collect::<Vec<_>>())
    }
}

/// Read and write what a client sees of a sandbox or task, as JSON over HTTP.
///
/// Services are (name, transports) pairs. A transport is "wt" for
/// WebTransport, "ws" for WebSocket or another name that the host uses.
/// Links are CID text in the JSON.
#[pyclass(frozen, eq, module = "covalence.tasks")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
struct View(event::View<RootRef>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl View {
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (id, state, *, expires_at, can_suspend, services, head, position))]
    fn new(
        id: &PyCid,
        state: &str,
        expires_at: SystemTime,
        can_suspend: bool,
        services: Vec<(String, Vec<String>)>,
        head: &PyCid,
        #[pyo3(from_py_with = count)] position: u64,
    ) -> PyResult<Self> {
        let service = |(name, transports): (String, Vec<String>)| Service {
            name,
            transports: transports.into_iter().map(Transport::from).collect(),
        };
        Ok(Self(event::View {
            id: link(id)?,
            state: state.parse().map_err(fail)?,
            expires_at: expires_at.into(),
            can_suspend,
            services: services.into_iter().map(service).collect(),
            head: link(head)?,
            position: position.try_into().map_err(fail)?,
        }))
    }

    /// Parse JSON. Unknown and missing fields raise ValueError.
    #[staticmethod]
    fn from_json(text: &str) -> PyResult<Self> {
        serde_json::from_str(text).map(Self).map_err(fail)
    }

    /// The JSON text.
    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.0).map_err(fail)
    }

    /// The sandbox or task.
    #[getter]
    fn id(&self) -> PyCid {
        cid(self.0.id)
    }

    /// The current state.
    #[getter]
    fn state(&self) -> String {
        self.0.state.to_string()
    }

    /// When it expires, in UTC.
    #[getter]
    fn expires_at(&self) -> SystemTime {
        self.0.expires_at.into()
    }

    /// Whether it can be suspended.
    #[getter]
    fn can_suspend(&self) -> bool {
        self.0.can_suspend
    }

    /// The services it offers, with the transports each accepts.
    #[getter]
    fn services(&self) -> Vec<(&str, Vec<&str>)> {
        let services = self.0.services.iter();
        services
            .map(|service| {
                let transports = service.transports.iter().map(Transport::as_str);
                (service.name.as_str(), transports.collect())
            })
            .collect()
    }

    /// The latest stored event.
    #[getter]
    fn head(&self) -> PyCid {
        cid(self.0.head)
    }

    /// The place of that event in the log.
    #[getter]
    fn position(&self) -> u64 {
        self.0.position.get()
    }
}

/// A task with every record its specification links, read before it starts.
#[pyclass(frozen, module = "covalence.tasks")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct ResolvedTask(task::ResolvedTask);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl ResolvedTask {
    /// Read a task and check each record against its link and schema.
    ///
    /// The image, the harness content, and the schema and data of each item
    /// only need to exist. A missing block raises StoreError. A corrupt block
    /// or a link to another kind of record raises IntegrityError.
    #[staticmethod]
    fn load(py: Python<'_>, cas: &PyCas, task: &PyCid) -> PyResult<Self> {
        let id = link(task)?;
        let task = py.detach(|| task::ResolvedTask::load(&cas.inner, id));
        task.map(Self).map_err(stored)
    }

    /// The task's root.
    #[getter]
    fn root(&self) -> TaskRoot {
        TaskRoot(self.0.root.clone())
    }

    /// The root of the task's sandbox.
    #[getter]
    fn sandbox(&self) -> SandboxRoot {
        SandboxRoot(self.0.sandbox.clone())
    }

    /// The task's spec.
    #[getter]
    fn spec(&self) -> TaskSpec {
        TaskSpec(self.0.spec.clone())
    }

    /// The spec's harness.
    #[getter]
    fn harness(&self) -> Harness {
        Harness(self.0.harness)
    }

    /// The spec's environment.
    #[getter]
    fn environment(&self) -> Environment {
        Environment(self.0.workspace.environment)
    }

    /// The environment's startup plan.
    #[getter]
    fn startup(&self) -> Startup {
        Startup(self.0.workspace.startup.clone())
    }

    /// The environment's policy.
    #[getter]
    fn policy(&self) -> Policy {
        Policy(self.0.workspace.policy.clone())
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("ConflictError", m.py().get_type::<ConflictError>())?;
    m.add_class::<Environment>()?;
    m.add_class::<Startup>()?;
    m.add_class::<Policy>()?;
    m.add_class::<SandboxRoot>()?;
    m.add_class::<Harness>()?;
    m.add_class::<TaskSpec>()?;
    m.add_class::<TaskRoot>()?;
    m.add_class::<Item>()?;
    m.add_class::<Event>()?;
    m.add_class::<Lifecycle>()?;
    m.add_class::<TaskHistory>()?;
    m.add_class::<View>()?;
    m.add_class::<ResolvedTask>()
}

/// Open a pinned task event index or start an empty one.
#[pyclass(module = "covalence.tasks")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct TaskHistory(Box<tasks::history::History<RootRef>>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl TaskHistory {
    #[new]
    #[pyo3(signature = (cas, root, head=None))]
    fn new(py: Python<'_>, cas: &PyCas, root: &PyCid, head: Option<&PyCid>) -> PyResult<Self> {
        let id = link(root)?;
        let head = head.map(PyCid::dasl).transpose()?;
        py.detach(|| tasks::history::History::open(cas.inner.clone(), id, head))
            .map(|h| Self(Box::new(h)))
            .map_err(crate::events::error)
    }

    /// The index root, readable by covalence.events.EventIndex.
    #[getter]
    fn head(&self) -> PyCid {
        use covalence_cas_history::events::EventIndex;
        self.0.index().root().into()
    }

    /// An independent copy of the lifecycle at this head.
    #[getter]
    fn lifecycle(&self) -> Lifecycle {
        Lifecycle(self.0.lifecycle().clone())
    }

    /// Store a change and return the new index root.
    fn append(&mut self, py: Python<'_>, event: &Event) -> PyResult<PyCid> {
        py.detach(|| self.0.append(&event.0))
            .map(Into::into)
            .map_err(|error| match error {
                covalence_cas_history::events::Error::Callback { ref source }
                    if let Some(change) = source.downcast_ref::<event::Conflict>() =>
                {
                    conflict(*change)
                }
                other => crate::events::error(other),
            })
    }
}
