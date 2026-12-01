#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![forbid(unsafe_code)]

mod error;
mod index;
mod read;
mod schema;
mod snapshot;
mod update;

pub use covalence_sqlite_cas::Options as SnapshotOptions;
pub use error::Error;
pub use index::Index;
pub use read::Query;
pub use schema::{Document, MAX_FIELDS, Schema, Tokenizer};
pub use snapshot::Snapshot;
pub use update::{Change, Checkpoint, DocId, Entry, Hit, Outcome, Update};
