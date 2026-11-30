use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_set::TypedSet;
use covalence_cas_trait::{Cas, map};
use covalence_git_object::{ObjectFormat, Oid};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::{
    Error,
    result::{COMMITS, RowKey},
    validate_path,
};

/// The Git operation to evaluate, including any path it selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation<'a> {
    /// Read the root tree of each input commit.
    Roots,
    /// Collect the roots and all reachable directory trees.
    Dirs,
    /// Collect the inputs and their ancestors.
    History,
    /// Select a directory at these exact path components; an empty path selects roots.
    TreesAt(&'a [&'a [u8]]),
    /// Collect each directory's commit, path and tree.
    DirectoryOccurrences,
}

/// The two immutable names that scope a request to its intended object view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestScope {
    /// Names the caller's grant scope and semantic traversal policy, including shallow boundaries.
    pub view: Cid<Bdasl>,
    /// Names the pinned repository snapshot in that view.
    pub snapshot: Cid<Bdasl>,
}

/// Name a Git request without looking up any Git objects or evaluating the answer.
///
/// Stores the canonical input commit set on `cas`. Rejects invalid path
/// components and IDs that disagree with `format`, which is required even for
/// empty inputs. The caller must bind `scope` to the view actually evaluated.
/// Neither this ID nor a result ID grants access or establishes coverage.
pub fn query_id(
    cas: Arc<dyn Cas>,
    scope: RequestScope,
    format: ObjectFormat,
    commits: &BTreeSet<Oid>,
    operation: Operation<'_>,
) -> Result<Cid<Bdasl>, Error> {
    let (name, path) = match operation {
        Operation::Roots => ("git.roots.v1", Value::Null),
        Operation::Dirs => ("git.dirs.v1", Value::Null),
        Operation::History => ("git.history.v1", Value::Null),
        Operation::TreesAt(parts) => {
            validate_path(parts)?;
            let parts = parts
                .iter()
                .map(|part| Value::Bytes(Bytes::copy_from_slice(part)))
                .collect();
            ("git.trees-at.v1", Value::List(parts))
        }
        Operation::DirectoryOccurrences => ("git.directory-occurrences.v1", Value::Null),
    };
    if let Some(&id) = commits.iter().find(|id| ObjectFormat::of(id) != format) {
        return Err(covalence_git_object::Error::Format { id, format }.into());
    }
    let inputs = TypedSet::build(cas, COMMITS, commits.iter().map(RowKey::key))?;
    Ok(covalence_cas_set::query_id(
        name,
        &[scope.view, scope.snapshot, inputs.cid()],
        map([
            ("format", Value::String(format.name().into())),
            ("path", path),
        ]),
    )?)
}
