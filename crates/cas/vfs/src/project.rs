//! Projection: what a destination can hold of a tree, and what it refuses.
//!
//! A tree keeps names as bytes, symbolic links, an executable bit and empty
//! directories. Not every place a tree is written out to can hold all of
//! that: a file system may limit the length of a path or want names in
//! UTF-8, a case-insensitive one cannot hold two names that differ only in
//! case, and a Git tree has no empty directories. Writing a tree out must
//! then refuse, not rename, drop or truncate. This module finds what a
//! [`Destination`] refuses, each as a typed [`Refusal`] at a path, before
//! anything is written.
//!
//! The other direction needs no module: a name, a link target or a size that
//! the tree's own profile cannot hold is refused where the entry is made,
//! with [`Error::Name`] or [`Error::Entry`].
//!
//! ```
//! use covalence_cas_vfs::{Error, Path, Profile, Tree, project};
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::Cas;
//!
//! let tree = Tree::empty(MemoryCas::default().into_dyn(), Profile::CANDIDATE)?
//!     .write(&Path::parse(b"caf\xe9.txt")?, b"", false)?
//!     .make_directory(&Path::parse("empty")?)?;
//! // A POSIX file system holds all of it.
//! project::check(&tree, &project::Destination::POSIX)?;
//! // A destination without empty directories and with UTF-8 names does not.
//! let strict = project::Destination {
//!     utf8_names: true,
//!     empty_directories: false,
//!     ..project::Destination::POSIX
//! };
//! let refused: Vec<_> = project::refusals(&tree, &strict)?.collect::<Result<_, _>>()?;
//! assert_eq!(
//!     refused,
//!     [
//!         (Path::parse(b"caf\xe9.txt")?, project::Refusal::NameNotUtf8),
//!         (Path::parse("empty")?, project::Refusal::EmptyDirectory),
//!     ]
//! );
//! assert!(matches!(project::check(&tree, &strict), Err(Error::Unrepresentable { .. })));
//! # Ok::<(), Error>(())
//! ```

use std::collections::{HashMap, VecDeque};

use covalence_lib_data::Bytes;

use crate::{Entry, Error, Path, Tree, Walk};

/// How a destination compares names: the form of a name under which two
/// names of one directory are the same name there.
pub type Fold = fn(&[u8]) -> Vec<u8>;

/// What a destination can hold of a tree.
#[derive(Clone, Copy, Debug)]
pub struct Destination {
    /// The most bytes a name has there, if it has a limit.
    pub max_name: Option<usize>,
    /// The most bytes a path below the destination's root has there, with
    /// one byte between names, if it has a limit.
    pub max_path: Option<usize>,
    /// Whether names must be UTF-8 there.
    pub utf8_names: bool,
    /// Bytes that no name may contain there.
    pub forbidden: &'static [u8],
    /// Whether it holds empty directories.
    pub empty_directories: bool,
    /// Whether it holds symbolic links.
    pub symlinks: bool,
    /// Whether it records that a file is executable.
    pub executable_bit: bool,
    /// How it compares names, if not byte for byte: two names of one
    /// directory with the same folded form are one name there. The rule is
    /// the destination's own, such as its case folding.
    pub fold: Option<Fold>,
}

impl Destination {
    /// A POSIX file system with the usual Linux limits: names of up to 255
    /// bytes, paths of up to 4095, names as bytes compared byte for byte,
    /// with empty directories, symbolic links and an executable bit.
    ///
    /// It holds every tree of the source profile but those with a path
    /// longer than 4095 bytes.
    pub const POSIX: Destination = Destination {
        max_name: Some(255),
        max_path: Some(4095),
        utf8_names: false,
        forbidden: &[],
        empty_directories: true,
        symlinks: true,
        executable_bit: true,
        fold: None,
    };
}

/// Why a destination cannot hold what a tree has at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// The name is longer than the destination's names.
    NameTooLong {
        /// The most bytes a name has there.
        limit: usize,
    },
    /// The path is longer than the destination's paths.
    PathTooLong {
        /// The most bytes a path has there.
        limit: usize,
    },
    /// The name is not UTF-8, and the destination's names are.
    NameNotUtf8,
    /// The name contains a byte the destination's names cannot.
    ForbiddenByte {
        /// The first such byte in the name.
        byte: u8,
    },
    /// Another name of the same directory is the same name there.
    Collision {
        /// The name it collides with: the first name of the directory, in
        /// bytewise order, that is the same name there.
        with: Bytes,
    },
    /// The entry is an empty directory, and the destination has none.
    EmptyDirectory,
    /// The entry is a symbolic link, and the destination has none.
    Symlink,
    /// The file is executable, and the destination does not record it.
    Executable,
}

