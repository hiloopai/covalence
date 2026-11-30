//! Fault points, for crash and disk-full tests.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::{Error, error::InjectedSnafu};

/// Every fault point, in the order a creation, a write, a cut and a commit
/// reach them.
///
/// - `create.journal`: after a new workspace's journal file is created,
///   before its metadata commits.
/// - `spool.append`: before a write's bytes reach the spool.
/// - `write.spooled`: after the bytes reach the spool, before the journal
///   records the write.
/// - `journal.edit`: before an edit's journal transaction commits.
/// - `spool.dir`: after an fsync or a cut synced the spool directory for a
///   new spool file, before the journal acknowledges anything.
/// - `cut.synced`: after the frozen spool is synced, before the cut is
///   recorded.
/// - `cut.recorded`: after the cut is recorded.
/// - `build.stored`: after the tree and overlays are stored and synced,
///   before the build is recorded.
/// - `build.recorded`: after the build is recorded.
/// - `commit.recorded`: after the receipt and cursor are committed, before
///   the frozen spool is deleted.
/// - `commit.released`: after the frozen spool is deleted.
/// - `apply.validated`: after an edit batch is checked, before it commits.
/// - `writer_cutoff.synced`: after syncing the spool and blocks, before recording retirement.
/// - `writer_cutoff.recorded`: after retirement commits, before returning it.
pub const POINTS: [&str; 14] = [
    "create.journal",
    "spool.append",
    "write.spooled",
    "journal.edit",
    "spool.dir",
    "cut.synced",
    "cut.recorded",
    "build.stored",
    "build.recorded",
    "commit.recorded",
    "commit.released",
    "apply.validated",
    "writer_cutoff.synced",
    "writer_cutoff.recorded",
];

/// What happens at a fault point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The operation fails with [`Error::Injected`], once. Dropping the
    /// workspace then leaves its files as a crash at that point would.
    Fail,
    /// The operation fails with [`Error::NoSpace`], until cleared.
    NoSpace,
    /// The process aborts, as a crash would.
    Abort,
}

/// Fault points armed for a test. Cloning shares the set.
///
/// [`Faults::from_env`] reads `COVALENCE_WORKSPACE_FAULTS`, a comma-separated
/// list of `point=action` with actions `fail`, `nospace` and `abort`, so a
/// test can crash a child process at a chosen point.
#[derive(Clone, Debug, Default)]
pub struct Faults(Arc<Mutex<HashMap<String, Action>>>);

impl Faults {
    /// No faults.
    pub fn new() -> Self {
        Self::default()
    }

    /// The faults named in `COVALENCE_WORKSPACE_FAULTS`, ignoring unknown
    /// points and actions.
    pub fn from_env() -> Self {
        let faults = Self::new();
        if let Ok(spec) = std::env::var("COVALENCE_WORKSPACE_FAULTS") {
            for item in spec.split(',') {
                let Some((point, action)) = item.split_once('=') else {
                    continue;
                };
                let action = match action.trim() {
                    "fail" => Action::Fail,
                    "nospace" => Action::NoSpace,
                    "abort" => Action::Abort,
                    _ => continue,
                };
                if POINTS.contains(&point.trim()) {
                    faults.set(point.trim(), action);
                }
            }
        }
        faults
    }

    /// Arm `point` with `action`.
    pub fn set(&self, point: &str, action: Action) {
        self.0
            .lock()
            .expect("faults lock")
            .insert(point.to_owned(), action);
    }

    /// Disarm `point`.
    pub fn clear(&self, point: &str) {
        self.0.lock().expect("faults lock").remove(point);
    }

    /// Whether `point` is armed. A [`Action::Fail`] point disarms itself
    /// when it fires.
    pub fn armed(&self, point: &str) -> bool {
        self.0.lock().expect("faults lock").contains_key(point)
    }

    /// Fail, or abort, if `point` is armed.
    pub(crate) fn check(&self, point: &'static str) -> Result<(), Error> {
        let mut armed = self.0.lock().expect("faults lock");
        match armed.get(point).copied() {
            None => Ok(()),
            Some(Action::Abort) => std::process::abort(),
            Some(Action::NoSpace) => Err(Error::NoSpace),
            Some(Action::Fail) => {
                armed.remove(point);
                InjectedSnafu { point }.fail()
            }
        }
    }
}
