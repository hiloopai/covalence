//! Project Git objects into native filesystem trees and reconstruct them without a Git reader.
//!
//! The projection is identified by [`VERSION`] and the native [`Profile`]. It preserves
//! file bytes, executable bits, byte names and symlink targets. It never follows links.
//! A gitlink names a commit in another repository; this version refuses it rather than
//! exposing it as an ordinary file or an empty directory. Raw Git objects are unchanged.
//! An empty root is supported, but nested empty directories are outside this profile.
//! Names reserved for Git metadata are refused in both directions. For additional mount
//! limits (such as POSIX path length), use [`covalence_cas_vfs::project::check`].
//!
//! ```
//! use covalence_cas_vfs::{Path, Profile};
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::Cas;
//! use covalence_git_fs::{export, project};
//! use covalence_git_object::{Kind, MemoryObjects, Mode, ObjectFormat, TreeEntry, encode_tree};
//!
//! let format = ObjectFormat::Sha256;
//! let mut source = MemoryObjects::new(format);
//! let id = source.insert(Kind::Blob, "hello".into());
//! let entry = TreeEntry { mode: Mode::FILE, name: b"greeting", id };
//! let root = source.insert(Kind::Tree, encode_tree(format, &[entry])?.into());
//! let tree = project(&source, root, MemoryCas::default().into_dyn(), Profile::CANDIDATE)?;
//! drop(source);
//! assert_eq!(tree.read(&Path::parse("greeting")?)?, "hello");
//! assert_eq!(export(&tree, root)?.len(), 2);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
#![deny(missing_docs)]

mod walk;

use std::{collections::HashMap, sync::Arc};

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{self as fs, Entry, Path, Profile, Tree, file};
use covalence_git_object::{
    self as git, Absence, Kind, Lookup, MemoryObjects, Mode, ObjectFormat, Objects, Oid, TreeEntry,
};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use walk::Member;

/// Version of the Git-to-native mapping, independent of the file chunking profile.
pub const VERSION: u32 = 1;

/// A failure to read, represent or exactly reconstruct a tree.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// Git rejected the object, its format or its encoded bytes.
    #[snafu(context(false), display("{source}"))]
    Git {
        /// The underlying Git error.
        source: git::Error,
    },
    /// A native name, entry or store operation failed.
    #[snafu(display("native tree at '{path}': {source}"))]
    Native {
        /// Path being processed, or the parent of an invalid name.
        path: Path,
        /// The underlying filesystem error.
        source: fs::Error,
    },
    /// The Git view lacks a required tree or blob.
    #[snafu(display("missing {} at '{path}': {reason:?}", git::to_hex(id)))]
    Absent {
        /// The required object ID.
        id: Oid,
        /// Path of the reference.
        path: Path,
        /// Why the view lacks it.
        reason: Absence,
    },
    /// The object is not of the kind its reference requires.
    #[snafu(display("expected {expected:?} at '{path}', found {actual:?}"))]
    Kind {
        /// Path of the reference.
        path: Path,
        /// Kind required by the reference.
        expected: Kind,
        /// Kind actually read.
        actual: Kind,
    },
    /// This Git mode has no native entry (including gitlinks, mode `160000`).
    #[snafu(display("unsupported Git mode {:o} at '{path}'", mode.0))]
    Mode {
        /// Path of the entry.
        path: Path,
        /// Original mode, without canonicalization.
        mode: Mode,
    },
    /// Git reserves the name for repository metadata.
    #[snafu(display("reserved Git name at '{path}': {source}"))]
    Reserved {
        /// Path refused.
        path: Path,
        /// Git's component validation error.
        source: gix_validate::path::component::Error,
    },
    /// An empty non-root directory cannot be represented in a tracked Git worktree.
    #[snafu(display("empty directory at '{path}'"))]
    EmptyDirectory {
        /// Path refused.
        path: Path,
    },
    /// The reconstructed root is not the required original ID.
    #[snafu(display(
        "expected Git root {}, reconstructed {}",
        git::to_hex(expected),
        git::to_hex(actual)
    ))]
    Mismatch {
        /// Original Git tree ID supplied by the caller.
        expected: Oid,
        /// ID computed from the native tree.
        actual: Oid,
    },
}

fn native<T>(path: &Path, result: Result<T, fs::Error>) -> Result<T, Error> {
    result.map_err(|source| Error::Native {
        path: path.clone(),
        source,
    })
}

fn check_name(path: &Path, name: &[u8], symlink: bool) -> Result<(), Error> {
    use gix_validate::path::{
        component,
        component::{Mode, Options},
    };
    component(
        name.into(),
        symlink.then_some(Mode::Symlink),
        Options {
            protect_windows: false,
            ..Options::default()
        },
    )
    .map_err(|source| Error::Reserved {
        path: path.clone(),
        source,
    })?;
    Ok(())
}

fn get(objects: &dyn Objects, path: &Path, id: Oid, expected: Kind) -> Result<Bytes, Error> {
    let object = match objects.get(&id)? {
        Lookup::Found(object) => object,
        Lookup::Absent(reason) => {
            return Err(Error::Absent {
                path: path.clone(),
                id,
                reason,
            });
        }
    };
    if objects
        .format()
        .hash_object_checked(object.kind, &object.content)?
        != id
    {
        return Err(git::Error::Corrupt { id }.into());
    }
    if object.kind != expected {
        return Err(Error::Kind {
            path: path.clone(),
            expected,
            actual: object.kind,
        });
    }
    Ok(object.content)
}

