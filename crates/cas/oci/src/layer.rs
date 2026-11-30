use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{Read, Seek, Write},
    sync::{Arc, Mutex},
};

use covalence_cas_prolly::Map;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Content, Entry, Path, Tree, file};
use covalence_lib_data::Bytes;
use covalence_oci_spec::{Algorithm, Digest, media_type};
use sha2::Digest as _;

use crate::{Error, Metadata, Rootfs, rootfs::PORTABLE};

pub(crate) const WHITEOUT: &[u8] = b".wh.";
pub(crate) const OPAQUE: &[u8] = b".wh..wh..opq";
const BUFFER: usize = 64 * 1024;

pub(crate) fn archive(reason: &'static str) -> Error {
    Error::Archive { reason }
}

fn unsupported(feature: impl Into<String>) -> Error {
    Error::Unsupported {
        feature: feature.into(),
    }
}

pub(crate) fn decode_layer(
    media: &str,
    compressed: &[u8],
    diff_id: &Digest,
    maximum: u64,
) -> Result<File, Error> {
    let algorithm = diff_id
        .registered()
        .ok_or_else(|| unsupported("DiffID algorithm"))?;
    let mut reader: Box<dyn Read> = match media {
        media_type::OCI_LAYER => Box::new(compressed),
        media_type::OCI_LAYER_GZIP | media_type::DOCKER_LAYER => {
            Box::new(flate2::read::MultiGzDecoder::new(compressed))
        }
        media_type::OCI_LAYER_ZSTD => {
            let mut decoder = zstd::stream::read::Decoder::new(compressed)?;
            decoder.window_log_max(27)?;
            Box::new(decoder)
        }
        _ => return Err(unsupported(media)),
    };
    let (mut sha256, mut sha512) = (sha2::Sha256::new(), sha2::Sha512::new());
    let mut spool = tempfile::tempfile()?;
    let mut buffer = vec![0; BUFFER];
    let mut remaining = maximum;
    loop {
        let cap = remaining.saturating_add(1).min(BUFFER as u64) as usize;
        let size = reader.read(&mut buffer[..cap])?;
        if size == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(size as u64)
            .ok_or(Error::LayerSize { limit: maximum })?;
        let bytes = &buffer[..size];
        match algorithm {
            Algorithm::Sha256 => sha256.update(bytes),
            Algorithm::Sha512 => sha512.update(bytes),
        }
        spool.write_all(bytes)?;
    }
    let expected = diff_id.raw()?;
    let matches = match algorithm {
        Algorithm::Sha256 => expected.as_slice() == &sha256.finalize()[..],
        Algorithm::Sha512 => expected.as_slice() == &sha512.finalize()[..],
    };
    if !matches {
        return Err(Error::DiffId);
    }
    spool.rewind()?;
    Ok(spool)
}

/// A hardlink's target, resolved inside the image as containerd does: a
/// leading `/` names the image root, not the host's.
fn link_target(bytes: &[u8]) -> Result<Path, Error> {
    let start = bytes
        .iter()
        .position(|&byte| byte != b'/')
        .unwrap_or(bytes.len());
    path(&bytes[start..])
}

pub(crate) fn path(bytes: &[u8]) -> Result<Path, Error> {
    if bytes.is_empty() || bytes.starts_with(b"/") || bytes.len() > 4096 {
        return Err(archive("invalid or absolute member path"));
    }
    let parts: Vec<_> = bytes
        .split(|&byte| byte == b'/')
        .filter(|part| !matches!(*part, b"" | b"."))
        .collect();
    if parts.len() > 128 || parts.iter().any(|part| !covalence_cas_vfs::is_name(part)) {
        return Err(archive("invalid, traversing or too-deep member path"));
    }
    Path::from_names(parts).map_err(Into::into)
}

pub(crate) fn timestamp(bytes: &[u8]) -> Result<(i64, u32), Error> {
    let input = std::str::from_utf8(bytes).map_err(|_| archive("invalid PAX mtime"))?;
    let (integer, fraction) = input.split_once('.').unwrap_or((input, ""));
    let seconds: i64 = integer.parse().map_err(|_| archive("invalid PAX mtime"))?;
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(archive("invalid PAX mtime fraction"));
    }
    let nanos = fraction
        .bytes()
        .take(9)
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0u32, |acc, digit| acc * 10 + u32::from(digit - b'0'));
    if integer.starts_with('-') && nanos != 0 {
        Ok((
            seconds
                .checked_sub(1)
                .ok_or_else(|| archive("mtime out of range"))?,
            1_000_000_000 - nanos,
        ))
    } else {
        Ok((seconds, nanos))
    }
}

