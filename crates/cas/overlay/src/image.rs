use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path as HostPath;

use composefs::MAX_INLINE_CONTENT;
use composefs::erofs::format::FormatVersion;
use composefs::erofs::writer::{ValidatedFileSystem, mkfs_erofs_versioned};
use composefs::fsverity::{Algorithm, EnableVerityError, Sha256HashValue, enable_verity_raw};
use composefs::mount::MountOptions;
use composefs::repository::{Repository, RepositoryConfig};
use composefs::tree::{Directory, FileSystem, Inode, Leaf, LeafContent, RegularFile, Stat};
use covalence_cas_vfs::{Entry, InodeMetadata, Path, Tree};
use rustix::fs::CWD;

use crate::Error;

type Object = Sha256HashValue;

pub(crate) fn build(tree: &Tree, staging: &HostPath) -> Result<OwnedFd, Error> {
    let probe = staging.join("verity-probe");
    fs::write(&probe, b"verity")?;
    let verity = match enable_verity_raw::<Object>(File::open(&probe)?) {
        Ok(()) => true,
        Err(EnableVerityError::FilesystemNotSupported) => false,
        Err(err) => return Err(io::Error::other(err).into()),
    };
    fs::remove_file(probe)?;
    let config = RepositoryConfig::new(Algorithm::for_hash::<Object>());
    let config = if verity {
        config
    } else {
        config.set_insecure()
    };
    let (repository, _) =
        Repository::init_path(CWD, staging.join("objects"), config).map_err(compose_error)?;
    let image = encode(tree, &repository)?;
    let digest = repository
        .write_image(None, &image)
        .map_err(compose_error)?;
    Ok(repository
        .mount_digest(&digest, &MountOptions::default())
        .map_err(compose_error)?)
}

fn encode(tree: &Tree, repository: &Repository<Object>) -> Result<Box<[u8]>, Error> {
    let mut leaves = Vec::new();
    let root = directory(tree, repository, &mut leaves)?;
    let model = ValidatedFileSystem::new(FileSystem { root, leaves }).map_err(compose_error)?;
    // V1 places long symlink targets in data blocks and writes chunk indexes
    // for both kinds of external objects. Composefs hides its whiteout stubs.
    Ok(mkfs_erofs_versioned(&model, FormatVersion::V1))
}

fn directory(
    tree: &Tree,
    repository: &Repository<Object>,
    leaves: &mut Vec<Leaf<Object>>,
) -> Result<Directory<Object>, Error> {
    let mut dir = Directory::new(stat(tree.directory_metadata()?, 0o755));
    for (name, entry, metadata) in tree.list_with_metadata(&Path::root(), None, usize::MAX)? {
        let inode = match entry {
            Entry::Directory { root } => {
                Inode::Directory(Box::new(directory(&tree.at(root), repository, leaves)?))
            }
            Entry::Symlink { target } => {
                let content = LeafContent::Symlink(OsStr::from_bytes(&target).into());
                add_leaf(leaves, stat(metadata, 0o777), content)
            }
            Entry::File { executable, .. } => {
                let path = Path::root().join(&name)?;
                let content = tree.content(&path)?;
                let regular = if content.size > MAX_INLINE_CONTENT as u64 {
                    let input = TreeReader {
                        tree,
                        path: &path,
                        offset: 0,
                    };
                    let digest = repository
                        .ensure_object_from_reader(input, content.size)
                        .map_err(compose_error)?;
                    if repository.is_insecure() {
                        RegularFile::ExternalNoVerity(digest, content.size)
                    } else {
                        RegularFile::External(digest, content.size)
                    }
                } else {
                    RegularFile::Inline(tree.read(&path)?.to_vec().into_boxed_slice())
                };
                add_leaf(
                    leaves,
                    stat(metadata, if executable { 0o755 } else { 0o644 }),
                    LeafContent::Regular(regular),
                )
            }
        };
        dir.insert(OsStr::from_bytes(&name), inode);
    }
    Ok(dir)
}

fn add_leaf(
    leaves: &mut Vec<Leaf<Object>>,
    stat: Stat,
    content: LeafContent<Object>,
) -> Inode<Object> {
    let id = composefs::tree::generic_tree::LeafId(leaves.len());
    leaves.push(Leaf { stat, content });
    Inode::leaf(id)
}

fn stat(metadata: InodeMetadata, mode: u16) -> Stat {
    let (st_mtim_sec, st_mtim_nsec) = metadata.times.mtime.parts();
    Stat {
        st_mode: metadata.mode.unwrap_or(mode).into(),
        st_uid: 0,
        st_gid: 0,
        st_mtim_sec,
        st_mtim_nsec,
        xattrs: Default::default(),
    }
}

struct TreeReader<'a> {
    tree: &'a Tree,
    path: &'a Path,
    offset: u64,
}

impl Read for TreeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self
            .tree
            .read_at(self.path, self.offset, buf.len() as u64)
            .map_err(io::Error::other)?;
        buf[..bytes.len()].copy_from_slice(&bytes);
        self.offset += bytes.len() as u64;
        Ok(bytes.len())
    }
}

fn compose_error(error: impl Into<covalence_lib_error::BoxError>) -> io::Error {
    io::Error::other(error.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use composefs::erofs::reader::erofs_to_filesystem;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;
    use covalence_cas_vfs::Profile;

    #[test]
    fn image_round_trips_inline_and_external_objects() {
        let cas = MemoryCas::default().into_dyn();
        let bytes = vec![0x5a; 150_000];
        let target = vec![b's'; covalence_cas_vfs::MAX_TARGET];
        let tree = Tree::empty(cas, Profile::TIMESTAMPS_32K)
            .unwrap()
            .write(&Path::parse("ff").unwrap(), &bytes, true)
            .unwrap()
            .write(&Path::parse("inline").unwrap(), b"short", false)
            .unwrap()
            .insert(
                &Path::parse("link").unwrap(),
                Entry::symlink(target.clone()),
            )
            .unwrap();
        let scratch = tempfile::tempdir_in("/dev/shm")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let config = RepositoryConfig::new(Algorithm::for_hash::<Object>()).set_insecure();
        let (repository, _) =
            Repository::init_path(CWD, scratch.path().join("repo"), config).unwrap();
        let image = encode(&tree, &repository).unwrap();
        let fs = erofs_to_filesystem::<Object>(&image).unwrap();
        assert_eq!(fs.root.entries().count(), 3);
        let external = fs.root.get_file(OsStr::new("ff"), &fs.leaves).unwrap();
        let RegularFile::ExternalNoVerity(digest, length) = external else {
            panic!("expected an external file");
        };
        assert_eq!(*length, bytes.len() as u64);
        assert!(repository.read_object(digest).unwrap() == bytes);
        let inline = fs.root.get_file(OsStr::new("inline"), &fs.leaves).unwrap();
        assert!(matches!(inline, RegularFile::Inline(bytes) if &**bytes == b"short"));
        let link = fs.root.leaf_id(OsStr::new("link")).unwrap();
        assert!(
            matches!(&fs.leaf(link).content, LeafContent::Symlink(value) if value.as_bytes() == target)
        );
    }
}
