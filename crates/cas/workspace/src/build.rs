//! Building a frozen layer into a tree.
//!
//! Only the directories the layer changed, and their ancestors, are
//! rebuilt: each from its base map root with one batch of single-name
//! edits, deepest first. Everything else is reused by CID without being
//! read.

use std::collections::{BTreeMap, HashMap, HashSet};

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{
    Content, Entry, FileLink, InodeMetadata, InodeTimes, Path, Profile, Tree, file,
};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::Connection;

use crate::{
    Error, Ino, ROOT,
    content::FileState,
    journal::{self, InodeKind, Node},
    spool::SpoolReader,
};

/// The deepest a directory may be, to bound walks over a corrupt journal.
const MAX_DEPTH: usize = 1 << 16;

/// One step up from a directory: `(child, parent, name)`.
type Hop = (Ino, Ino, Bytes);

/// A built layer: the tree, and the new base of every inode it touched.
pub(crate) struct Built {
    pub tree: Cid<Bdasl>,
    /// `(ino, link, size)`: a rebuilt directory's root, or a file's content.
    /// A symlink, which has no link, is listed with its rows only.
    pub folds: Vec<(Ino, Option<Cid<Bdasl>>, u64)>,
}

/// What a build reads: the frozen layer's rows through `db`, spool bytes
/// through `spool`, blocks through `cas`.
pub(crate) struct Builder<'a> {
    pub db: &'a Connection,
    pub spool: &'a mut SpoolReader,
    pub cas: &'a dyn Cas,
    pub tree: &'a Tree,
    pub profile: Profile,
    pub layer: u64,
    pub empty_dir: Cid<Bdasl>,
}

