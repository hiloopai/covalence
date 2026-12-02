use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path as HostPath;

use covalence_cas_vfs::{
    Content, Entry, InodeMetadata, InodeTimes, MAX_TARGET, Path, Profile, Timestamp, Tree, diff,
    file,
};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, fgetxattr, fstat, major, minor, openat,
    readlinkat, statat,
};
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
/// Pass `user_xattr: true` when the OverlayFS mount uses the `userxattr`
/// option (`user.overlay.*`), or `false` for the privileged `trusted.overlay.*`
/// namespace. In `userxattr` mode, only `opaque` and `whiteout` extended
/// attributes are honored. The caller must prevent all mutations of the mount
/// and backing directories throughout the scan.
pub fn harvest(
    basis: &Tree,
    upper: &HostPath,
    special: SpecialFiles,
    user_xattr: bool,
) -> Result<Cut, Error> {
    harvest_with_root(basis, upper, special, None, user_xattr)
}

pub(crate) fn harvest_with_root(
    basis: &Tree,
    upper: &HostPath,
    special: SpecialFiles,
    initial_root: Option<InodeMetadata>,
    user_xattr: bool,
) -> Result<Cut, Error> {
    let mut scan = Scan {
        basis,
        empty: Tree::empty(basis.cas().clone(), basis.profile())?,
        files: HashMap::new(),
        special,
        skipped: Vec::new(),
        user_xattr,
    };
    let root = statat(CWD, upper, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    if FileType::from_raw_mode(root.st_mode) != FileType::Directory {
        return Err(Error::Invalid {
            reason: "upper path must be a directory",
        });
    }
    let root_fd = open_dir_verified(CWD, upper, &root)?;
    let mut result = scan.directory(root_fd, &Path::root(), Some(Path::root()), None, &root)?;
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
    user_xattr: bool,
}

impl Scan<'_> {
    fn directory(
        &mut self,
        dir_fd: OwnedFd,
        path: &Path,
        inherited: Option<Path>,
        parent: Option<&Path>,
        stat: &Stat,
    ) -> Result<Tree, Error> {
        let lower = if let Some(value) = self.overlay_attr(&dir_fd, "redirect")? {
            let target = redirect(parent.or(path.parent().as_ref()), &value)?;
            self.basis.subtree(&target)?;
            Some(target)
        } else if self.overlay_attr(&dir_fd, "opaque")?.as_deref() == Some(b"y") {
            None
        } else {
            inherited
        };
        let tree = match &lower {
            Some(path) => self.basis.subtree(path)?,
            None => self.empty.clone(),
        };
        let mut edits = Vec::new();
        let mut dir = Dir::new(dir_fd).map_err(io::Error::from)?;
        while let Some(child) = dir.read() {
            let child = child.map_err(io::Error::from)?;
            let name_cstr = child.file_name();
            let name = name_cstr.to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let relative = Path::root().join(name)?;
            let destination = path.join(name)?;
            let dir_borrowed = dir.fd().map_err(io::Error::from)?;
            let stat = statat(dir_borrowed, name_cstr, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io::Error::from)?;
            let existing = tree.lookup(&relative)?;
            let inode = self.inode(
                dir_borrowed,
                name_cstr,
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
            Ok(tree.with_directory_metadata(metadata(tree.profile(), stat)?)?)
        } else {
            Ok(tree)
        }
    }

    fn inode(
        &mut self,
        parent_fd: impl AsFd,
        name: &std::ffi::CStr,
        path: &Path,
        parent: Option<&Path>,
        existing: Option<&Entry>,
        stat: &Stat,
    ) -> Result<Option<(Entry, InodeMetadata)>, Error> {
        let kind = FileType::from_raw_mode(stat.st_mode);
        let mut meta = metadata(self.basis.profile(), stat)?;
        let entry = match kind {
            FileType::Directory => {
                let lower = match (parent, existing) {
                    (Some(parent), Some(Entry::Directory { .. })) => {
                        Some(parent.join(path.name().expect("child name"))?)
                    }
                    _ => None,
                };
                let child_fd = open_dir_verified(parent_fd, name, stat)?;
                let directory = self.directory(child_fd, path, lower, parent, stat)?;
                meta = InodeMetadata::default();
                Entry::Directory {
                    root: directory.root(),
                }
            }
            FileType::Symlink => {
                let target = readlinkat(parent_fd, name, Vec::new()).map_err(io::Error::from)?;
                let target = target.as_bytes();
                if target.len() > MAX_TARGET {
                    return Err(Error::Invalid {
                        reason: "symlink target exceeds the VFS limit",
                    });
                }
                Entry::Symlink {
                    target: target.to_vec().into(),
                }
            }
            FileType::CharacterDevice if major(stat.st_rdev) == 0 && minor(stat.st_rdev) == 0 => {
                return Ok(None);
            }
            FileType::RegularFile => {
                let file_fd = open_regular_verified(parent_fd, name, stat)?;
                if stat.st_size == 0 && self.overlay_attr(&file_fd, "whiteout")?.is_some() {
                    return Ok(None);
                }
                let link = if self.overlay_attr(&file_fd, "metacopy")?.is_some() {
                    let source = if let Some(value) = self.overlay_attr(&file_fd, "redirect")? {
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
                    self.content(file_fd, stat)?
                };
                Entry::File {
                    content: link,
                    executable: stat.st_mode & 0o100 != 0,
                }
            }
            _ => {
                return match self.special {
                    SpecialFiles::Error => Err(Error::SpecialFile { path: path.clone() }),
                    SpecialFiles::Skip => {
                        self.skipped.push(path.clone());
                        Ok(None)
                    }
                };
            }
        };
        Ok(Some((entry, meta)))
    }

    fn content(&mut self, fd: OwnedFd, stat: &Stat) -> Result<Content, Error> {
        let key = (stat.st_dev, stat.st_ino);
        if let Some(link) = self.files.get(&key) {
            return Ok(*link);
        }
        let mut input = File::from(fd);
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
        if stat.st_nlink > 1 {
            self.files.insert(key, link);
        }
        Ok(link)
    }

    fn overlay_attr(&self, fd: impl AsFd, attr: &str) -> Result<Option<Vec<u8>>, Error> {
        if self.user_xattr && matches!(attr, "redirect" | "metacopy") {
            return Ok(None);
        }
        let namespace = if self.user_xattr { "user" } else { "trusted" };
        let name = format!("{namespace}.overlay.{attr}");
        let fd = fd.as_fd();
        match fgetxattr(fd, name.as_str(), &mut [0_u8; 0]) {
            Ok(0) => Ok(Some(Vec::new())),
            Ok(len) => {
                let mut value = vec![0; len];
                let read =
                    fgetxattr(fd, name.as_str(), value.as_mut_slice()).map_err(io::Error::from)?;
                value.truncate(read);
                Ok(Some(value))
            }
            Err(Errno::NODATA | Errno::NOTSUP) => Ok(None),
            Err(error @ (Errno::PERM | Errno::ACCESS)) => Err(io::Error::from(error).into()),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }
}

fn open_with_noatime<P: rustix::path::Arg + Copy, Fd: AsFd>(
    dirfd: Fd,
    path: P,
    base_flags: OFlags,
) -> Result<OwnedFd, Errno> {
    let dirfd = dirfd.as_fd();
    match openat(dirfd, path, base_flags | OFlags::NOATIME, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(Errno::PERM) => openat(dirfd, path, base_flags, Mode::empty()),
        Err(err) => Err(err),
    }
}

fn open_dir_verified<P: rustix::path::Arg + Copy, Fd: AsFd>(
    dirfd: Fd,
    path: P,
    expected: &Stat,
) -> Result<OwnedFd, Error> {
    let fd = open_with_noatime(
        dirfd,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
    )
    .map_err(io::Error::from)?;
    let opened = fstat(&fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::Directory
        || (opened.st_dev, opened.st_ino) != (expected.st_dev, expected.st_ino)
    {
        return Err(Error::Invalid {
            reason: "upper directory entry changed during harvest",
        });
    }
    Ok(fd)
}

fn open_regular_verified<P: rustix::path::Arg + Copy, Fd: AsFd>(
    dirfd: Fd,
    path: P,
    expected: &Stat,
) -> Result<OwnedFd, Error> {
    let fd = open_with_noatime(
        dirfd,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
    )
    .map_err(io::Error::from)?;
    let opened = fstat(&fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile
        || (opened.st_dev, opened.st_ino) != (expected.st_dev, expected.st_ino)
    {
        return Err(Error::Invalid {
            reason: "upper file entry changed or is not a regular file",
        });
    }
    Ok(fd)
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

pub(crate) fn metadata(profile: Profile, stat: &Stat) -> Result<InodeMetadata, Error> {
    let time = |seconds: i64, nanos| -> Result<Timestamp, Error> {
        u32::try_from(nanos)
            .ok()
            .and_then(|nanos| Timestamp::new(seconds, nanos))
            .ok_or(Error::Invalid {
                reason: "inode timestamp is out of range",
            })
    };
    Ok(InodeMetadata {
        times: if profile.has_timestamps() {
            InodeTimes {
                atime: time(stat.st_atime, stat.st_atime_nsec)?,
                mtime: time(stat.st_mtime, stat.st_mtime_nsec)?,
                ctime: time(stat.st_ctime, stat.st_ctime_nsec)?,
            }
        } else {
            InodeTimes::default()
        },
        mode: profile.has_modes().then_some((stat.st_mode & 0o777) as u16),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::mkfifoat;

    #[test]
    fn metadata_rejects_out_of_range_timestamp_nanos() {
        let temp = tempfile::tempdir().unwrap();
        let mut stat = statat(CWD, temp.path(), AtFlags::SYMLINK_NOFOLLOW).unwrap();
        stat.st_mtime_nsec = 1_000_000_000;
        assert!(matches!(
            metadata(Profile::TIMESTAMPS, &stat),
            Err(Error::Invalid {
                reason: "inode timestamp is out of range"
            })
        ));
    }

    #[test]
    fn open_regular_verified_rejects_nonblocking_fifo_and_inode_swap() {
        let temp = tempfile::tempdir().unwrap();
        let dir_stat = statat(CWD, temp.path(), AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let dir_fd = open_dir_verified(CWD, temp.path(), &dir_stat).unwrap();

        let file_name = c"victim";
        std::fs::write(temp.path().join("victim"), b"hello").unwrap();
        let expected = statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW).unwrap();

        // Swap the regular file for a FIFO before opening; O_NONBLOCK prevents
        // blocking, and fstat rejects the non-regular file and mismatched inode.
        std::fs::remove_file(temp.path().join("victim")).unwrap();
        mkfifoat(&dir_fd, file_name, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(matches!(
            open_regular_verified(&dir_fd, file_name, &expected),
            Err(Error::Invalid {
                reason: "upper file entry changed or is not a regular file"
            })
        ));

        // Swap for a different regular file (different inode).
        std::fs::remove_file(temp.path().join("victim")).unwrap();
        std::fs::write(temp.path().join("other"), b"other").unwrap();
        std::fs::write(temp.path().join("victim"), b"replacement").unwrap();
        let replacement = statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        if (replacement.st_dev, replacement.st_ino) != (expected.st_dev, expected.st_ino) {
            assert!(matches!(
                open_regular_verified(&dir_fd, file_name, &expected),
                Err(Error::Invalid {
                    reason: "upper file entry changed or is not a regular file"
                })
            ));
        }
    }
}
