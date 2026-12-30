//! Files another process may read while this one writes them: Lake's cache
//! and the host's mirrors are shared by every checkout on a host.

use crate::error::{IoResult, Result};
use covalence_cas_fs::materialize::{Mode, Staged};
use std::{
    io::{self, Write},
    path::Path,
};

/// Write `bytes` to `path` whole: a reader sees the old file or the new one,
/// never a partial one.
pub(crate) fn write(path: &Path, bytes: impl AsRef<[u8]>, operation: &str) -> Result<()> {
    write_with(path, operation, |file| file.write_all(bytes.as_ref()))
}

/// Replace `path` only after `write` has finished writing the temporary file.
pub(crate) fn write_with(
    path: &Path,
    operation: &str,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> Result<()> {
    let mut pending = Mode::Private.stage(path).operation(operation)?;
    write(pending.writer()).operation(operation)?;
    commit(pending, true).operation(operation)?;
    Ok(())
}

/// Shared mappings and directory pool files must be readable by other users.
pub(crate) fn commit(file: Staged, replace: bool) -> io::Result<bool> {
    #[cfg(unix)]
    file.as_file()
        .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    if replace {
        file.commit()
    } else {
        file.commit_new()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_write_leaves_the_old_file_and_removes_the_temporary_file() {
        use std::io;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        std::fs::write(&path, "old").unwrap();
        let result = super::write_with(&path, "write", |file| {
            file.write_all(b"partial")?;
            assert_eq!(std::fs::read(&path)?, b"old");
            Err(io::Error::other("failed to finish"))
        });
        assert_eq!(result.unwrap_err().to_string(), "write: failed to finish");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_write_replaces_the_file_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        super::write(&path, "{}", "write").unwrap();
        super::write(&path, "[1]", "write").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[1]");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, ["record.json"]);
    }
}
