//! Tasks: a harness and its inputs, run in a sandbox of their own.

use covalence_cas_client::record::require;
use covalence_cas_trait::Get;
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{
    Attachments, ContentRef, EnvironmentRef, Error, HarnessRef, Record, SpecRef, TaskId, invalid,
    item::require_items,
    sandbox::{SandboxRoot, Workspace},
};

/// The program that does a task's work, usually an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Harness {
    /// The files of the program.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub package: ContentRef,
    /// Its public configuration. Never link a secret: anyone who can read the
    /// task can read this.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub config: ContentRef,
}

impl Record for Harness {
    type Ref = HarnessRef;
    const NAME: &'static str = "harness";
}

/// The inputs of a task. Any number of tasks can share one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct TaskSpec {
    /// What the task's sandbox starts from.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub environment: EnvironmentRef,
    /// The program that does the work.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub harness: HarnessRef,
    /// Items for the harness, by name.
    #[cfg_attr(feature = "typescript", tsify(type = "Attachment[]"))]
    pub attachments: Attachments,
}

impl Record for TaskSpec {
    type Ref = SpecRef;
    const NAME: &'static str = "spec";
}

/// The record that names one task.
///
/// Keep the root and use it again to retry a request: the same root is the
/// same task. A new nonce makes another run of the same spec.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", tag = "kind", rename = "task")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct TaskRoot {
    /// The task's inputs.
    #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
    pub spec: SpecRef,
    /// Random bytes that tell runs of one spec apart.
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "typescript", tsify(type = "Uint8Array"))]
    pub nonce: [u8; 16],
}

impl TaskRoot {
    /// Name a new run of a spec with a random nonce.
    pub fn new(spec: SpecRef) -> Self {
        Self {
            spec,
            nonce: covalence_lib_rand::random(),
        }
    }

    /// The root of the task's own sandbox. It has the task's nonce, so a
    /// retry names the same sandbox.
    ///
    /// Pass the environment that the task's spec links.
    pub fn sandbox(&self, environment: EnvironmentRef) -> Result<SandboxRoot, Error> {
        Ok(SandboxRoot {
            environment,
            task: Some(self.link()?),
            nonce: self.nonce,
        })
    }
}

impl Record for TaskRoot {
    type Ref = TaskId;
    const NAME: &'static str = "task";
}

/// A task with the records it links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTask {
    /// The task's root.
    pub root: TaskRoot,
    /// The root of the task's sandbox.
    pub sandbox: SandboxRoot,
    /// The task's spec.
    pub spec: TaskSpec,
    /// The spec's harness.
    pub harness: Harness,
    /// The spec's environment.
    pub workspace: Workspace,
}

impl ResolvedTask {
    /// Read a task's whole specification before starting it.
    ///
    /// - Each record is checked against its link and schema, so a link to
    ///   another kind of record is an error.
    /// - The image, the harness content, and the schema and data of each item
    ///   only need to exist.
    pub fn load(store: &(impl Get + ?Sized), id: TaskId) -> Result<Self, Error> {
        let root = TaskRoot::load(store, id)?;
        let spec = TaskSpec::load(store, root.spec)?;
        let harness = Harness::load(store, spec.harness)?;
        require(store, "harness package", harness.package)?;
        require(store, "harness config", harness.config)?;
        require_items(store, &spec.attachments)?;
        let workspace = Workspace::load(store, spec.environment)?;
        let staged = workspace.startup.inputs.iter();
        // Both lists are staged in the workspace, so check them together.
        Attachments::new(
            staged
                .chain(spec.attachments.iter())
                .map(|(name, item)| (name.clone(), item)),
        )
        .map_err(|_| invalid("attachments", "a name collides with a startup input"))?;
        Ok(Self {
            sandbox: root.sandbox(spec.environment)?,
            root,
            spec,
            harness,
            workspace,
        })
    }
}
