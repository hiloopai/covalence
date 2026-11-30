//! Recipe changes: filesystem operations applied directly to a projection, or
//! written as OCI layers that the importer applies to the same result.

use std::sync::{Arc, Mutex};

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Path, file};
use covalence_lib_data::Bytes;

use crate::{
    Error, Metadata, Projection,
    layer::{Inode, Node, OPAQUE, WHITEOUT, archive, path, symlink, symlink_metadata},
    rootfs::PORTABLE,
};

/// One deterministic filesystem operation of a recipe step, such as a
/// Dockerfile instruction.
///
/// [`Projection::apply_changes`] applies changes directly.
/// [`Projection::record_changes`] also writes them as uncompressed OCI layer
/// tars; [`Projection::apply`] gives the same filesystem from those layers.
///
/// - Paths name an entry below the root. Only [`Change::Clear`] may name the
///   root. No name may start with `.wh.`, which OCI layers reserve for
///   whiteouts.
/// - A [`Metadata`]'s `hardlink` field is ignored: hardlink groups come from
///   the projection. Owners, modes, times and `user.*` xattrs follow the
///   importer's rules. Symlinks always read as mode `0777` and carry no
///   xattrs.
/// - What goes in a PAX record must read back exactly: an xattr name holds
///   no `=` or newline and its value no newline, and a path or link target
///   longer than 100 bytes holds no newline. Both paths refuse the rest with
///   [`Error::Unsupported`].
/// - Missing parents are created as directories owned by 0 with mode `0755`
///   and time 0. A parent that is not a directory is an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Create or overwrite a regular file, replacing whatever was at the path.
    File {
        /// Where.
        path: Path,
        /// The file's bytes.
        bytes: Bytes,
        /// The file's metadata.
        metadata: Metadata,
    },
    /// Create a directory, or set an existing directory's metadata and keep
    /// its children and the xattrs `metadata` does not name.
    Directory {
        /// Where.
        path: Path,
        /// The directory's metadata.
        metadata: Metadata,
    },
    /// Create or overwrite a symlink.
    Symlink {
        /// Where.
        path: Path,
        /// The target bytes, which are recorded and never followed.
        target: Bytes,
        /// The link's metadata, with mode `0777`.
        metadata: Metadata,
    },
    /// Remove an entry and everything below it, if present. Written as a
    /// `.wh.<name>` whiteout.
    Remove {
        /// What.
        path: Path,
    },
    /// Remove everything below a directory and keep the directory, creating
    /// it if missing. Written as a `.wh..wh..opq` opaque marker.
    Clear {
        /// Which directory.
        path: Path,
    },
    /// Set an existing entry's metadata, such as clamping times to
    /// `SOURCE_DATE_EPOCH`. A regular file gets a new inode, leaving any
    /// hardlink group; it is written as the whole entry.
    Metadata {
        /// Where.
        path: Path,
        /// The new metadata.
        metadata: Metadata,
    },
}

impl Change {
    /// The path the change names.
    pub fn path(&self) -> &Path {
        match self {
            Change::File { path, .. }
            | Change::Directory { path, .. }
            | Change::Symlink { path, .. }
            | Change::Remove { path }
            | Change::Clear { path }
            | Change::Metadata { path, .. } => path,
        }
    }

    /// Whether the change is written as a whiteout or opaque marker, which
    /// must start a layer.
    fn is_marker(&self) -> bool {
        matches!(self, Change::Remove { .. } | Change::Clear { .. })
    }

    /// The archive path of the change's member, checked by the importer's
    /// own rules.
    fn member_path(&self) -> Result<Vec<u8>, Error> {
        let target = self.path();
        if target.names().any(|name| name.starts_with(WHITEOUT)) {
            return Err(archive("recipe path names a whiteout"));
        }
        let mut names: Vec<Vec<u8>> = target.names().map(<[u8]>::to_vec).collect();
        match self {
            Change::Clear { .. } => names.push(OPAQUE.to_vec()),
            _ => {
                let Some(last) = names.last_mut() else {
                    return Err(archive("recipe change names the root"));
                };
                if matches!(self, Change::Remove { .. }) {
                    last.splice(0..0, WHITEOUT.iter().copied());
                }
            }
        }
        let bytes = names.join(&b'/');
        // The importer refuses what it cannot parse, such as long paths.
        path(&bytes)?;
        if bytes.len() > HEADER_NAME {
            pax_record(b"path", &bytes)?;
        }
        Ok(bytes)
    }
}

