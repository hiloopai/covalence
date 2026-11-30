use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File, Permissions},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, PermissionsExt, symlink},
    },
    path::Path,
};

use crate::{Entry, Profile, Tree, file};

use super::Error;

/// Restore a verified candidate-profile tree into a new directory.
///
/// The caller must control the output parent and prevent concurrent changes
/// to the new directory. On error output can be partial. Files get mode
/// 0644 or 0755, directories 0755, and symlink targets are not followed.
pub fn restore(tree: &Tree, destination: &Path) -> Result<(), Error> {
    if tree.profile() != Profile::CANDIDATE {
        return Err(Error::Unsupported {
            reason: "only the candidate filesystem profile is supported",
        });
    }
    tree.verify()?;
    DirBuilder::new().mode(0o700).create(destination)?;
    fs::set_permissions(destination, Permissions::from_mode(0o700))?;
    for next in tree.walk()? {
        let (relative, entry) = next?;
        let path = destination.join(OsStr::from_bytes(&relative.to_slash()));
        match entry {
            Entry::Directory { .. } => {
                fs::create_dir(&path)?;
                fs::set_permissions(&path, Permissions::from_mode(0o755))?;
            }
            Entry::Symlink { target } => symlink(OsStr::from_bytes(&target), &path)?,
            Entry::File {
                executable,
                content,
            } => {
                let mut out: File = File::create_new(&path)?;
                let mut offset = 0;
                while offset < content.size {
                    let bytes = file::read(
                        tree.cas().as_ref(),
                        tree.profile(),
                        content,
                        offset,
                        1 << 20,
                    )?;
                    out.write_all(&bytes)?;
                    offset += bytes.len() as u64;
                }
                out.set_permissions(Permissions::from_mode(if executable {
                    0o755
                } else {
                    0o644
                }))?;
            }
        }
    }
    fs::set_permissions(destination, Permissions::from_mode(0o755))?;
    Ok(())
}
