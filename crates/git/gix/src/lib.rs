#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use covalence_cas_trait::{Error, Get};
use covalence_lib_cid::{Cid, GitSha1, GitSha256};
use covalence_lib_data::Bytes;
use gix_object::Find;

/// A native reader for loose and packed Git objects, with no subprocesses.
///
/// This is an optional implementation of the CAS [`Get`] trait. It can be held
/// as `Arc<dyn Get<Cid<GitSha1>> + Send + Sync>` or its SHA-256 counterpart.
/// Reads on one handle are serialized; each result owns its bytes.
pub struct Odb {
    hash: gix_hash::Kind,
    handle: Mutex<gix_odb::HandleArc>,
}

impl Odb {
    /// Open the object directory of a SHA-1 Git repository.
    /// Pass the objects directory itself, such as `.git/objects`.
    pub fn open(objects_dir: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::with_hash(objects_dir.as_ref(), gix_hash::Kind::Sha1)
    }

    /// Open the object directory of a SHA-256 Git repository.
    pub fn open_sha256(objects_dir: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::with_hash(objects_dir.as_ref(), gix_hash::Kind::Sha256)
    }

    fn with_hash(path: &Path, hash: gix_hash::Kind) -> std::io::Result<Self> {
        let store = gix_odb::Store::at_opts(
            path.to_path_buf(),
            hash,
            &mut std::iter::empty(),
            Default::default(),
        )?;
        Ok(Self {
            hash,
            handle: Mutex::new(Arc::new(store).to_cache_arc()),
        })
    }

    fn read(&self, hash: gix_hash::Kind, digest: &[u8]) -> Result<Option<Bytes>, Error> {
        if hash != self.hash {
            return Ok(None);
        }
        let id = gix_hash::ObjectId::from_bytes_or_panic(digest);
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut content = Vec::new();
        let Some(object) = handle
            .try_find(&id, &mut content)
            .map_err(|source| Error::Backend {
                source: source.into(),
            })?
        else {
            return Ok(None);
        };
        let mut block = format!("{} {}\0", object.kind, object.data.len()).into_bytes();
        block.extend_from_slice(object.data);
        Ok(Some(block.into()))
    }
}

impl Get<Cid<GitSha1>> for Odb {
    fn get_unchecked(&self, key: &Cid<GitSha1>) -> Result<Option<Bytes>, Error> {
        self.read(gix_hash::Kind::Sha1, key.digest())
    }
}

impl Get<Cid<GitSha256>> for Odb {
    fn get_unchecked(&self, key: &Cid<GitSha256>) -> Result<Option<Bytes>, Error> {
        self.read(gix_hash::Kind::Sha256, key.digest())
    }
}
