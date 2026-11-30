//! Reference evaluation of typed set expressions over checked, scoped edges.
//!
//! [`Answer::known`] contains only established positives. A missing row is
//! not a negative unless evaluation finished. The request, not the known
//! rows, identifies outstanding work: an incomplete parent must not alias an
//! exact parent that happens to contain the same rows.
//!
//! An edge adapter supplies facts from a caller-authorized view. The algebra
//! does not verify an adapter's claims or grant access to an object. A
//! frontier is work to retry in the same view, not an access token.
//! See [`covalence_cas_set`] for the stored format and the definition of a
//! [content identifier (CID)](https://dasl.ing/cid.html).
#![deny(missing_docs)]

use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_set::{TypedSet, query_id};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::{BoxError, snafu::Snafu};

mod traversal;
pub use traversal::{Edge, EdgeSpec, Expansion, Limits, closure, image};

/// An invalid expression, storage failure, or invalid edge evidence.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The operand kinds do not match the operation's signature.
    #[snafu(display("expected row kind {expected}, got {actual}"))]
    Kind {
        /// The required kind.
        expected: String,
        /// The supplied kind.
        actual: String,
    },
    /// The query or its set could not be named or stored.
    #[snafu(context(false), display("{source}"))]
    Set {
        /// The underlying failure.
        source: covalence_cas_set::Error,
    },
    /// An adapter failed, for example because a checked read found corruption.
    #[snafu(display("edge evaluation failed: {source}"))]
    Edge {
        /// The adapter's failure.
        source: BoxError,
    },
}

fn require_kind(expected: &str, actual: &str) -> Result<(), Error> {
    if expected != actual {
        return Err(Error::Kind {
            expected: expected.into(),
            actual: actual.into(),
        });
    }
    Ok(())
}

/// Why work remains in the request's immutable view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Boundary {
    /// Required evidence was not available.
    Missing,
    /// An explicit shallow boundary prevents following the edge.
    Shallow,
    /// The caller may not inspect more of this source.
    Policy,
    /// The evaluator exhausted its expansion allowance.
    Expansions,
    /// Another distinct row would exceed the output allowance.
    Rows,
}

/// An authorized restart point for an unfinished subquery.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Gap {
    /// The producing subquery, including its edge scope when applicable.
    pub query: Cid<Bdasl>,
    /// The ordered scan or edge expansion to revisit.
    pub work: Work,
    /// Why the work could not finish.
    pub boundary: Boundary,
}

/// Work to revisit under the request that produced the gap.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Work {
    /// Revisit the ordered input or binary result scan starting at this row, inclusive.
    Suffix(Bytes),
    /// Retry this known source at its minimum distance from the seed set.
    Expand {
        /// A row already authorized by the input or a checked edge.
        source: Bytes,
        /// Number of hops from a seed, zero for an image input.
        depth: u32,
    },
}

/// A query identity, its established rows, and any gaps in coverage.
#[derive(Debug, Clone)]
pub struct Answer {
    query: Cid<Bdasl>,
    known: TypedSet,
    frontier: BTreeSet<Gap>,
}

impl Answer {
    /// Use a materialized set as a *literal*, not as proof of another query.
    pub fn literal(set: TypedSet) -> Result<Self, Error> {
        Ok(Self {
            query: query_id("literal.v1", &[set.cid()], Value::Null)?,
            known: set,
            frontier: BTreeSet::new(),
        })
    }

    /// The request identity, independent of evaluation fuel or available evidence.
    pub fn query(&self) -> Cid<Bdasl> {
        self.query
    }

    /// All established positives, even when coverage is partial.
    pub fn known(&self) -> &TypedSet {
        &self.known
    }

    /// Outstanding work, including gaps inherited from operands.
    pub fn frontier(&self) -> &BTreeSet<Gap> {
        &self.frontier
    }

    /// The full result's CID, only when no work remains.
    pub fn complete(&self) -> Option<Cid<Bdasl>> {
        self.frontier.is_empty().then(|| self.known.cid())
    }

    /// Return a proved positive or negative, or `None` if not established.
    pub fn contains(&self, row: &[u8]) -> Option<bool> {
        if self.known.rows().contains(row) {
            Some(true)
        } else {
            self.complete().map(|_| false)
        }
    }
}

/// A binary operation on sets of the same row kind.
#[derive(Clone, Copy, Debug)]
pub enum Binary {
    /// Members of either operand.
    Union,
    /// Members of both operands.
    Intersect,
    /// Members of the left operand proved absent from the right operand.
    Difference,
}

/// Evaluate a binary operation, stopping before the first row beyond `max_rows`.
///
/// If the right operand of difference is partial, this reference evaluator
/// withholds all positives: it does not have a per-key proof of absence.
pub fn combine(
    cas: Arc<dyn Cas>,
    op: Binary,
    left: &Answer,
    right: &Answer,
    max_rows: usize,
) -> Result<Answer, Error> {
    require_kind(left.known.kind(), right.known.kind())?;
    let operation = match op {
        Binary::Union => "union.v1",
        Binary::Intersect => "intersect.v1",
        Binary::Difference => "difference.v1",
    };
    let query = query_id(operation, &[left.query, right.query], Value::Null)?;
    let mut frontier = left.frontier.clone();
    frontier.extend(right.frontier.iter().cloned());
    let mut rows = BTreeSet::new();
    let mut collect = |row: &Bytes| {
        if rows.len() == max_rows {
            frontier.insert(Gap {
                query,
                work: Work::Suffix(row.clone()),
                boundary: Boundary::Rows,
            });
            return false;
        }
        rows.insert(row.clone());
        true
    };
    let (lhs, rhs) = (left.known.rows(), right.known.rows());
    match op {
        Binary::Union => lhs.union(rhs).all(&mut collect),
        Binary::Intersect => lhs.intersection(rhs).all(&mut collect),
        Binary::Difference if right.frontier.is_empty() => lhs.difference(rhs).all(&mut collect),
        Binary::Difference => true,
    };
    Ok(Answer {
        query,
        known: TypedSet::build(cas, left.known.kind(), rows)?,
        frontier,
    })
}
