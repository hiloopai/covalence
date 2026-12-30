//! Publish complete files in trusted, stable directories.
//!
//! [`Mode::verified`] checks a stream once for one or more destinations.
//! For formats with their own checks (for example a compressed copy whose
//! CID addresses decoded bytes), use [`Mode::stage`] and commit only after
//! those checks succeed. Publication is atomic per name, not crash-durable.

use std::{
    fs::{self, File, Permissions},
    io::{self, Seek, Write},
    path::{Path, PathBuf},
};

use covalence_blob_verify::{Expected, VerifyingWriter};
use covalence_cas_trait::{Cas, Error};
use covalence_lib_cid::Cid;

/// Stream a checked block to `path`, preserving permissions on replacement.
///
/// Uses the check in [`Cas::get_to`] without hashing again. Returns `None`
/// on a miss. On a miss or failure the destination is unchanged.
pub fn get_file(cas: &dyn Cas, key: &Cid, path: &Path) -> Result<Option<u64>, Error> {
    let io = |source| Error::Io { source };
    let mut staged = Mode::Preserve.stage(path).map_err(io)?;
    let len = cas.get_to(key, staged.writer())?;
    if len.is_some() {
        staged.commit().map_err(io)?;
    }
    Ok(len)
}

/// How a completed file becomes visible.
#[derive(Clone, Copy, Debug)]
pub enum Mode {
    /// Replace with an owner-private file.
    Private,
    /// Replace, keeping existing permissions or applying the usual creation mask.
    Preserve,
    /// Replace with a read-only file (0444 on Unix).
    ReadOnly,
    /// Install read-only unless the name already exists. Never replace it.
    CreateReadOnly,
}

/// A private file beside its destination. Dropping it abandons the write.
#[derive(Debug)]
pub struct Staged {
    path: PathBuf,
    file: File,
    target: Target,
}

#[derive(Debug)]
enum Target {
    Named(tempfile::TempPath, Mode, Option<Permissions>),
    #[cfg(target_os = "linux")]
    Unnamed(std::sync::Arc<File>),
}

impl Mode {
    /// Check the exact length and digest before publishing any name.
    ///
    /// Calls `fill` once, bounding writes by `expected`. Copies come from the
    /// verified descriptor, not a reopened path or hard link. Uses at most two
    /// staged files at once. Returns the number installed. On a publication
    /// error some complete files can remain; existing create-only files are
    /// neither replaced nor checked.
    pub fn verified(
        self,
        paths: &[impl AsRef<Path>],
        expected: Expected,
        fill: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<usize> {
        let Some((first, rest)) = paths.split_first() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let mut source = self.stage(first.as_ref())?;
        let mut sink = VerifyingWriter::new(&mut source.file, expected);
        fill(&mut sink)?;
        sink.flush()?;
        sink.verified()?;
        let mut count = 0;
        for path in rest {
            let mut copy = self.stage(path.as_ref())?;
            source.file.rewind()?;
            if io::copy(&mut source.file, &mut copy.file)? != expected.size() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            count += usize::from(copy.commit()?);
        }
        Ok(count + usize::from(source.commit()?))
    }

    /// Start a write without changing the destination. The parent must exist.
    pub fn stage(self, path: &Path) -> io::Result<Staged> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let permissions = match self {
            Self::Preserve => Some(match fs::metadata(path) {
                Ok(existing) => existing.permissions(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // Probe the creation mask without exposing any staged bytes.
                    let mut probe = tempfile::Builder::new();
                    #[cfg(unix)]
                    probe.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
                    probe
                        .prefix(".covalence-")
                        .tempfile_in(dir)?
                        .as_file()
                        .metadata()?
                        .permissions()
                }
                Err(error) => return Err(error),
            }),
            #[cfg(unix)]
            Self::ReadOnly => Some(std::os::unix::fs::PermissionsExt::from_mode(0o444)),
            _ => None,
        };
        let mut builder = tempfile::Builder::new();
        // The creating descriptor stays writable. Request the final mode
        // (0600 minus write bits, still subject to umask) at creation.
        #[cfg(unix)]
        if matches!(self, Self::CreateReadOnly) {
            builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o400));
        }
        let (file, temp) = builder.prefix(".covalence-").tempfile_in(dir)?.into_parts();
        Ok(Staged {
            path: path.to_owned(),
            file,
            target: Target::Named(temp, self, permissions),
        })
    }
}

