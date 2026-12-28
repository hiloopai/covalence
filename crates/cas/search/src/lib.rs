#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

#[path = "tantivy.rs"]
mod backend;
pub mod bundle;
mod deleted;
mod document;
mod engine;
mod error;
mod manifest;
mod merge;
mod policy;
mod query;
mod store;

pub use backend::DefaultEngine;
pub use deleted::Deleted;
pub use document::{Batch, DocId, Document, MAX_NAME_BYTES, MAX_TERM_BYTES, Schema, Token, words};
pub use engine::{Engine, Live};
pub use error::Error;
pub use manifest::{Manifest, Root, Segment};
pub use merge::Merge;
pub use policy::Policy;
pub use query::{Hit, Key, Position, Query, Sort};
pub use store::{SegmentStore, Snapshot};
