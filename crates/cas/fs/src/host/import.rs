use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::Path as HostPath,
    sync::Arc,
};

use covalence_cas_trait::Cas;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};

use super::{Entry, Error, Profile, Tree};
use crate::{Path, file::Writer};

fn flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK
}

fn os_error(errno: rustix::io::Errno) -> io::Error {
    errno.into()
}

pub(super) fn open_file(path: &HostPath) -> Result<File, Error> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(Error::Unsupported {
            reason: "expected a regular file",
        });
    }
    let file = File::from(fs::open(path, flags(), Mode::empty()).map_err(os_error)?);
    if !file.metadata()?.is_file() {
        return Err(Error::Unsupported {
            reason: "source changed file type",
        });
    }
    Ok(file)
}

pub(super) fn regular_file(cas: &dyn Cas, mut file: File) -> Result<Entry, Error> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::Unsupported {
            reason: "source changed file type",
        });
    }
    let mut buffer = [0; 32 * 1024];
    let mut writer = Writer::new(cas, Profile::CANDIDATE);
    loop {
        let n = match file.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        writer.write(&buffer[..n])?;
    }
    Ok(Entry::File {
        executable: metadata.permissions().mode() & 0o100 != 0,
        content: writer.finish()?,
    })
}

/// Import a Unix directory into a store without promising a point-in-time cut.
///
/// Preserves raw names, empty directories, symlink targets and the owner
/// execute bit on regular files. Special files fail with an unsupported error.
pub fn import_dir(cas: &Arc<dyn Cas>, source: &HostPath) -> Result<Tree, Error> {
    // Open children relative to their parent descriptor without following
    // replacements by symlinks. This does not make the traversal atomic.
    let dir_flags = flags() | OFlags::DIRECTORY;
    let root = fs::open(source, dir_flags, Mode::empty()).map_err(os_error)?;
    let mut stack = vec![(Path::root(), Dir::new(root).map_err(os_error)?, Vec::new())];
    loop {
        let (_, dir, entries) = stack.last_mut().expect("root returns when popped");
        let Some(item) = dir.read().transpose().map_err(os_error)? else {
            let (name, _, entries) = stack.pop().expect("current directory");
            let tree = Tree::build(cas.clone(), Profile::CANDIDATE, entries)?;
            if let Some((_, _, parent)) = stack.last_mut() {
                parent.push((name, Entry::directory(tree.root())));
                continue;
            }
            return Ok(tree);
        };
        let name = item.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let path = Path::from_names([name.to_bytes()])?;
        let fd = dir.fd().map_err(os_error)?;
        let stat = fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(os_error)?;
        let entry = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let subdir = fs::openat(fd, name, dir_flags, Mode::empty()).map_err(os_error)?;
                stack.push((path, Dir::new(subdir).map_err(os_error)?, Vec::new()));
                continue;
            }
            FileType::Symlink => {
                let target = fs::readlinkat(fd, name, Vec::new()).map_err(os_error)?;
                Entry::symlink(target.into_bytes())
            }
            FileType::RegularFile => {
                let file = fs::openat(fd, name, flags(), Mode::empty()).map_err(os_error)?;
                regular_file(cas.as_ref(), file.into())?
            }
            _ => {
                return Err(Error::Unsupported {
                    reason: "special file in source tree",
                });
            }
        };
        entries.push((path, entry));
    }
}