/// Project the Git tree named by `root` into `cas` under `profile`.
///
/// Checks framed object hashes and kinds. Missing objects and entries outside the
/// projection fail the operation; blocks already written to the store may remain.
/// Shared directories are projected once, regardless of how many paths name them.
pub fn project(
    objects: &dyn Objects,
    root: Oid,
    cas: Arc<dyn Cas>,
    profile: Profile,
) -> Result<Tree, Error> {
    let format = objects.format();
    format.expect(&root)?;
    let mut files = HashMap::new();
    let root = walk::fold(
        root,
        |parent, id| {
            let body = get(objects, parent, id, Kind::Tree)?;
            if body.is_empty() && !parent.is_root() {
                return Err(Error::EmptyDirectory {
                    path: parent.clone(),
                });
            }
            git::parse_tree(format, &body)?
                .into_iter()
                .map(|item| {
                    let path = native(parent, parent.join(item.name))?;
                    check_name(&path, item.name, item.mode == Mode::SYMLINK)?;
                    let member = match item.mode {
                        Mode::TREE => Member::Directory(item.id),
                        Mode::FILE | Mode::EXECUTABLE => {
                            let content = match files.entry(item.id) {
                                std::collections::hash_map::Entry::Occupied(hit) => *hit.get(),
                                std::collections::hash_map::Entry::Vacant(slot) => {
                                    let bytes = get(objects, &path, item.id, Kind::Blob)?;
                                    *slot.insert(native(
                                        &path,
                                        file::store(cas.as_ref(), profile, &bytes),
                                    )?)
                                }
                            };
                            Member::Leaf(Entry::File {
                                content,
                                executable: item.mode == Mode::EXECUTABLE,
                            })
                        }
                        Mode::SYMLINK => {
                            let entry = Entry::symlink(get(objects, &path, item.id, Kind::Blob)?);
                            native(&path, entry.check(profile))?;
                            Member::Leaf(entry)
                        }
                        mode => return Err(Error::Mode { path, mode }),
                    };
                    Ok((Bytes::copy_from_slice(item.name), member))
                })
                .collect()
        },
        |parent, rows| {
            let entries = rows
                .into_iter()
                .map(|(name, member)| {
                    let path = native(parent, Path::from_names([name]))?;
                    let entry = match member {
                        Member::Directory(root) => Entry::directory(root),
                        Member::Leaf(entry) => entry,
                    };
                    Ok((path, entry))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            Ok(native(parent, Tree::build(cas.clone(), profile, entries))?.root())
        },
    )?;
    Ok(Tree::open(cas, profile, root))
}

/// Rebuild the Git trees and blobs from native entries and require the original root ID.
///
/// `original` selects the hash format and is compared with the final framed tree hash.
/// The original objects are neither accepted as input nor needed. Nothing is returned
/// on mismatch or refusal. The result and each reconstructed file must fit in memory.
pub fn export(tree: &Tree, original: Oid) -> Result<MemoryObjects, Error> {
    let format = ObjectFormat::of(&original);
    let mut objects = MemoryObjects::new(format);
    let mut files = HashMap::new();
    let actual = walk::fold(
        tree.root(),
        |parent, root| {
            let directory = tree.at(root);
            let entries = native(parent, directory.list(&Path::root(), None, usize::MAX))?;
            if entries.is_empty() && !parent.is_root() {
                return Err(Error::EmptyDirectory {
                    path: parent.clone(),
                });
            }
            entries
                .into_iter()
                .map(|(name, entry)| {
                    let path = native(parent, parent.join(&name))?;
                    check_name(&path, &name, matches!(entry, Entry::Symlink { .. }))?;
                    let member = match entry {
                        Entry::Directory { root } => Member::Directory(root),
                        entry => Member::Leaf(entry),
                    };
                    Ok((name, member))
                })
                .collect()
        },
        |parent, rows| {
            let mut entries = Vec::with_capacity(rows.len());
            for (name, member) in &rows {
                let (mode, id) = match member {
                    Member::Directory(id) => (Mode::TREE, *id),
                    Member::Leaf(Entry::File {
                        executable,
                        content,
                    }) => {
                        let id = match files.entry(*content) {
                            std::collections::hash_map::Entry::Occupied(hit) => *hit.get(),
                            std::collections::hash_map::Entry::Vacant(slot) => {
                                let path = native(parent, parent.join(name))?;
                                let cas = tree.cas().as_ref();
                                if content.size == 0 {
                                    native(&path, file::verify(cas, tree.profile(), *content))?;
                                }
                                let bytes =
                                    native(&path, file::read_all(cas, tree.profile(), *content))?;
                                *slot.insert(store(&mut objects, Kind::Blob, bytes)?)
                            }
                        };
                        (
                            if *executable {
                                Mode::EXECUTABLE
                            } else {
                                Mode::FILE
                            },
                            id,
                        )
                    }
                    Member::Leaf(Entry::Symlink { target }) => (
                        Mode::SYMLINK,
                        store(&mut objects, Kind::Blob, target.clone())?,
                    ),
                    Member::Leaf(Entry::Directory { .. }) => {
                        unreachable!("directories are visited separately")
                    }
                };
                entries.push(TreeEntry { name, mode, id });
            }
            store(
                &mut objects,
                Kind::Tree,
                git::encode_tree(format, &entries)?.into(),
            )
        },
    )?;
    if actual != original {
        return Err(Error::Mismatch {
            expected: original,
            actual,
        });
    }
    Ok(objects)
}

fn store(objects: &mut MemoryObjects, kind: Kind, bytes: Bytes) -> Result<Oid, Error> {
    let id = objects.format().hash_object_checked(kind, &bytes)?;
    objects.insert_claimed(id, kind, bytes)?;
    Ok(id)
}
