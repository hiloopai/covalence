use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Content, Entry, Path, file};
use covalence_lib_cid::{Bdasl, Blake3, Cid};

use crate::{Error, Image, Metadata, Rootfs, descriptor, rootfs::PORTABLE, runnable_identity};

/// Convergence of two admitted images at their filesystem and launch boundaries.
#[derive(Debug, PartialEq, Eq)]
pub struct Convergence {
    /// Whether the extended filesystem roots are equal.
    pub rootfs_equal: bool,
    /// Same-path regular files with identical payloads, regardless of metadata.
    pub identical_files: u64,
    /// Payload chunk occurrences in those files, including repeated chunks.
    pub identical_file_blocks: u64,
    /// Occurrences whose chunk CIDs agree at the same offset in both files.
    pub shared_blocks: u64,
    /// Whether the runnable identities are equal.
    pub runnable_equal: bool,
    /// Paths that differ in type, metadata or payload, sorted by path key.
    pub differences: Vec<Path>,
}

impl Convergence {
    /// Report the fraction of identical-file chunks shared, if there are any.
    pub fn shared_ratio(&self) -> Option<f64> {
        (self.identical_file_blocks != 0)
            .then(|| self.shared_blocks as f64 / self.identical_file_blocks as f64)
    }
}

/// Compare two admitted images using their stored file links and launch descriptors.
///
/// Counts refer to same-path files and count payload chunks by occurrence.
/// Empty files count as identical files with zero payload chunks. Use
/// [`verify_convergence_independently`] to replay the check from the two roots.
pub fn converge(cas: Arc<dyn Cas>, a: &Image, b: &Image) -> Result<Convergence, Error> {
    let a_root = Rootfs::open(cas.clone(), a.rootfs().root())?;
    let b_root = Rootfs::open(cas.clone(), b.rootfs().root())?;
    let a_entries = a_root
        .tree()
        .walk()?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let b_entries = b_root
        .tree()
        .walk()?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let paths = a_entries
        .keys()
        .chain(b_entries.keys())
        .cloned()
        .chain([Path::root()])
        .collect::<BTreeSet<_>>();
    let mut result = Convergence {
        rootfs_equal: a_root.root() == b_root.root(),
        identical_files: 0,
        identical_file_blocks: 0,
        shared_blocks: 0,
        runnable_equal: runnable_identity(&descriptor(a)?)? == runnable_identity(&descriptor(b)?)?,
        differences: Vec::new(),
    };
    for path in paths {
        let left = a_entries.get(&path);
        let right = b_entries.get(&path);
        if a_root.metadata(&path)? != b_root.metadata(&path)? || !same_entry(left, right) {
            result.differences.push(path.clone());
        }
        if let (Some(Entry::File { content: a, .. }), Some(Entry::File { content: b, .. })) =
            (left, right)
            && a == b
        {
            let blocks = block_count(&*cas, *a)?;
            result.identical_files += 1;
            result.identical_file_blocks += blocks;
            // The content link and size are equal, so both walks would
            // follow the same positions and checked chunk CIDs in this CAS.
            result.shared_blocks += blocks;
        }
    }
    Ok(result)
}

fn same_entry(a: Option<&Entry>, b: Option<&Entry>) -> bool {
    matches!(
        (a, b),
        (Some(Entry::Directory { .. }), Some(Entry::Directory { .. }))
    ) || a == b
}

fn block_count(cas: &dyn Cas, content: Content) -> Result<u64, Error> {
    let mut count = 0;
    file::locate(cas, PORTABLE, content, 0, content.size, &mut |_| {
        count += 1;
        Ok(())
    })?;
    Ok(count)
}

/// Independent verification of the two filesystem roots.
#[derive(Debug, PartialEq, Eq)]
pub struct TreeVerification {
    /// Whether the roots and all of their projected entries are equal.
    pub rootfs_equal: bool,
    /// Same-path regular files with equal checked bytes.
    pub identical_files: u64,
    /// The number of payload chunk occurrences in those files.
    pub identical_file_blocks: u64,
    /// The number of those occurrences with the same checked CID.
    pub shared_blocks: u64,
    /// Paths whose type, metadata or payload differs, sorted by path key.
    pub differences: Vec<Path>,
}

