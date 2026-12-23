#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

pub mod event;
#[cfg(feature = "history")]
pub mod history;
pub mod task;

pub use covalence_app_sandbox::{
    Attachments, ContentRef, EnvironmentRef, Error, ImageRef, Item, ItemRef, Link, PolicyRef,
    Record, Reference, RelativeName, SandboxId, SchemaRef, StartupRef, TaskId, Timestamp, item,
    sandbox,
};

/// Link to a stored harness package and configuration.
pub type HarnessRef = Reference<task::Harness>;
/// Link to the inputs of a task.
pub type SpecRef = Reference<task::TaskSpec>;
/// Link to a task or sandbox where no static distinction is available.
pub type RootRef = Reference<()>;
/// Link to a stored lifecycle change.
pub type EventRef = Reference<event::Event<RootRef>>;

/// An identity supported by the lifecycle projection.
pub trait RootId:
    Copy
    + Eq
    + std::fmt::Debug
    + std::fmt::Display
    + Into<Link>
    + covalence_lib_serde::Serialize
    + covalence_lib_serde::serde::de::DeserializeOwned
{
}
impl RootId for TaskId {}
impl RootId for SandboxId {}
impl RootId for RootRef {}

fn invalid(field: &'static str, reason: &'static str) -> Error {
    Error::Invalid { field, reason }
}