/// The entry a change puts, given what is at its path.
fn entry(change: &Change, cas: &dyn Cas, existing: Option<&Node>) -> Result<Node, Error> {
    let checked = |metadata: &Metadata| -> Result<Metadata, Error> {
        let mut metadata = metadata.clone();
        metadata.hardlink = None;
        check_metadata(&metadata)?;
        Ok(metadata)
    };
    Ok(match change {
        Change::File {
            bytes, metadata, ..
        } => file_node(cas, bytes, checked(metadata)?)?,
        Change::Directory { metadata, .. } => Node::Directory(checked(metadata)?),
        Change::Symlink {
            target, metadata, ..
        } => symlink(target, symlink_metadata(checked(metadata)?))?,
        Change::Metadata { metadata, .. } => {
            let metadata = checked(metadata)?;
            match existing {
                None => {
                    return Err(Error::Absent {
                        path: change.path().clone(),
                    });
                }
                Some(Node::Directory(_)) => Node::Directory(metadata),
                Some(Node::File(inode)) => {
                    let content = inode.lock().expect("private inode lock").content;
                    Node::File(Arc::new(Mutex::new(Inode { content, metadata })))
                }
                Some(Node::Symlink(target, _)) => symlink(target, symlink_metadata(metadata))?,
            }
        }
        Change::Remove { .. } | Change::Clear { .. } => unreachable!("markers put no entry"),
    })
}

pub(crate) fn file_node(cas: &dyn Cas, bytes: &[u8], metadata: Metadata) -> Result<Node, Error> {
    let content = file::store(cas, PORTABLE, bytes)?;
    Ok(Node::File(Arc::new(Mutex::new(Inode {
        content,
        metadata,
    }))))
}

/// The importer's checks on metadata read from a tar header.
fn check_metadata(metadata: &Metadata) -> Result<(), Error> {
    if metadata.uid == u32::MAX || metadata.gid == u32::MAX {
        return Err(archive("reserved owner ID"));
    }
    if metadata.mode > 0o7777 || metadata.mtime_nanos >= 1_000_000_000 {
        return Err(archive("invalid mode or time"));
    }
    for (name, value) in &metadata.xattrs {
        let Some(local) = name.strip_prefix(b"user.") else {
            return Err(Error::Unsupported {
                feature: "non-user xattr namespace".into(),
            });
        };
        if local.is_empty() || name.len() > 255 || name.contains(&0) || value.len() > 65536 {
            return Err(archive("invalid xattr name or size"));
        }
        if std::str::from_utf8(name).is_err() {
            return Err(Error::Unsupported {
                feature: "non-UTF-8 xattr name".into(),
            });
        }
        pax_record(name, value)?;
    }
    Ok(())
}

/// Check that a PAX record with this key and value reads back as written.
///
/// The tar reader ends a record at the first newline and splits the key
/// from the value at the first `=`, so a key may hold neither and a value
/// no newline. Bytes that cannot be written exactly are refused by both
/// recipe paths, so that applying and recording agree.
fn pax_record(key: &[u8], value: &[u8]) -> Result<(), Error> {
    if key.contains(&b'=') || key.contains(&b'\n') || value.contains(&b'\n') {
        return Err(Error::Unsupported {
            feature: "a PAX record with `=` in its key or a newline".into(),
        });
    }
    Ok(())
}

/// Check that a symlink target too long for a header can go in a PAX
/// record. Member paths are checked by [`Change::member_path`].
fn check_encodable(node: &Node) -> Result<(), Error> {
    if let Node::Symlink(target, _) = node
        && target.len() > HEADER_NAME
    {
        pax_record(b"linkpath", target)?;
    }
    Ok(())
}

impl Projection {
    /// Apply recipe changes directly, in order, as the layers
    /// [`Projection::record_changes`] writes would.
    ///
    /// Errors are the importer's: [`Error::Archive`] for a path it would
    /// refuse or a parent that is not a directory, [`Error::Unsupported`]
    /// for metadata it cannot represent, and [`Error::Absent`] for a
    /// [`Change::Metadata`] of a missing path. After any failure, discard the
    /// projection.
    pub fn apply_changes(&mut self, changes: &[Change]) -> Result<(), Error> {
        self.guarded(|projection| {
            for change in changes {
                projection.apply_change(change, None)?;
            }
            Ok(())
        })
    }