impl Builder<'_> {
    /// The node of `ino` at the frozen layer.
    fn node(&self, ino: Ino) -> Result<Node, Error> {
        journal::node_at(self.db, ino, self.layer)?.ok_or_else(|| Error::Corrupt {
            reason: format!("inode {ino} has no row at layer {}", self.layer),
        })
    }

    fn inode(&self, ino: Ino) -> Result<journal::Inode, Error> {
        journal::inode(self.db, ino)?.ok_or_else(|| Error::Corrupt {
            reason: format!("inode {ino} is missing"),
        })
    }

    /// The path of directories from `dir` up to the root, as `(child,
    /// parent, name)` hops, or `None` if `dir` is not reachable.
    fn ancestry(&self, dir: Ino) -> Result<Option<Vec<Hop>>, Error> {
        let mut hops = Vec::new();
        let mut at = dir;
        while at != ROOT {
            if hops.len() > MAX_DEPTH {
                return Err(Error::Corrupt {
                    reason: "a directory chain does not reach the root".into(),
                });
            }
            let node = self.node(at)?;
            let (Some(parent), Some(name)) = (node.parent, node.name) else {
                return Ok(None);
            };
            // The parent must bind the name to this inode, by a recorded
            // binding or by its base.
            match journal::dirent_at(self.db, parent, &name, self.layer)? {
                None => {}
                Some(Some(bound)) if bound == at => {}
                Some(_) => return Ok(None),
            }
            hops.push((at, parent, name));
            at = parent;
        }
        Ok(Some(hops))
    }

    /// Build the frozen layer.
    pub(crate) fn build(mut self) -> Result<Built, Error> {
        let dirty: HashMap<Ino, Node> = journal::nodes_in(self.db, self.layer)?
            .into_iter()
            .map(|node| (node.ino, node))
            .collect();
        // The edits of each directory: name to inode, or removal.
        let mut edits: HashMap<Ino, BTreeMap<Bytes, Option<Ino>>> = HashMap::new();
        for (dir, name, ino) in journal::dirents_in(self.db, self.layer)? {
            edits.entry(dir).or_default().insert(name, ino);
        }
        for node in dirty.values() {
            if self.profile.has_timestamps() && self.inode(node.ino)?.kind == InodeKind::Directory {
                edits.entry(node.ino).or_default();
            }
            if let (Some(parent), Some(name)) = (node.parent, &node.name) {
                edits
                    .entry(parent)
                    .or_default()
                    .entry(name.clone())
                    .or_insert(Some(node.ino));
            }
        }
        // Keep the reachable directories, add their ancestors, and order
        // them deepest first.
        let mut depth: HashMap<Ino, usize> = HashMap::new();
        let dirs: Vec<Ino> = edits.keys().copied().collect();
        for dir in dirs {
            if depth.contains_key(&dir) {
                continue;
            }
            let Some(hops) = self.ancestry(dir)? else {
                continue;
            };
            let total = hops.len();
            for (index, (child, parent, name)) in hops.into_iter().enumerate() {
                depth.insert(child, total - index);
                edits
                    .entry(parent)
                    .or_default()
                    .entry(name)
                    .or_insert(Some(child));
            }
            depth.insert(ROOT, 0);
        }
        let mut order: Vec<Ino> = depth.keys().copied().collect();
        order.sort_by_key(|dir| (std::cmp::Reverse(depth[dir]), *dir));

        let mut rebuilt: HashMap<Ino, Cid<Bdasl>> = HashMap::new();
        let mut folds = Vec::new();
        let mut folded: HashSet<Ino> = HashSet::new();
        for dir in order {
            let inode = self.inode(dir)?;
            if inode.kind != InodeKind::Directory {
                return Err(Error::Corrupt {
                    reason: format!("inode {dir} has entries but is not a directory"),
                });
            }
            let base = inode.link.unwrap_or(self.empty_dir);
            let mut batch = Vec::new();
            for (name, target) in edits.remove(&dir).unwrap_or_default() {
                let path = Path::from_names([&name[..]])?;
                let entry = match target {
                    None => None,
                    Some(child) => Some(self.entry(child, &rebuilt, &mut folds, &mut folded)?),
                };
                batch.push((path, entry));
            }
            let mut tree = self.tree.at(base).edit_with_metadata(batch)?;
            if self.profile.has_timestamps() {
                let node = self.node(dir)?;
                tree = tree.with_directory_metadata(InodeMetadata {
                    times: node.times.0,
                    mode: node.mode,
                })?;
            }
            let root = tree.root();
            rebuilt.insert(dir, root);
            if folded.insert(dir) {
                folds.push((dir, Some(root), 0));
            }
        }
        // Dirty inodes the tree does not reach are left to the fold.
        let tree = match rebuilt.get(&ROOT) {
            Some(root) => *root,
            None => self.inode(ROOT)?.link.unwrap_or(self.empty_dir),
        };
        Ok(Built { tree, folds })
    }

    /// The entry of `ino` at the frozen layer, storing its content if it
    /// changed.
    fn entry(
        &mut self,
        ino: Ino,
        rebuilt: &HashMap<Ino, Cid<Bdasl>>,
        folds: &mut Vec<(Ino, Option<Cid<Bdasl>>, u64)>,
        folded: &mut HashSet<Ino>,
    ) -> Result<(Entry, InodeMetadata), Error> {
        let inode = self.inode(ino)?;
        let node = self.node(ino)?;
        let entry = match inode.kind {
            InodeKind::Directory => {
                let root = match rebuilt.get(&ino) {
                    Some(root) => *root,
                    None => inode.link.unwrap_or(self.empty_dir),
                };
                if !rebuilt.contains_key(&ino) && folded.insert(ino) {
                    folds.push((ino, Some(root), 0));
                }
                Entry::directory(root)
            }
            InodeKind::Symlink => {
                if folded.insert(ino) {
                    folds.push((ino, None, inode.base_size));
                }
                Entry::symlink(inode.target.clone().unwrap_or_default())
            }
            InodeKind::File => {
                let state = self.file(&inode)?;
                let content = state.store(self.cas, self.profile, &mut |layer, at, buf| {
                    self.spool.read(layer, at, buf)
                })?;
                if folded.insert(ino) {
                    folds.push((ino, Some(content.link.cid()), content.size));
                }
                Entry::File {
                    executable: node.exec,
                    content,
                }
            }
        };
        let times = if self.profile.has_timestamps() && !entry.is_directory() {
            node.times.0
        } else {
            InodeTimes::default()
        };
        let mode = if entry.is_directory() {
            None
        } else {
            node.mode
        };
        Ok((entry, InodeMetadata { times, mode }))
    }

    /// A file's state through the frozen layer.
    fn file(&self, inode: &journal::Inode) -> Result<FileState, Error> {
        file_state(self.db, inode, self.layer)
    }
}

/// A file's state through `layer`.
pub(crate) fn file_state(
    db: &Connection,
    inode: &journal::Inode,
    layer: u64,
) -> Result<FileState, Error> {
    let base = inode
        .link
        .map(|link| {
            Ok::<_, Error>(Content {
                link: FileLink::try_from(link).map_err(|_| Error::Corrupt {
                    reason: format!("inode {} has a link that is not a file link", inode.ino),
                })?,
                size: inode.base_size,
            })
        })
        .transpose()?;
    let mut layers = Vec::new();
    for node in journal::nodes_upto(db, inode.ino, layer)? {
        if node.layer == 0 {
            continue;
        }
        let extents = journal::extents(db, inode.ino, node.layer)?;
        layers.push((node, extents));
    }
    Ok(FileState { base, layers })
}

/// The empty file's content, stored.
pub(crate) fn empty_file(cas: &dyn Cas, profile: Profile) -> Result<Content, Error> {
    Ok(file::store(cas, profile, &[])?)
}
