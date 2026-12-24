#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

pub mod capabilities;
#[cfg(feature = "gateway")]
pub mod gateway;
pub mod item;
pub mod launch;
pub mod provider;
pub mod sandbox;
mod traced;

#[cfg(all(feature = "host", unix))]
mod docker;
#[cfg(all(feature = "host", unix))]
pub use docker::{Docker, DockerChild};

pub use covalence_cas_client::record::{Error, Link, Record, Reference};
pub use item::{Attachments, Item, RelativeName};
pub use traced::Traced;

/// UTC instant used for provider leases.
pub type Timestamp = chrono::DateTime<chrono::Utc>;
/// Identity of a sandbox, independent of the machine running it.
pub type SandboxId = Reference<sandbox::SandboxRoot>;
/// A link to the initial environment.
pub type EnvironmentRef = Reference<sandbox::Environment>;
/// A link to a startup plan.
pub type StartupRef = Reference<sandbox::Startup>;
/// A link to resource and access requirements.
pub type PolicyRef = Reference<sandbox::Policy>;
/// A link to a schema and data pair.
pub type ItemRef = Reference<Item>;
/// A link to raw bytes or a record such as a chunked file.
pub type ContentRef = Reference<(), true>;

/// Marks the identity of a task that owns a sandbox.
pub enum Owner {}
/// Marks a provider image record.
pub enum Image {}
/// Marks an item schema.
pub enum Schema {}
/// A link to the owning task.
pub type TaskId = Reference<Owner>;
/// A link to an image selected by the operator.
pub type ImageRef = Reference<Image>;
/// A link to the schema of an item.
pub type SchemaRef = Reference<Schema>;

fn invalid(field: &'static str, reason: &'static str) -> Error {
    Error::Invalid { field, reason }
}
