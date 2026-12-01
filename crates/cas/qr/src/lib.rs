#![deny(missing_docs)]
#![doc = include_str!("../README.md")]

mod http;
mod render;
mod resolve;
mod tag;

pub use http::{DEFAULT_BODY_LIMIT, HttpCas, HttpError};
pub use render::{Budget, Ecc, RenderError, Symbol};
pub use resolve::{
    AssemblyInspection, ClaimSource, Inspection, ObjectInspection, ObservationInspection,
    ParentEvidence, Registry, ResolveError, resolve, resolve_text,
};
pub use tag::{
    Alias, Assembly, DEFAULT_ORIGIN, Object, Observation, Origin, Selector, Step, Tag, TagError,
};
