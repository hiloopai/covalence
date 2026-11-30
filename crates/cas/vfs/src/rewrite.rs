//! The one pass that edits a tree, builds one and replays a change map.
//!
//! Edits come in [`Path`] order, which is depth first: every edit under a
//! directory comes in one run, and within a directory the edits, and the
//! rewritten subdirectories, come in name order. So one stack of open
//! directories is enough, and each directory's map is rewritten once, with
//! edits that are already sorted.

use covalence_cas_prolly::{self as prolly, Map};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::ensure;

use crate::{
    ConflictSnafu, Entry, Error, InodeTimes, Invalid, InvalidDeltaSnafu, NotADirectorySnafu, Path,
    Tree,
    times::{DIR_TIMES_KEY, Stored},
};

/// How strictly edits are taken.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Edits a caller makes: missing directories are created and edits that
    /// change nothing are skipped.
    Lenient,
    /// A change map being replayed: it must be the canonical one for the
    /// tree, or the replay fails with [`Error::InvalidDelta`].
    Strict,
}

/// A directory being rewritten.
struct Frame {
    /// Its name in its parent; empty for the root.
    name: Bytes,
    /// The directory in the tree, or `None` if the tree has none here.
    basis: Option<Map>,
    /// The edits to its map, in name order.
    edits: Vec<prolly::Edit>,
}

/// The root of `tree` with `edits` applied. The edits must be in strictly
/// increasing path order; `None` removes an entry.
pub(crate) fn rewrite(
    tree: &Tree,
    edits: impl Iterator<Item = Result<(Path, Option<Stored>), Error>>,
    mode: Mode,
) -> Result<Cid<Bdasl>, Error> {
    let invalid = |path: &Path, reason| InvalidDeltaSnafu {
        path: path.clone(),
        reason,
    };
    tree.check_root()?;
    let mut stack = vec![Frame {
        name: Bytes::new(),
        basis: Some(tree.map().clone()),
        edits: Vec::new(),
    }];
    let mut previous: Option<Path> = None;
    for edit in edits {
        let (path, entry) = edit?;
        if let Some(previous) = &previous {
            ensure!(previous < &path, ConflictSnafu { path });
            if !previous.is_root() && path.is_under(previous) {
                return match mode {
                    Mode::Strict => invalid(&path, Invalid::EditBelowEdit).fail(),
                    Mode::Lenient => ConflictSnafu { path }.fail(),
                };
            }
        }
        let names: Vec<&[u8]> = if path.is_root() {
            vec![DIR_TIMES_KEY]
        } else {
            path.names().collect()
        };
        let (leaf, parents) = names.split_last().expect("a path that is not the root");

        // Close the directories that this edit is not under.
        let open = stack[1..].iter().zip(parents);
        let common = open
            .take_while(|(frame, name)| frame.name == **name)
            .count();
        while stack.len() > common + 1 {
            close(tree, &mut stack)?;
        }
        // Open the directories on the way to it.
        for (depth, name) in parents.iter().enumerate().skip(common) {
            let top = stack.last().expect("the root stays open");
            let old = match &top.basis {
                Some(map) => tree.child(map.root(), name)?,
                None => None,
            };
            let basis = match (old, mode) {
                (Some(Stored::Entry(Entry::Directory { root }, _)), _) => {
                    let map = tree.map().at(root);
                    tree.directory_times_at(&map)?;
                    Some(map)
                }
                (Some(_), mode) => {
                    let parent = Path::from_names(&parents[..=depth])?;
                    return match mode {
                        Mode::Strict => invalid(&path, Invalid::ParentNotDirectory).fail(),
                        Mode::Lenient => NotADirectorySnafu { path: parent }.fail(),
                    };
                }
                (None, Mode::Strict) => return invalid(&path, Invalid::MissingParent).fail(),
                (None, Mode::Lenient) => None,
            };
            stack.push(Frame {
                name: Bytes::copy_from_slice(name),
                basis,
                edits: Vec::new(),
            });
        }
        // Edit the entry itself.
        let top = stack.last_mut().expect("the root stays open");
        let old = match &top.basis {
            Some(map) => tree.child(map.root(), leaf)?,
            None => None,
        };
        let unchanged = match &entry {
            None => old.is_none(),
            Some(new) => old.as_ref() == Some(new),
        };
        match (mode, &entry) {
            (Mode::Strict, None) => ensure!(!unchanged, invalid(&path, Invalid::RemoveAbsent)),
            (Mode::Strict, Some(new)) => {
                ensure!(!unchanged, invalid(&path, Invalid::SetEqual));
                let directory = |e: &Stored| matches!(e, Stored::Entry(Entry::Directory { .. }, _));
                let both = directory(new) && old.as_ref().is_some_and(directory);
                ensure!(!both, invalid(&path, Invalid::SetDirectoryOverDirectory));
            }
            (Mode::Lenient, _) => {}
        }
        if let Some(new) = &entry {
            new.check(tree.profile(), *leaf == DIR_TIMES_KEY)?;
        }
        if !unchanged {
            let name = Bytes::copy_from_slice(leaf);
            top.edits.push(match entry {
                Some(new) => prolly::Edit::Insert(name, new.to_value(tree.profile())),
                None => prolly::Edit::Remove(name),
            });
        }
        previous = Some(path);
    }
    while stack.len() > 1 {
        close(tree, &mut stack)?;
    }
    let root = stack.pop().expect("the root stays open");
    let basis = root.basis.expect("the root is in the tree");
    Ok(basis.apply(root.edits)?.root())
}

/// Store the directory on top of `stack` with its edits applied, and record
/// its new root in its parent.
fn close(tree: &Tree, stack: &mut Vec<Frame>) -> Result<(), Error> {
    let frame = stack.pop().expect("a directory to close");
    let root = match &frame.basis {
        Some(map) => map.apply(frame.edits)?.root(),
        // A directory that the tree lacks, and that nothing was put under,
        // is not created: removing a path under it changes nothing.
        None if frame.edits.is_empty() => return Ok(()),
        None => {
            let entries = frame.edits.into_iter().map(|edit| match edit {
                prolly::Edit::Insert(name, value) => (name, value),
                prolly::Edit::Remove(_) => unreachable!("nothing to remove in a new directory"),
            });
            let times = tree.profile().has_timestamps().then(|| {
                (
                    Bytes::new(),
                    Stored::DirectoryTimes(crate::InodeMetadata::directory(
                        tree.profile(),
                        InodeTimes::default(),
                    ))
                    .to_value(tree.profile()),
                )
            });
            Map::build(tree.cas().clone(), times.into_iter().chain(entries))?.root()
        }
    };
    if frame.basis.is_some_and(|map| map.root() == root) {
        return Ok(());
    }
    let parent = stack.last_mut().expect("the root stays open");
    let entry = Entry::directory(root).to_value();
    parent.edits.push(prolly::Edit::Insert(frame.name, entry));
    Ok(())
}
