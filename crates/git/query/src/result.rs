use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_set::TypedSet;
use covalence_cas_trait::Cas;
use covalence_git_object::Oid;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;

use crate::{Error, Gap, Occurrence};

pub(crate) const TREES: &str = "git.tree.v1";
pub(crate) const COMMITS: &str = "git.commit.v1";
pub(crate) const OCCURRENCES: &str = "git.directory-occurrence.v1";

/// Canonically stored positive facts, not by themselves a claim of completeness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts<Row> {
    /// The typed set descriptor, independent of the producing query.
    pub cid: Cid<Bdasl>,
    /// The distinct facts present in that set.
    pub rows: BTreeSet<Row>,
}

/// The facts established by an evaluation and whether they exhaust the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer<Row> {
    /// Every required edge was checked; missing rows are exact negatives.
    Complete(Facts<Row>),
    /// The known rows may not exhaust the answer.
    Partial {
        /// Only facts established so far; missing rows are not exact negatives.
        known: Facts<Row>,
        /// Work still open under the original query and grants.
        frontier: BTreeSet<Gap>,
    },
}

pub(crate) trait RowKey: Ord {
    fn key(&self) -> Bytes;
}

impl RowKey for Oid {
    fn key(&self) -> Bytes {
        self.to_bytes().into()
    }
}

impl RowKey for Occurrence {
    fn key(&self) -> Bytes {
        let mut key = self.commit.to_bytes();
        key.extend_from_slice(&self.path);
        key.push(0);
        key.extend(self.tree.to_bytes());
        key.into()
    }
}

pub(crate) fn store<Row: RowKey>(
    cas: Arc<dyn Cas>,
    kind: &str,
    rows: BTreeSet<Row>,
    frontier: BTreeSet<Gap>,
) -> Result<Answer<Row>, Error> {
    let cid = TypedSet::build(cas, kind, rows.iter().map(RowKey::key))?.cid();
    let known = Facts { cid, rows };
    Ok(if frontier.is_empty() {
        Answer::Complete(known)
    } else {
        Answer::Partial { known, frontier }
    })
}