/// Walk two extended CAS trees independently of image admission and convergence.
///
/// Checks complete trees and metadata maps, including hardlinks and every
/// file's payload. Compares corresponding file bytes and verifies that equal
/// files share their content link and chunk CIDs. Unequal valid trees return
/// their differences. Missing blocks and violations of the projection or
/// chunk sharing invariants return errors.
pub fn verify_convergence_independently(
    cas: Arc<dyn Cas>,
    root_a: Cid<Bdasl>,
    root_b: Cid<Bdasl>,
) -> Result<TreeVerification, Error> {
    let a = checked_tree(cas.clone(), root_a)?;
    let b = checked_tree(cas.clone(), root_b)?;
    let mut result = TreeVerification {
        rootfs_equal: root_a == root_b,
        identical_files: 0,
        identical_file_blocks: 0,
        shared_blocks: 0,
        differences: Vec::new(),
    };
    for (path, (attrs, left)) in &a {
        let Some((right_attrs, right)) = b.get(path) else {
            result.differences.push(path.clone());
            continue;
        };
        let entries_equal = match (left, right) {
            (None, None) | (Some(Entry::Directory { .. }), Some(Entry::Directory { .. })) => true,
            (Some(Entry::Symlink { target: a }), Some(Entry::Symlink { target: b })) => a == b,
            (
                Some(Entry::File {
                    content: a,
                    executable: a_exec,
                }),
                Some(Entry::File {
                    content: b,
                    executable: b_exec,
                }),
            ) => {
                let (equal, count, shared) = compare_payloads(&*cas, *a, *b)?;
                if equal {
                    result.identical_files += 1;
                    result.identical_file_blocks += count;
                    result.shared_blocks += shared;
                }
                equal && a_exec == b_exec
            }
            _ => false,
        };
        if attrs != right_attrs || !entries_equal {
            result.differences.push(path.clone());
        }
    }
    result
        .differences
        .extend(b.keys().filter(|path| !a.contains_key(*path)).cloned());
    result.differences.sort_unstable();
    if result.rootfs_equal != result.differences.is_empty()
        || result.identical_file_blocks != result.shared_blocks
    {
        return Err(Error::Record);
    }
    Ok(result)
}

type Snapshot = BTreeMap<Path, (Metadata, Option<Entry>)>;

fn checked_tree(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Result<Snapshot, Error> {
    let rootfs = Rootfs::open(cas, root)?;
    let tree = rootfs.tree();
    tree.verify()?;
    let mut paths = rootfs
        .checked_metadata()?
        .into_iter()
        .map(|(path, attrs)| (path, (attrs, None)))
        .collect::<Snapshot>();
    let root_path = Path::root();
    if paths.get(&root_path).map(|(attrs, _)| attrs) != Some(&Metadata::implicit(0o755)) {
        return Err(Error::Record);
    }
    let mut directories = vec![root_path];
    while let Some(dir) = directories.pop() {
        let mut after = None;
        loop {
            const PAGE: usize = 128;
            let page = tree.list(&dir, after.as_deref(), PAGE)?;
            let more = page.len() == PAGE;
            after = page.last().map(|(name, _)| name.clone());
            for (name, entry) in page {
                let path = dir.join(&name)?;
                if path.depth() > 128 || path.to_slash().len() > 4096 {
                    return Err(Error::Record);
                }
                if matches!(entry, Entry::Directory { .. }) {
                    directories.push(path.clone());
                }
                let (_, slot) = paths.get_mut(&path).ok_or(Error::Record)?;
                *slot = Some(entry);
            }
            if !more {
                break;
            }
        }
    }
    let mut groups = BTreeMap::new();
    for (path, (attrs, entry)) in &paths {
        if attrs.uid == u32::MAX || attrs.gid == u32::MAX {
            return Err(Error::Record);
        }
        match entry {
            None if path.is_root() => {}
            Some(Entry::File {
                content,
                executable,
            }) if *executable == (attrs.mode & 0o111 != 0) => {
                if let Some(first) = &attrs.hardlink {
                    let Some((
                        first_attrs,
                        Some(Entry::File {
                            content: first_content,
                            ..
                        }),
                    )) = paths.get(first)
                    else {
                        return Err(Error::Record);
                    };
                    if first > path || attrs != first_attrs || content != first_content {
                        return Err(Error::Record);
                    }
                    *groups.entry(first).or_insert(0) += 1;
                }
            }
            Some(Entry::Directory { .. }) if attrs.hardlink.is_none() => {}
            Some(Entry::Symlink { .. })
                if attrs.hardlink.is_none() && attrs.xattrs.is_empty() && attrs.mode == 0o777 => {}
            _ => return Err(Error::Record),
        }
    }
    if groups.values().any(|&count| count < 2) {
        return Err(Error::Record);
    }
    Ok(paths)
}

fn compare_payloads(cas: &dyn Cas, a: Content, b: Content) -> Result<(bool, u64, u64), Error> {
    if a.size != b.size {
        return Ok((false, 0, 0));
    }
    let chunk_size = PORTABLE.chunk_size();
    let mut offset = 0;
    let mut count = 0;
    let mut shared = 0;
    while offset < a.size {
        let left = file::read(cas, PORTABLE, a, offset, chunk_size)?;
        let right = file::read(cas, PORTABLE, b, offset, chunk_size)?;
        if left != right {
            return Ok((false, 0, 0));
        }
        let cid = Blake3::of(&left);
        let len = left.len() as u64;
        if len != (a.size - offset).min(chunk_size) {
            return Err(Error::Record);
        }
        let names = |content| {
            let mut found = None;
            file::locate(cas, PORTABLE, content, offset, len, &mut |extent| {
                found = Some(extent.chunk);
                Ok(())
            })?;
            Ok::<_, Error>(found)
        };
        count += 1;
        if names(a)? == Some(cid) && names(b)? == Some(cid) {
            shared += 1;
        }
        offset += len;
    }
    if a.link != b.link {
        return Err(Error::Record);
    }
    Ok((true, count, shared))
}
