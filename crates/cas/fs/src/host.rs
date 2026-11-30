//! Capture, copy and restore Unix trees under the candidate filesystem profile.

mod import;
mod restore;
#[cfg(feature = "sqlite-copy")]
mod sqlite_copy;

use std::{
    fmt, fs,
    io::{self, Read},
    path::Path,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Blake3, Cid, Format};
use covalence_lib_error::snafu::Snafu;

use crate::{Entry, FileLink, Profile, Tree};

pub use import::import_dir;
pub use restore::restore;
#[cfg(feature = "sqlite-copy")]
pub use sqlite_copy::{Receipt, copy_to};

/// A failure to capture, copy or restore a Unix tree.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A local filesystem operation failed.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The original error.
        source: io::Error,
    },
    /// A tree or file operation failed.
    #[snafu(context(false), display("{source}"))]
    Tree {
        /// The original error.
        source: crate::Error,
    },
    #[cfg(feature = "sqlite-copy")]
    /// The store failed to open.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The original error.
        source: covalence_cas_trait::Error,
    },
    #[cfg(feature = "sqlite-copy")]
    /// SQLite could not read or commit the request journal.
    #[snafu(context(false), display("{source}"))]
    Journal {
        /// The original error.
        source: covalence_lib_sqlite::rusqlite::Error,
    },
    /// The requested source, profile or capture guarantee is unavailable.
    #[snafu(display("unsupported: {reason}"))]
    Unsupported {
        /// The unavailable capability.
        reason: &'static str,
    },
    #[cfg(feature = "sqlite-copy")]
    /// The request ID is empty or already bound to different inputs.
    #[snafu(display("empty request ID or request ID already bound to different inputs"))]
    Request,
    #[cfg(feature = "sqlite-copy")]
    /// A committed receipt has invalid fields.
    #[snafu(display("invalid tree copy receipt"))]
    Receipt,
}

/// Where a tree comes from.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    /// A host directory in the caller's namespace.
    Host(&'a Path),
    /// A readable immutable tree in its original store.
    Immutable(&'a Tree),
    /// Use precisely the previously captured root, retaining its consistency.
    Captured(&'a Snapshot),
}

/// What a successful capture can guarantee about the original source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Consistency {
    /// A verified immutable CAS root.
    Immutable,
    /// The caller promises no changes to any part of the source during capture.
    CallerAsserted,
    /// A live traversal with no atomicity or change-detection guarantee.
    Scan,
}

impl fmt::Display for Consistency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Immutable => "point-in-time (immutable CAS root)",
            Self::CallerAsserted => "point-in-time (caller-asserted quiescence)",
            Self::Scan => "NOT point-in-time (scan; changes not monitored)",
        })
    }
}

/// The requested capture guarantee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Require {
    /// Do not read a host directory unless the caller explicitly asserts quiescence.
    PointInTime,
    /// Permit a visibly non-atomic host scan.
    Scan,
}

/// The consistency available from this source and caller assertion.
///
/// This adapter has no automatic host snapshot or mount journal provider.
pub fn capabilities(source: Source<'_>, quiescent: bool) -> Consistency {
    match source {
        Source::Immutable(_) => Consistency::Immutable,
        Source::Captured(cut) => cut.consistency,
        Source::Host(_) if quiescent => Consistency::CallerAsserted,
        Source::Host(_) => Consistency::Scan,
    }
}

fn admit(consistency: Consistency, require: Require) -> Result<(), Error> {
    if consistency == Consistency::Scan && require == Require::PointInTime {
        return Err(Error::Unsupported {
            reason: "no point-in-time provider for this source",
        });
    }
    Ok(())
}

/// One captured directory tree together with its original consistency.
#[derive(Clone)]
pub struct Snapshot {
    tree: Tree,
    consistency: Consistency,
}

impl Snapshot {
    /// The captured tree, with its readable store.
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// The original capture guarantee; later reads do not strengthen it.
    pub fn consistency(&self) -> Consistency {
        self.consistency
    }
}

/// Capture a directory; a strict request never falls back to scanning.
///
/// A host traversal keeps its distinct blocks in private memory scratch.
pub fn snapshot(source: Source<'_>, require: Require, quiescent: bool) -> Result<Snapshot, Error> {
    snapshot_with(source, require, quiescent, |path| {
        import_dir(&MemoryCas::default().into_dyn(), path)
    })
}

fn snapshot_with(
    source: Source<'_>,
    require: Require,
    quiescent: bool,
    import: impl FnOnce(&Path) -> Result<Tree, Error>,
) -> Result<Snapshot, Error> {
    let consistency = capabilities(source, quiescent);
    admit(consistency, require)?;
    let tree = match source {
        Source::Host(path) => import(path)?,
        Source::Immutable(tree) => {
            if tree.profile() != Profile::CANDIDATE {
                return Err(Error::Unsupported {
                    reason: "only the candidate filesystem profile is supported",
                });
            }
            tree.verify()?;
            tree.clone()
        }
        Source::Captured(cut) => return Ok(cut.clone()),
    };
    Ok(Snapshot { tree, consistency })
}

#[cfg(test)]
mod tests;

/// The kind of object identified by a hash result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The byte stream of a file, independent of chunking.
    FileBytes,
    /// A directory at the root of a candidate-profile tree.
    TreeRoot,
    /// A candidate-profile file layout manifest, not a flat byte hash.
    LayoutManifest,
}

/// A typed hash and its capture guarantee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Whether the CID names bytes, a tree, or a file layout.
    pub kind: Kind,
    /// The content identifier of that kind of object.
    pub cid: Cid<Bdasl>,
    /// The original capture guarantee.
    pub consistency: Consistency,
}

/// Hash a regular file or directory without a destination store.
///
/// `layout` requests a manifest and fails for directories or single-chunk
/// files, which have no manifest under this profile. Symlink roots are rejected.
pub fn hash(
    path: &Path,
    require: Require,
    quiescent: bool,
    layout: bool,
) -> Result<Identity, Error> {
    let consistency = capabilities(Source::Host(path), quiescent);
    admit(consistency, require)?;
    if fs::symlink_metadata(path)?.is_dir() && !layout {
        let cut = snapshot(Source::Host(path), require, quiescent)?;
        return Ok(Identity {
            kind: Kind::TreeRoot,
            cid: cut.tree.root(),
            consistency,
        });
    }
    let mut file = import::open_file(path)?;
    let (kind, cid) = if layout {
        let scratch = MemoryCas::default();
        let Entry::File { content, .. } = import::regular_file(&scratch, file)? else {
            unreachable!()
        };
        let FileLink::Manifest(manifest) = content.link else {
            return Err(Error::Unsupported {
                reason: "a single-chunk file has no layout manifest",
            });
        };
        (Kind::LayoutManifest, manifest.cid())
    } else {
        let mut hasher = blake3::Hasher::new();
        let mut buffer = [0; 32 * 1024];
        loop {
            let n = match file.read(&mut buffer) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        (
            Kind::FileBytes,
            Blake3::new(Format::BLAKE3, hasher.finalize().as_bytes())
                .expect("a BLAKE3 digest")
                .into(),
        )
    };
    Ok(Identity {
        kind,
        cid,
        consistency,
    })
}
