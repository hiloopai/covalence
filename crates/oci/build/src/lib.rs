#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

pub mod builder;
#[cfg(all(feature = "buildkit", unix))]
mod buildkit;
mod builds;
mod record;

#[cfg(all(feature = "buildkit", unix))]
pub use buildkit::BuildKit;
pub use builds::Builds;
pub use covalence_cas_client::record::{Record, Reference};
pub use covalence_cas_oci::Recipe;
pub use covalence_oci_spec::PinnedImage;
pub use record::{Build, BuildRef, RecipeRef};