/// Reuse one directory for many read-only, create-only writes. On Linux
/// this pins the directory and uses unnamed files where supported.
pub struct Folder<'a> {
    path: &'a Path,
    #[cfg(target_os = "linux")]
    handle: std::sync::Arc<File>,
    #[cfg(target_os = "linux")]
    named_only: std::sync::atomic::AtomicBool,
}

impl<'a> Folder<'a> {
    /// Prepare an existing folder for a batch of writes.
    pub fn open(path: &'a Path) -> io::Result<Self> {
        Ok(Self {
            path,
            #[cfg(target_os = "linux")]
            handle: File::open(path)?.into(),
            #[cfg(target_os = "linux")]
            named_only: false.into(),
        })
    }

    /// Stage a single file name with [`Mode::CreateReadOnly`].
    /// Returns `None` for a warm hit. A concurrent writer may still win at commit.
    pub fn stage_missing(&self, name: &str) -> io::Result<Option<Staged>> {
        let path = self.path_for(name)?;
        if path.try_exists()? {
            return Ok(None);
        }
        self.stage_path(path).map(Some)
    }

    /// Stage a single read-only file without probing the destination first.
    ///
    /// Use this after a batch existence check. [`Staged::commit`] still
    /// returns `false` instead of replacing a file created in the meantime.
    pub fn stage(&self, name: &str) -> io::Result<Staged> {
        self.stage_path(self.path_for(name)?)
    }

    fn path_for(&self, name: &str) -> io::Result<PathBuf> {
        if Path::new(name).file_name() != Some(name.as_ref()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(self.path.join(name))
    }

    fn stage_path(&self, path: PathBuf) -> io::Result<Staged> {
        // Avoid serializing creates in large, flat artifact directories. Link
        // the complete file into the same open directory in one operation.
        #[cfg(target_os = "linux")]
        if !self.named_only.load(std::sync::atomic::Ordering::Relaxed) {
            use rustix::fs::{Mode, OFlags, openat};
            match openat(
                &*self.handle,
                ".",
                OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o444),
            ) {
                Ok(fd) => {
                    return Ok(Staged {
                        path,
                        file: fd.into(),
                        target: Target::Unnamed(self.handle.clone()),
                    });
                }
                Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::ISDIR) => {
                    self.named_only
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Mode::CreateReadOnly.stage(&path)
    }
}

impl Staged {
    /// Stream into the unpublished file, for callers that perform their own checks.
    pub fn writer(&mut self) -> &mut dyn Write {
        &mut self.file
    }

    /// Access the staged descriptor for metadata or checks before committing.
    /// Files staged through [`Folder`] may be write-only.
    pub fn as_file(&self) -> &File {
        &self.file
    }

    /// Publish without replacing an existing name, regardless of the staging mode.
    /// Returns `false` if another file already occupies the name.
    pub fn commit_new(self) -> io::Result<bool> {
        self.place(true)
    }

    /// Publish after the caller's checks pass. Returns false for a create-only race.
    pub fn commit(self) -> io::Result<bool> {
        self.place(false)
    }

    fn place(self, create_only: bool) -> io::Result<bool> {
        let result = match self.target {
            Target::Named(temp, mode, permissions) => {
                if let Some(permissions) = permissions {
                    self.file.set_permissions(permissions)?;
                }
                #[cfg(not(unix))]
                if matches!(mode, Mode::ReadOnly | Mode::CreateReadOnly) {
                    let mut permissions = self.file.metadata()?.permissions();
                    permissions.set_readonly(true);
                    self.file.set_permissions(permissions)?;
                }
                drop(self.file);
                if !create_only && !matches!(mode, Mode::CreateReadOnly) {
                    return temp.persist(self.path).map(|()| true).map_err(|e| e.error);
                }
                temp.persist_noclobber(self.path).map_err(|e| e.error)
            }
            #[cfg(target_os = "linux")]
            Target::Unnamed(parent) => {
                use rustix::fs::{AtFlags, CWD, linkat};
                use std::os::fd::AsRawFd;
                let name = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
                let fd = format!("/proc/self/fd/{}", self.file.as_raw_fd());
                linkat(CWD, fd.as_str(), &*parent, name, AtFlags::SYMLINK_FOLLOW)
                    .map_err(io::Error::from)
            }
        };
        match result {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }
}
