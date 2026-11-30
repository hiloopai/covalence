use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path as HostPath;

use covalence_cas_vfs::{
    Content, Entry, InodeMetadata, InodeTimes, MAX_TARGET, Path, Profile, Timestamp, Tree, diff,
    file,
};
use rustix::fs::{Dir, Mode, OFlags, lgetxattr, major, minor, open};
use rustix::io::Errno;

use crate::{Error, FsDeltaV1};

/// What to do when a cut encounters a special file.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SpecialFiles {
    /// Fail the cut.
    #[default]
    Error,
    /// Omit the inode and report its path, even if it obscures a basis entry.
    Skip,
}

/// The snapshot and delta from a quiescent upper directory.
pub struct Cut {
    /// The tree after the cut.
    pub result: Tree,
    /// The canonical delta from the previous tree.
    pub delta: FsDeltaV1,
    /// Special files omitted by the explicit skip policy, in path order.
    pub skipped: Vec<Path>,
}

/// Harvest a private, quiescent OverlayFS upper directory against its exact basis.
///
/// Both OverlayFS xattr namespaces are recognized. The caller must prevent
/// all mutations of the mount and backing directories throughout the scan.
pub fn harvest(basis: &Tree, upper: &HostPath, special: SpecialFiles) -> Result<Cut, Error> {
    harvest_with_root(basis, upper, special, None, None)
}

pub(crate) fn harvest_with_root(
    basis: &Tree,
    upper: &HostPath,
    special: SpecialFiles,
    initial_root: Option<InodeMetadata>,
    user_xattr: Option<bool>,
) -> Result<Cut, Error> {
    let mut scan = Scan {
        basis,
        empty: Tree::empty(basis.cas().clone(), basis.profile())?,
        files: HashMap::new(),
        special,
        skipped: Vec::new(),
        namespaces: match user_xattr {
            Some(true) => &["user"],
            Some(false) => &["trusted"],
            None => &["trusted", "user"],
        },
    };
    let root = fs::symlink_metadata(upper)?;
    if !root.is_dir() {
        return Err(Error::Invalid {
            reason: "upper path must be a directory",
        });
    }
    let mut result = scan.directory(upper, &Path::root(), Some(Path::root()), None, &root)?;
    if let Some(initial) = initial_root.filter(|_| basis.profile().has_timestamps()) {
        let found = result.directory_metadata()?;
        let basis = basis.directory_metadata()?;
        let unchanged = |a, b, c| if a == b { c } else { a };
        result = result.with_directory_metadata(InodeMetadata {
            times: InodeTimes {
                atime: unchanged(found.times.atime, initial.times.atime, basis.times.atime),
                mtime: unchanged(found.times.mtime, initial.times.mtime, basis.times.mtime),
                ctime: unchanged(found.times.ctime, initial.times.ctime, basis.times.ctime),
            },
            mode: if found.mode == initial.mode {
                basis.mode
            } else {
                found.mode
            },
        })?;
    }
    let (cid, delta) = diff(basis, &result)?;
    let delta = FsDeltaV1::decode(&delta.encode())?;
    if covalence_cas_vfs::Delta::from(delta).cid() != cid
        || delta.restore(basis)?.root() != result.root()
    {
        return Err(Error::NonCanonical);
    }
    scan.skipped.sort();
    Ok(Cut {
        result,
        delta,
        skipped: scan.skipped,
    })
}

struct Scan<'a> {
    basis: &'a Tree,
    empty: Tree,
    files: HashMap<(u64, u64), Content>,
    special: SpecialFiles,
    skipped: Vec<Path>,
    namespaces: &'static [&'static str],
}

