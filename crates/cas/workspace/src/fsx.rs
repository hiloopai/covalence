//! Directory creation that survives a crash of the machine.

use std::{
    fs::{self, File},
    io,
    path::Path,
};

/// Create `path` and its missing ancestors, then sync the parent of each
/// directory created, so the new entries are on disk before anything in
/// them is acknowledged.
pub(crate) fn create_dir_durably(path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut at = path;
    while !at.exists() {
        missing.push(at.to_owned());
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => at = parent,
            _ => break,
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(path)?;
    for dir in missing.iter().rev() {
        if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}
