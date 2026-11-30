#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![cfg(target_os = "linux")]

mod harvest;
mod image;
mod mounted;

pub use harvest::{Cut, SpecialFiles, harvest};
pub use mounted::{Base, Workspace};

use covalence_cas_vfs::{Delta, Tree, apply, diff};
use covalence_lib_error::snafu::Snafu;

/// A canonical filesystem delta with the VFS wire encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FsDeltaV1(Delta);

impl FsDeltaV1 {
    /// Read the canonical DRISL record.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let delta = Delta::decode(bytes)?;
        if delta.encode() != bytes {
            return Err(Error::NonCanonical);
        }
        Ok(Self(delta))
    }

    /// Encode the record in DRISL.
    pub fn encode(self) -> Vec<u8> {
        self.0.encode()
    }

    /// Replay the delta and verify that diffing its endpoints yields the same record.
    pub fn restore(self, basis: &Tree) -> Result<Tree, Error> {
        let result = apply(basis, &self.0)?;
        if diff(basis, &result)?.1 != self.0 {
            return Err(Error::NonCanonical);
        }
        Ok(result)
    }
}

impl From<Delta> for FsDeltaV1 {
    fn from(delta: Delta) -> Self {
        Self(delta)
    }
}

impl From<FsDeltaV1> for Delta {
    fn from(delta: FsDeltaV1) -> Self {
        delta.0
    }
}

/// A failure to mount, harvest, or replay a workspace.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A filesystem operation failed.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// A tree operation failed.
    #[snafu(context(false), display("{source}"))]
    Vfs {
        /// The underlying tree error.
        source: covalence_cas_vfs::Error,
    },
    /// An inode kind has no tree representation.
    #[snafu(display("special file at {path}"))]
    SpecialFile {
        /// The path within the tree.
        path: covalence_cas_vfs::Path,
    },
    /// Overlay metadata is inconsistent.
    #[snafu(display("{reason}"))]
    Invalid {
        /// The invalid condition.
        reason: &'static str,
    },
    /// The mount configuration cannot represent the requested workspace.
    #[snafu(display("{reason}"))]
    InvalidConfig {
        /// The unsupported configuration.
        reason: &'static str,
    },
    /// The record does not match its canonical encoding or replay.
    #[snafu(display("noncanonical filesystem delta"))]
    NonCanonical,
}
