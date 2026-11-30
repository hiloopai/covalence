#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod build;
mod content;
pub mod counting;
mod error;
pub mod fault;
mod fsx;
mod journal;
mod layered;
pub mod receipt;
mod spool;
mod store;
mod timestamps;
mod types;
mod workspace;

pub use error::Error;
pub use store::{HostedCheckpoint, Store};
pub use types::{
    ApplyEdit, ApplyRequest, Attr, Basis, Closure, Commit, Cut, CutState, Durability,
    DurabilityClass, GENERATION, Info, Ino, Kind, LocalClosure, Op, Outcome, Overlay, ROOT,
    Receipt, RequestId, SnapshotRequest, TimeUpdate, WorkspaceId, WriterCutoff,
};
pub use workspace::{Recovery, Workspace};
