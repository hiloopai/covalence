use std::path::Path;

use covalence_git_object::{Kind, Object, Oid};

use crate::{Error, ObjectFormat};

/// A complete local pack and its matching index, read through gitoxide.
///
/// Use immutable files validated by Git (for example, with `git index-pack`).
/// This decoder does not validate pack checksums or authorize indexed IDs.
/// For thin packs with external bases use [`crate::Pack`] instead.
pub struct CachedPack {
    bundle: gix_pack::Bundle,
    format: ObjectFormat,
}

impl CachedPack {
    /// Open a `.pack` or `.idx` file and its sibling in the given format.
    pub fn open(path: impl AsRef<Path>, format: ObjectFormat) -> Result<Self, Error> {
        let hash = match format {
            ObjectFormat::Sha1 => gix_hash::Kind::Sha1,
            ObjectFormat::Sha256 => gix_hash::Kind::Sha256,
        };
        let bundle = gix_pack::Bundle::at(path, hash).map_err(|source| Error::Cached {
            source: source.into(),
        })?;
        if bundle.pack.num_objects() != bundle.index.num_objects() {
            return Err(Error::Idx { what: "pack count" });
        }
        if bundle.index.pack_checksum() != bundle.pack.checksum() {
            return Err(Error::Idx {
                what: "pack checksum mismatch",
            });
        }
        Ok(Self { bundle, format })
    }

    /// Decode each indexed object in ID order, sharing a delta cache across reads.
    ///
    /// The returned ID is the index's claim, not a hash of the decoded bytes.
    pub fn objects(&self) -> impl Iterator<Item = Result<(Oid, Object), Error>> + '_ {
        let mut cache = gix_pack::cache::lru::MemoryCappedHashmap::new(16 * 1024 * 1024);
        let mut inflate = Default::default();
        (0..self.bundle.index.num_objects()).map(move |index| {
            let id = self
                .format
                .id(self.bundle.index.oid_at_index(index).as_bytes());
            let mut content = Vec::new();
            let (data, _) = self
                .bundle
                .get_object_by_index(index, &mut content, &mut inflate, &mut cache)
                .map_err(|source| Error::Cached {
                    source: source.into(),
                })?;
            let kind = match data.kind {
                gix_object::Kind::Blob => Kind::Blob,
                gix_object::Kind::Commit => Kind::Commit,
                gix_object::Kind::Tree => Kind::Tree,
                gix_object::Kind::Tag => Kind::Tag,
            };
            Ok((id, Object::new(kind, content)))
        })
    }
}