/// What a destination refuses of a tree, in path order; see [`refusals`].
///
/// It yields an error, then stops, if a directory it reads fails.
pub struct Refusals {
    tree: Tree,
    to: Destination,
    walk: Walk,
    /// The folded names seen so far in each directory on the way to the
    /// entry being visited, the root's first.
    folded: Vec<HashMap<Vec<u8>, Bytes>>,
    /// Refusals found at the last entry and not yet yielded.
    pending: VecDeque<(Path, Refusal)>,
}

/// Everything `to` cannot hold of `tree`: each refusal with the path it is
/// at, in path order, found as the iterator advances. A path can have
/// several, which come in the order [`Refusal`] lists its cases. Nothing is
/// written, and file contents are not read.
///
/// Every path of the tree is visited, as writing the tree out would. A tree
/// that links to one directory under many paths has far more paths than
/// blocks: take refusals one at a time to bound the work on a tree that is
/// not trusted.
///
/// Fails as reads do.
pub fn refusals(tree: &Tree, to: &Destination) -> Result<Refusals, Error> {
    Ok(Refusals {
        tree: tree.clone(),
        to: *to,
        walk: tree.walk()?,
        folded: Vec::new(),
        pending: VecDeque::new(),
    })
}

/// Check that `to` can hold all of `tree`, or fail with
/// [`Error::Unrepresentable`] at the first path, in path order, that it
/// cannot. Fails as reads do.
///
/// This visits every path of the tree until it finds a refusal, and cannot
/// be stopped: see [`refusals`] for a tree that is not trusted.
pub fn check(tree: &Tree, to: &Destination) -> Result<(), Error> {
    match refusals(tree, to)?.next().transpose()? {
        Some((path, refusal)) => Err(Error::Unrepresentable { path, refusal }),
        None => Ok(()),
    }
}

impl Refusals {
    /// Find what the destination refuses of `entry` at `path`.
    fn visit(&mut self, path: &Path, entry: &Entry) {
        let to = &self.to;
        let name = path.name().expect("a walked path has a name");
        let mut refuse = |refusal| self.pending.push_back((path.clone(), refusal));
        if let Some(limit) = to.max_name.filter(|&limit| name.len() > limit) {
            refuse(Refusal::NameTooLong { limit });
        }
        if let Some(limit) = to.max_path.filter(|&limit| path.key().len() > limit) {
            refuse(Refusal::PathTooLong { limit });
        }
        if to.utf8_names && std::str::from_utf8(name).is_err() {
            refuse(Refusal::NameNotUtf8);
        }
        if let Some(&byte) = name.iter().find(|byte| to.forbidden.contains(byte)) {
            refuse(Refusal::ForbiddenByte { byte });
        }
        if let Some(fold) = to.fold {
            // The names of one directory come together, in order, with what
            // is under each: keep one set of folded names for each directory
            // on the way to this entry.
            let depth = path.depth();
            self.folded.resize_with(depth, HashMap::new);
            let seen = &mut self.folded[depth - 1];
            match seen.get(&fold(name)) {
                Some(with) => refuse(Refusal::Collision { with: with.clone() }),
                None => drop(seen.insert(fold(name), Bytes::copy_from_slice(name))),
            }
        }
        match entry {
            Entry::Directory { root } if !to.empty_directories => {
                if self.tree.at(*root).is_empty() {
                    refuse(Refusal::EmptyDirectory);
                }
            }
            Entry::Symlink { .. } if !to.symlinks => refuse(Refusal::Symlink),
            Entry::File {
                executable: true, ..
            } if !to.executable_bit => refuse(Refusal::Executable),
            _ => {}
        }
    }
}

impl Iterator for Refusals {
    type Item = Result<(Path, Refusal), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(refusal) = self.pending.pop_front() {
                return Some(Ok(refusal));
            }
            match self.walk.next()? {
                Ok((path, entry)) => self.visit(&path, &entry),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}