fn metadata(input: &mut tar::Entry<'_, &mut File>) -> Result<Metadata, Error> {
    let header = input.header();
    let mut result = Metadata::implicit((header.mode()? & 0o7777) as u16);
    result.uid = header
        .uid()?
        .try_into()
        .map_err(|_| archive("uid out of range"))?;
    result.gid = header
        .gid()?
        .try_into()
        .map_err(|_| archive("gid out of range"))?;
    result.mtime_seconds = header
        .mtime()?
        .try_into()
        .map_err(|_| archive("mtime out of range"))?;
    if let Some(extensions) = input.pax_extensions()? {
        let mut seen = HashSet::new();
        for extension in extensions {
            let extension = extension?;
            let key = extension.key_bytes();
            if !seen.insert(key) {
                return Err(archive("duplicate PAX key"));
            }
            let value = extension.value_bytes();
            if let Some(name) = key.strip_prefix(b"SCHILY.xattr.") {
                let Some(local) = name.strip_prefix(b"user.") else {
                    return Err(unsupported("non-user xattr namespace"));
                };
                if local.is_empty() || name.len() > 255 || name.contains(&0) || value.len() > 65536
                {
                    return Err(archive("invalid xattr name or size"));
                }
                result
                    .xattrs
                    .insert(Bytes::copy_from_slice(name), Bytes::copy_from_slice(value));
            } else {
                match key {
                    b"mtime" => (result.mtime_seconds, result.mtime_nanos) = timestamp(value)?,
                    b"uid" | b"gid" => {
                        let number = std::str::from_utf8(value)
                            .ok()
                            .and_then(|text| text.parse::<u32>().ok())
                            .ok_or_else(|| archive("invalid PAX owner ID"))?;
                        if key == b"uid" {
                            result.uid = number;
                        } else {
                            result.gid = number;
                        }
                    }
                    b"path" | b"linkpath" | b"size" | b"uname" | b"gname" | b"atime" | b"ctime"
                    | b"charset" | b"hdrcharset" | b"comment" => {}
                    _ => {
                        return Err(unsupported(format!(
                            "PAX key {:?}",
                            String::from_utf8_lossy(key)
                        )));
                    }
                }
            }
        }
    }
    if result.uid == u32::MAX || result.gid == u32::MAX {
        return Err(archive("reserved owner ID"));
    }
    if input.header().entry_type().is_symlink() {
        result = symlink_metadata(result);
    }
    Ok(result)
}

fn whiteout(path: &Path, entry: &tar::Entry<'_, &mut File>) -> Result<Option<(Path, bool)>, Error> {
    let Some(name) = path.name() else {
        return Ok(None);
    };
    let Some(target) = name.strip_prefix(WHITEOUT) else {
        return Ok(None);
    };
    if !entry.header().entry_type().is_file() || entry.size() != 0 {
        return Err(archive("whiteout must be an empty regular file"));
    }
    let parent = path.parent().expect("whiteout path has a name");
    if name == OPAQUE {
        Ok(Some((parent, false)))
    } else {
        if target.starts_with(WHITEOUT) || !covalence_cas_vfs::is_name(target) {
            return Err(archive("invalid whiteout target"));
        }
        Ok(Some((parent.join(target)?, true)))
    }
}

pub(crate) struct Inode {
    pub(crate) content: Content,
    pub(crate) metadata: Metadata,
}

pub(crate) enum Node {
    Directory(Metadata),
    File(Arc<Mutex<Inode>>),
    Symlink(Bytes, Metadata),
}

/// A symlink entry, checking its target and that it has no xattrs.
pub(crate) fn symlink(target: &[u8], attrs: Metadata) -> Result<Node, Error> {
    if target.is_empty() || target.len() > 4095 || target.contains(&0) {
        return Err(archive("invalid symlink target"));
    }
    if !attrs.xattrs.is_empty() {
        return Err(unsupported("symlink xattrs"));
    }
    Ok(Node::Symlink(Bytes::copy_from_slice(target), attrs))
}

/// Symlinks read as mode 0777, whatever their header says.
pub(crate) fn symlink_metadata(mut attrs: Metadata) -> Metadata {
    attrs.mode = 0o777;
    attrs
}

/// Accumulate checked OCI layers without extracting anything onto the host filesystem.
///
/// The only host filesystem writes are an anonymous temporary spool and any
/// writes made by the supplied block store.
pub struct Projection {
    cas: Arc<dyn Cas>,
    nodes: BTreeMap<Path, Node>,
    failed: bool,
}

