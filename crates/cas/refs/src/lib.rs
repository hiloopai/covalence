#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod cell;
mod memory;
#[cfg(feature = "s3")]
pub mod s3;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use std::{fmt, num::NonZeroUsize, str::FromStr, sync::Arc};

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::{MaybeSend, MaybeSync};
use covalence_lib_error::{BoxError, snafu::Snafu};

pub use memory::MemoryRefs;

/// What a name points at: the CID of an immutable block.
pub type Root = Cid<Bdasl>;

/// The longest name, in bytes.
pub const MAX_NAME_BYTES: usize = 256;

/// The state of a name that a write expects to find.
///
/// Compare versions only for equality, and only at the name they were read for.
///
/// ```
/// use covalence_cas_refs::Version;
/// let version = Version { epoch: 10, generation: 3 };
/// assert_eq!(version.to_string(), "a-3");
/// assert_eq!("a-3".parse(), Ok(version));
/// assert!("a-03".parse::<Version>().is_err());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Version {
    /// A random number that tells apart stores, or lives of one store, whose
    /// generations could repeat.
    pub epoch: u64,
    /// How many writes the name has had in this epoch.
    pub generation: u64,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:x}-{}", self.epoch, self.generation)
    }
}

/// The text is not a [`Version`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("not a ref version"))]
pub struct InvalidVersion;

impl FromStr for Version {
    type Err = InvalidVersion;

    fn from_str(text: &str) -> Result<Self, InvalidVersion> {
        let (epoch, generation) = text.split_once('-').ok_or(InvalidVersion)?;
        let version = Self {
            epoch: u64::from_str_radix(epoch, 16).map_err(|_| InvalidVersion)?,
            generation: generation.parse().map_err(|_| InvalidVersion)?,
        };
        // One version has one text, so that text can be compared too.
        if version.to_string() == text {
            Ok(version)
        } else {
            Err(InvalidVersion)
        }
    }
}

/// What a name points at, and the version to expect when moving it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Head {
    /// The current root.
    pub root: Root,
    /// The version that the write of this root gave the name.
    pub version: Version,
}

/// Why a call did not succeed.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// The name was not in the state the write expects. Nothing changed.
    #[snafu(display("the ref {}", if current.is_some() { "is at another version" } else { "does not exist" }))]
    Conflict {
        /// The head that the write found, or `None` if the name had none.
        current: Option<Head>,
    },
    /// The name is empty or longer than [`MAX_NAME_BYTES`].
    #[snafu(display("a ref name has 1 to {MAX_NAME_BYTES} bytes"))]
    Name,
    /// The name has used every version. Nothing changed.
    #[snafu(display("the ref has no versions left"))]
    Exhausted,
    /// The storage failed. A write may have been applied.
    #[snafu(display("ref storage: {source}"))]
    Backend {
        /// The store's own error.
        source: BoxError,
    },
}

/// Names for immutable roots, moved by compare-and-swap.
///
/// The [crate] page has the rules that every store keeps. The trait is object
/// safe, so hold a store as `Arc<dyn Refs>`.
pub trait Refs: MaybeSend + MaybeSync {
    /// The head of `name`, or `None` if it was never created or is deleted.
    fn get(&self, name: &str) -> Result<Option<Head>, Error>;

    /// Point `name` at `root` if it has no head, and return the new head.
    fn create(&self, name: &str, root: Root) -> Result<Head, Error>;

    /// Point `name` at `root` if it is at version `expected`, and return the
    /// new head.
    ///
    /// The version changes even if the root does not.
    fn compare_and_swap(&self, name: &str, expected: Version, root: Root) -> Result<Head, Error>;

    /// Remove the head of `name` if it is at version `expected`.
    fn delete(&self, name: &str, expected: Version) -> Result<(), Error>;

    /// The first `limit` heads whose names start with `prefix` and sort after
    /// `after`, in byte order of their names.
    ///
    /// - An empty `prefix` or `after` leaves nothing out.
    /// - Fewer than `limit` heads means there are no more. Pass the last name
    ///   as `after` to continue.
    /// - Pages are not a snapshot: a write between two calls can show in the
    ///   second.
    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error>;
}

/// A shared store is a store.
impl<T: Refs + ?Sized> Refs for Arc<T> {
    fn get(&self, name: &str) -> Result<Option<Head>, Error> {
        (**self).get(name)
    }

    fn create(&self, name: &str, root: Root) -> Result<Head, Error> {
        (**self).create(name, root)
    }

    fn compare_and_swap(&self, name: &str, expected: Version, root: Root) -> Result<Head, Error> {
        (**self).compare_and_swap(name, expected, root)
    }

    fn delete(&self, name: &str, expected: Version) -> Result<(), Error> {
        (**self).delete(name, expected)
    }

    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error> {
        (**self).list(prefix, after, limit)
    }
}

fn check_name(name: &str) -> Result<(), Error> {
    if (1..=MAX_NAME_BYTES).contains(&name.len()) {
        Ok(())
    } else {
        Err(Error::Name)
    }
}

#[cfg(any(feature = "s3", feature = "sqlite"))]
fn backend(source: impl Into<BoxError>) -> Error {
    Error::Backend {
        source: source.into(),
    }
}
