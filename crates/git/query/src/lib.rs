#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod request;
mod result;
mod walk;

use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_trait::Cas;
use covalence_git_object::{Absence, Kind, Objects, Oid};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

pub use request::{Operation, RequestScope, query_id};
pub use result::{Answer, Facts};
use walk::Walk;

/// Independent limits for one evaluation, shared by all its input commits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Distinct object lookups, including unsuccessful lookups.
    pub reads: usize,
    /// Total content bytes admitted to the parsers, counting each body once.
    pub body_bytes: usize,
    /// Visits to inputs, closure vertices and path components, including cache hits.
    pub steps: usize,
    /// Distinct output rows, counting different paths and commits separately in a relation.
    pub rows: usize,
    /// Maximum byte length of a slash-separated occurrence or lookup path.
    pub path_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            reads: 100_000,
            body_bytes: 64 << 20,
            steps: 1_000_000,
            rows: 100_000,
            path_bytes: 4096,
        }
    }
}

/// A directory reference authenticated by a commit and zero or more tree edges.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Occurrence {
    /// The supplied commit (not a parent inferred from it).
    pub commit: Oid,
    /// Raw slash-separated component bytes; empty for the commit's root.
    pub path: Bytes,
    /// The directory tree named at this path.
    pub tree: Oid,
}

/// Unfinished work, relative to the same query, inputs, path and grants.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// Read this commit's header.
    Commit(Oid),
    /// Expand this directory in the path-independent directory closure.
    Tree(Oid),
    /// Continue from this prefix in this commit, not every use of its tree ID.
    Prefix(Occurrence),
    /// Retry this input commit and the sorted input suffix after it.
    InputsFrom(Oid),
}

/// Why a scope could not be finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// The checked view could not supply the object.
    Absent(Absence),
    /// No more distinct object lookups were allowed.
    Reads,
    /// Admitting the next object would exceed the parser byte allowance.
    BodyBytes,
    /// No more traversal steps were allowed.
    Steps,
    /// A new row would exceed the output allowance.
    Rows,
    /// A path would exceed its byte allowance.
    PathBytes,
}

/// A scope and the reason it remains open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Gap {
    /// Where to resume or retry.
    pub scope: Scope,
    /// What prevented completion.
    pub reason: Reason,
}

/// Errors that invalidate an evaluation rather than leave a frontier.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A checked object lookup or strict parse failed.
    #[snafu(context(false), display("{source}"))]
    Object {
        /// The original failure.
        source: covalence_git_object::Error,
    },
    /// The object does not have the kind required by the edge.
    #[snafu(display("{id}: expected {expected:?}, found {actual:?}"))]
    Kind {
        /// The object read.
        id: Oid,
        /// The required kind.
        expected: Kind,
        /// The stored kind.
        actual: Kind,
    },
    /// A path component is empty, contains slash or NUL, or is `.` or `..`.
    #[snafu(display("invalid Git path component"))]
    Path,
    /// Storing a typed set or naming the request failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The set or request encoder's failure.
        source: covalence_cas_set::Error,
    },
}

/// Project commit headers to root tree IDs without reading any tree body.
pub fn roots(
    objects: &dyn Objects,
    cas: Arc<dyn Cas>,
    commits: &BTreeSet<Oid>,
    limits: Limits,
) -> Result<Answer<Oid>, Error> {
    Walk::new(objects, limits).evaluate(cas, commits, result::TREES, |walk, commit, rows| {
        if let Some(header) = walk.commit(commit)? {
            walk.emit(rows, header.tree)?;
        }
        Ok(())
    })
}

/// Collect root trees and all directory IDs reachable by native subtree edges.
pub fn dirs(
    objects: &dyn Objects,
    cas: Arc<dyn Cas>,
    commits: &BTreeSet<Oid>,
    limits: Limits,
) -> Result<Answer<Oid>, Error> {
    Walk::new(objects, limits).evaluate(cas, commits, result::TREES, |walk, commit, rows| {
        if let Some(header) = walk.commit(commit)? {
            walk.dirs(header.tree, rows)?;
        }
        Ok(())
    })
}

/// Collect the input commits and their ancestors through every recorded parent edge.
pub fn history(
    objects: &dyn Objects,
    cas: Arc<dyn Cas>,
    commits: &BTreeSet<Oid>,
    limits: Limits,
) -> Result<Answer<Oid>, Error> {
    Walk::new(objects, limits).evaluate(cas, commits, result::COMMITS, |walk, commit, rows| {
        walk.history(commit, rows)
    })
}

/// Look up a directory by exact raw path components, without reading the final tree body.
pub fn trees_at(
    objects: &dyn Objects,
    cas: Arc<dyn Cas>,
    commits: &BTreeSet<Oid>,
    path: &[&[u8]],
    limits: Limits,
) -> Result<Answer<Oid>, Error> {
    let fits = limits
        .path_bytes
        .checked_sub(path.len().saturating_sub(1))
        .and_then(|remaining| {
            path.iter()
                .try_fold(remaining, |left, part| left.checked_sub(part.len()))
        })
        .is_some();
    if fits {
        validate_path(path)?;
    }
    Walk::new(objects, limits).evaluate(cas, commits, result::TREES, |walk, commit, rows| {
        if fits {
            walk.at(commit, path, rows)
        } else {
            Err(walk::Stop::Limit(Reason::PathBytes))
        }
    })
}

fn validate_path(path: &[&[u8]]) -> Result<(), Error> {
    if path.iter().any(|&part| {
        matches!(part, b"" | b"." | b"..") || part.contains(&b'/') || part.contains(&0)
    }) {
        return Err(Error::Path);
    }
    Ok(())
}

/// Enumerate `(commit, path, tree)` rows, including roots and every use of a shared subtree.
pub fn directory_occurrences(
    objects: &dyn Objects,
    cas: Arc<dyn Cas>,
    commits: &BTreeSet<Oid>,
    limits: Limits,
) -> Result<Answer<Occurrence>, Error> {
    Walk::new(objects, limits).evaluate(cas, commits, result::OCCURRENCES, |walk, commit, rows| {
        if let Some(header) = walk.commit(commit)? {
            walk.occurrences(commit, header.tree, rows)?;
        }
        Ok(())
    })
}