impl Projection {
    /// Start from an empty filesystem with a root directory.
    pub fn new(cas: Arc<dyn Cas>) -> Self {
        Self {
            cas,
            nodes: BTreeMap::from([(Path::root(), Node::Directory(Metadata::implicit(0o755)))]),
            failed: false,
        }
    }

    /// Verify the entire uncompressed layer against `diff_id`, then apply it.
    ///
    /// Call in manifest order, base first. `maximum` bounds decoded bytes,
    /// including tar headers and padding. This checks the DiffID, not the
    /// compressed descriptor. After any failure, discard the projection.
    pub fn apply(
        &mut self,
        media_type: &str,
        compressed: &[u8],
        diff_id: &Digest,
        maximum: u64,
    ) -> Result<(), Error> {
        self.guarded(|projection| {
            let mut spool = decode_layer(media_type, compressed, diff_id, maximum)?;
            projection.apply_verified(&mut spool)
        })
    }

    fn apply_verified(&mut self, spool: &mut File) -> Result<(), Error> {
        let mut tar = tar::Archive::new(&mut *spool);
        for entry in tar.entries()? {
            let entry = entry?;
            if entry.header().entry_type().is_pax_global_extensions() {
                continue;
            }
            let path = path(&entry.path_bytes())?;
            if let Some((target, inclusive)) = whiteout(&path, &entry)? {
                self.remove(&target, inclusive);
            }
        }
        let mut buffer = vec![0; BUFFER];
        loop {
            let size = spool.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            if buffer[..size].iter().any(|&byte| byte != 0) {
                return Err(archive("nonzero bytes after end of tar"));
            }
        }
        spool.rewind()?;

        let mut tar = tar::Archive::new(spool);
        for entry in tar.entries()? {
            let mut entry = entry?;
            if entry.header().entry_type().is_pax_global_extensions() {
                continue;
            }
            let name = path(&entry.path_bytes())?;
            let kind = entry.header().entry_type();
            let attrs = metadata(&mut entry)?;
            if name.is_root() {
                if !kind.is_dir() || entry.size() != 0 {
                    return Err(archive("root member is not an empty directory header"));
                }
                continue;
            }
            self.ensure_parents(&name)?;
            if whiteout(&name, &entry)?.is_some() {
                continue;
            }
            if !kind.is_file() && entry.size() != 0 {
                return Err(archive("non-file entry carries data"));
            }
            let node = if kind.is_dir() {
                Node::Directory(attrs)
            } else if kind.is_symlink() {
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| archive("missing symlink target"))?;
                symlink(&target, attrs)?
            } else if kind.is_hard_link() {
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| archive("missing hardlink target"))?;
                self.hardlink(&name, &link_target(&target)?, attrs)?
            } else if kind.is_file() {
                let mut writer = file::Writer::new(&*self.cas, PORTABLE);
                loop {
                    let size = entry.read(&mut buffer)?;
                    if size == 0 {
                        break;
                    }
                    writer.write(&buffer[..size])?;
                }
                let content = writer.finish()?;
                if content.size != entry.size() {
                    return Err(archive("truncated regular file"));
                }
                Node::File(Arc::new(Mutex::new(Inode {
                    content,
                    metadata: attrs,
                })))
            } else {
                return Err(unsupported(format!(
                    "tar entry type {:#04x}",
                    kind.as_byte()
                )));
            };
            self.put(name, node);
        }
        Ok(())
    }

    /// The entry a hardlink member at `name` to `target` puts.
    ///
    /// A link to a regular file shares its inode: both names then have the
    /// header's metadata, keeping xattrs it does not name. A link to a
    /// symlink is a copy of the symlink, since symlinks have no inode here.
    pub(crate) fn hardlink(
        &self,
        name: &Path,
        target: &Path,
        mut attrs: Metadata,
    ) -> Result<Node, Error> {
        if target.starts_with(name) {
            return Err(archive("hardlink target removed by its own entry"));
        }
        match self.nodes.get(target) {
            Some(Node::File(inode)) => {
                let mut data = inode.lock().expect("private inode lock");
                attrs.xattrs = merge_xattrs(&data.metadata.xattrs, attrs.xattrs);
                data.metadata = attrs;
                Ok(Node::File(inode.clone()))
            }
            Some(Node::Symlink(link, _)) => symlink(link, symlink_metadata(attrs)),
            _ => Err(archive(
                "hardlink target is not an existing regular file or symlink",
            )),
        }
    }

    /// Put `node` at `name`, whose parents are directories. A directory over
    /// a directory keeps its children and the xattrs the new one does not
    /// name; anything else replaces the path and everything below it.
    pub(crate) fn put(&mut self, name: Path, mut node: Node) {
        if let (Node::Directory(new), Some(Node::Directory(old))) =
            (&mut node, self.nodes.get(&name))
        {
            new.xattrs = merge_xattrs(&old.xattrs, std::mem::take(&mut new.xattrs));
        } else {
            self.remove(&name, true);
        }
        self.nodes.insert(name, node);
    }

    /// The entry at `path`, if any.
    pub(crate) fn node(&self, path: &Path) -> Option<&Node> {
        self.nodes.get(path)
    }

    /// The block store entries are written to.
    pub(crate) fn cas(&self) -> &Arc<dyn Cas> {
        &self.cas
    }

    /// Run `change` on the projection, poisoning it if `change` fails.
    pub(crate) fn guarded<T>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if self.failed {
            return Err(Error::Incomplete);
        }
        self.failed = true;
        let result = change(self)?;
        self.failed = false;
        Ok(result)
    }

    /// Create the missing ancestors of `path` as implicit directories.
    pub(crate) fn ensure_parents(&mut self, path: &Path) -> Result<(), Error> {
        let mut missing = Vec::new();
        let mut parent = path.parent();
        while let Some(path) = parent {
            match self.nodes.get(&path) {
                Some(Node::Directory(_)) => break,
                Some(_) => return Err(archive("entry lies below a non-directory")),
                None => {
                    parent = path.parent();
                    missing.push(path);
                }
            }
        }
        for path in missing {
            self.nodes
                .insert(path, Node::Directory(Metadata::implicit(0o755)));
        }
        Ok(())
    }

    /// Remove `path` and, unless `inclusive` is false, the entry itself; its
    /// descendants always.
    pub(crate) fn remove(&mut self, path: &Path, inclusive: bool) {
        let keys: Vec<_> = self
            .nodes
            .range(path.clone()..)
            .take_while(|(candidate, _)| candidate.starts_with(path))
            .filter(|(candidate, _)| inclusive || *candidate != path)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.nodes.remove(&key);
        }
    }

    /// Store the portable tree and the canonical extended metadata map.
    pub fn finish(self) -> Result<Rootfs, Error> {
        if self.failed {
            return Err(Error::Incomplete);
        }
        let cas = self.cas;
        let empty = Tree::empty(cas.clone(), PORTABLE)?;
        let mut entries = Vec::new();
        let mut metadata = Vec::with_capacity(self.nodes.len());
        let mut groups = HashMap::new();
        for (path, node) in &self.nodes {
            if let Node::File(inode) = node {
                let group = groups
                    .entry(Arc::as_ptr(inode))
                    .or_insert_with(|| (path.clone(), 0usize));
                group.1 += 1;
            }
        }
        let mut paths = self.nodes.into_iter().peekable();
        while let Some((path, node)) = paths.next() {
            let (entry, attrs) = match node {
                Node::Directory(attrs) => {
                    let is_nonempty = paths.peek().is_some_and(|(next, _)| next.is_under(&path));
                    (
                        (!path.is_root() && !is_nonempty).then(|| Entry::directory(empty.root())),
                        attrs,
                    )
                }
                Node::File(inode) => {
                    let (first, count) = groups
                        .get(&Arc::as_ptr(&inode))
                        .expect("every inode has a path");
                    let data = inode.lock().expect("private inode lock");
                    let mut attrs = data.metadata.clone();
                    if *count > 1 {
                        attrs.hardlink = Some(first.clone());
                    }
                    let entry = if attrs.mode & 0o111 != 0 {
                        Entry::executable(data.content)
                    } else {
                        Entry::file(data.content)
                    };
                    (Some(entry), attrs)
                }
                Node::Symlink(target, attrs) => (Some(Entry::symlink(target)), attrs),
            };
            metadata.push((path.key().clone(), attrs.value()));
            if let Some(entry) = entry {
                entries.push((path, entry));
            }
        }
        let tree = Tree::build(cas.clone(), PORTABLE, entries)?;
        Rootfs::store(tree, Map::build(cas, metadata)?)
    }
}

fn merge_xattrs(
    old: &BTreeMap<Bytes, Bytes>,
    updates: BTreeMap<Bytes, Bytes>,
) -> BTreeMap<Bytes, Bytes> {
    let mut merged = old.clone();
    merged.extend(updates);
    merged
}