    /// Apply recipe changes directly and return uncompressed OCI layer tars
    /// that reproduce them, base first.
    ///
    /// Applying the layers with [`Projection::apply`] to the filesystem this
    /// projection had before the call gives the filesystem it has after. A
    /// layer starts at each [`Change::Remove`] or [`Change::Clear`]: a
    /// whiteout acts only on the layers below it. [`Change::Metadata`] is
    /// written as the whole entry, reading a file's bytes back from the
    /// store. Returns no layers for no changes. Errors are those of
    /// [`Projection::apply_changes`].
    pub fn record_changes(&mut self, changes: &[Change]) -> Result<Vec<Vec<u8>>, Error> {
        self.guarded(|projection| {
            let mut layers = Vec::new();
            let mut current: Option<tar::Builder<Vec<u8>>> = None;
            for change in changes {
                if change.is_marker()
                    && let Some(layer) = current.take()
                {
                    layers.push(layer.into_inner()?);
                }
                let tar = current.get_or_insert_with(|| tar::Builder::new(Vec::new()));
                projection.apply_change(change, Some(tar))?;
            }
            if let Some(layer) = current {
                layers.push(layer.into_inner()?);
            }
            Ok(layers)
        })
    }

    /// Apply one change, first appending its member to `tar` if given.
    fn apply_change(
        &mut self,
        change: &Change,
        tar: Option<&mut tar::Builder<Vec<u8>>>,
    ) -> Result<(), Error> {
        let member = change.member_path()?;
        let target = change.path().clone();
        if change.is_marker() {
            if let Some(tar) = tar {
                let marker = Metadata::implicit(0o644);
                append(tar, &member, tar::EntryType::Regular, &marker, None, &[])?;
            }
            self.remove(&target, !matches!(change, Change::Clear { .. }));
            return self.ensure_parents(&path(&member)?);
        }
        let node = entry(change, &**self.cas(), self.node(&target))?;
        check_encodable(&node)?;
        if let Some(tar) = tar {
            self.write_entry(tar, &member, change, &node)?;
        }
        self.ensure_parents(&target)?;
        self.put(target, node);
        Ok(())
    }

    /// Append the member that puts `node`.
    fn write_entry(
        &self,
        tar: &mut tar::Builder<Vec<u8>>,
        member: &[u8],
        change: &Change,
        node: &Node,
    ) -> Result<(), Error> {
        match node {
            Node::Directory(metadata) => {
                append(tar, member, tar::EntryType::Directory, metadata, None, &[])
            }
            Node::Symlink(target, metadata) => append(
                tar,
                member,
                tar::EntryType::Symlink,
                metadata,
                Some(target),
                &[],
            ),
            Node::File(inode) => {
                let inode = inode.lock().expect("private inode lock");
                let bytes = match change {
                    Change::File { bytes, .. } => bytes.clone(),
                    _ => file::read_all(&**self.cas(), PORTABLE, inode.content)?,
                };
                let kind = tar::EntryType::Regular;
                append(tar, member, kind, &inode.metadata, None, &bytes)
            }
        }
    }
}

/// The longest name or link name a tar header holds without a PAX record.
const HEADER_NAME: usize = 100;

/// Append one member, using PAX records for long names, xattrs and times a
/// header cannot hold.
fn append(
    tar: &mut tar::Builder<Vec<u8>>,
    member: &[u8],
    kind: tar::EntryType,
    metadata: &Metadata,
    link: Option<&[u8]>,
    data: &[u8],
) -> Result<(), Error> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(data.len() as u64);
    header.set_mode(metadata.mode.into());
    header.set_uid(metadata.uid.into());
    header.set_gid(metadata.gid.into());
    header.set_mtime(metadata.mtime_seconds.max(0) as u64);
    let mut records: Vec<(String, Vec<u8>)> = Vec::new();
    if member.len() <= HEADER_NAME {
        header.as_old_mut().name[..member.len()].copy_from_slice(member);
    } else {
        records.push(("path".into(), member.to_vec()));
    }
    if let Some(link) = link {
        if link.len() <= HEADER_NAME {
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link);
        } else {
            records.push(("linkpath".into(), link.to_vec()));
        }
    }
    if metadata.mtime_nanos != 0 || metadata.mtime_seconds < 0 {
        records.push(("mtime".into(), pax_time(metadata).into_bytes()));
    }
    for (name, value) in &metadata.xattrs {
        let name = std::str::from_utf8(name).map_err(|_| Error::Unsupported {
            feature: "non-UTF-8 xattr name".into(),
        })?;
        records.push((format!("SCHILY.xattr.{name}"), value.to_vec()));
    }
    if !records.is_empty() {
        tar.append_pax_extensions(
            records
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_slice())),
        )?;
    }
    header.set_cksum();
    tar.append(&header, data)?;
    Ok(())
}

/// A PAX `mtime`: seconds and nanoseconds, negative times counting back.
pub(crate) fn pax_time(metadata: &Metadata) -> String {
    let (seconds, nanos) = (metadata.mtime_seconds, metadata.mtime_nanos);
    if nanos == 0 {
        seconds.to_string()
    } else if seconds < 0 {
        format!("-{}.{:09}", -(seconds + 1), 1_000_000_000 - nanos)
    } else {
        format!("{seconds}.{nanos:09}")
    }
}