impl Scan<'_> {
    fn directory(
        &mut self,
        upper: &HostPath,
        path: &Path,
        inherited: Option<Path>,
        parent: Option<&Path>,
        stat: &Metadata,
    ) -> Result<Tree, Error> {
        let lower = if let Some(value) = self.overlay_attr(upper, "redirect")? {
            let target = redirect(parent.or(path.parent().as_ref()), &value)?;
            self.basis.subtree(&target)?;
            Some(target)
        } else if self.overlay_attr(upper, "opaque")?.as_deref() == Some(b"y") {
            None
        } else {
            inherited
        };
        let tree = match &lower {
            Some(path) => self.basis.subtree(path)?,
            None => self.empty.clone(),
        };
        let mut edits = Vec::new();
        let fd = open(
            upper,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::NOATIME
                | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let mut dir = Dir::new(fd).map_err(io::Error::from)?;
        while let Some(child) = dir.read() {
            let child = child.map_err(io::Error::from)?;
            let name = child.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let relative = Path::root().join(name)?;
            let destination = path.join(name)?;
            let physical = upper.join(std::ffi::OsStr::from_bytes(name));
            let stat = fs::symlink_metadata(&physical)?;
            let existing = tree.lookup(&relative)?;
            let inode = self.inode(
                &physical,
                &destination,
                lower.as_ref(),
                existing.as_ref(),
                &stat,
            )?;
            if inode.is_some() || existing.is_some() {
                edits.push((relative, inode));
            }
        }
        let tree = tree.edit_with_metadata(edits)?;
        if tree.profile().has_timestamps() {
            Ok(tree.with_directory_metadata(metadata(tree.profile(), stat))?)
        } else {
            Ok(tree)
        }
    }

    fn inode(
        &mut self,
        physical: &HostPath,
        path: &Path,
        parent: Option<&Path>,
        existing: Option<&Entry>,
        stat: &Metadata,
    ) -> Result<Option<(Entry, InodeMetadata)>, Error> {
        let kind = stat.file_type();
        let mut meta = metadata(self.basis.profile(), stat);
        let entry = if kind.is_dir() {
            let lower = match (parent, existing) {
                (Some(parent), Some(Entry::Directory { .. })) => {
                    Some(parent.join(path.name().expect("child name"))?)
                }
                _ => None,
            };
            let directory = self.directory(physical, path, lower, parent, stat)?;
            meta = InodeMetadata::default();
            Entry::Directory {
                root: directory.root(),
            }
        } else if kind.is_symlink() {
            let target = fs::read_link(physical)?;
            let target = target.as_os_str().as_encoded_bytes();
            if target.len() > MAX_TARGET {
                return Err(Error::Invalid {
                    reason: "symlink target exceeds the VFS limit",
                });
            }
            Entry::Symlink {
                target: target.to_vec().into(),
            }
        } else if kind.is_char_device() && major(stat.rdev()) == 0 && minor(stat.rdev()) == 0 {
            return Ok(None);
        } else if kind.is_file() {
            if stat.len() == 0 && self.overlay_attr(physical, "whiteout")?.is_some() {
                return Ok(None);
            }
            let link = if self.overlay_attr(physical, "metacopy")?.is_some() {
                let source = if let Some(value) = self.overlay_attr(physical, "redirect")? {
                    self.basis
                        .lookup(&redirect(parent.or(path.parent().as_ref()), &value)?)?
                } else {
                    existing.cloned()
                };
                match source {
                    Some(Entry::File { content, .. }) => content,
                    _ => {
                        return Err(Error::Invalid {
                            reason: "metacopy has no basis file",
                        });
                    }
                }
            } else {
                self.content(physical, stat)?
            };
            Entry::File {
                content: link,
                executable: stat.mode() & 0o100 != 0,
            }
        } else {
            return match self.special {
                SpecialFiles::Error => Err(Error::SpecialFile { path: path.clone() }),
                SpecialFiles::Skip => {
                    self.skipped.push(path.clone());
                    Ok(None)
                }
            };
        };
        Ok(Some((entry, meta)))
    }

    fn content(&mut self, path: &HostPath, stat: &Metadata) -> Result<Content, Error> {
        let key = (stat.dev(), stat.ino());
        if let Some(link) = self.files.get(&key) {
            return Ok(*link);
        }
        let mut input = File::options()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NOATIME).bits() as i32)
            .open(path)?;
        let mut writer = file::Writer::new(self.basis.cas().as_ref(), self.basis.profile());
        let mut buf = [0; 64 * 1024];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write(&buf[..n])?;
        }
        let link = writer.finish()?;
        if stat.nlink() > 1 {
            self.files.insert(key, link);
        }
        Ok(link)
    }
}

fn redirect(parent: Option<&Path>, value: &[u8]) -> Result<Path, Error> {
    if let Some(absolute) = value.strip_prefix(b"/") {
        return if absolute.is_empty() {
            Ok(Path::root())
        } else {
            Ok(Path::parse(absolute)?)
        };
    }
    let relative = Path::parse(value)?;
    Ok(Path::from_names(
        parent
            .into_iter()
            .flat_map(Path::names)
            .chain(relative.names()),
    )?)
}

impl Scan<'_> {
    fn overlay_attr(&self, path: &HostPath, attr: &str) -> Result<Option<Vec<u8>>, Error> {
        for namespace in self.namespaces {
            let name = format!("{namespace}.overlay.{attr}");
            match lgetxattr(path, name.as_str(), &mut [0_u8; 0]) {
                Ok(0) => return Ok(Some(Vec::new())),
                Ok(len) => {
                    let mut value = vec![0; len];
                    let read = lgetxattr(path, name.as_str(), value.as_mut_slice())
                        .map_err(io::Error::from)?;
                    value.truncate(read);
                    return Ok(Some(value));
                }
                Err(Errno::NODATA | Errno::NOTSUP) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
        }
        Ok(None)
    }
}

pub(crate) fn metadata(profile: Profile, stat: &Metadata) -> InodeMetadata {
    let time =
        |seconds, nanos| Timestamp::new(seconds, nanos as u32).expect("normalized stat time");
    InodeMetadata {
        times: if profile.has_timestamps() {
            InodeTimes {
                atime: time(stat.atime(), stat.atime_nsec()),
                mtime: time(stat.mtime(), stat.mtime_nsec()),
                ctime: time(stat.ctime(), stat.ctime_nsec()),
            }
        } else {
            InodeTimes::default()
        },
        mode: profile.has_modes().then_some((stat.mode() & 0o777) as u16),
    }
}
