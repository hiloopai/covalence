//! A CAS-backed map from OCI digests to exact blobs, with tags.

use std::{fmt, io::Read, sync::Arc};

use sha2::Digest as _;

use covalence_cas_prolly::Map;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Blake3, Cid, Claim, Codec, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, ensure};
use covalence_oci_spec::{Algorithm, Digest, Index, Manifest, Name, Reference, Tag, media_type};

use crate::{
    Artifact, Image, ImageError,
    image::{
        InvalidSnafu, MissingBlockSnafu, NotFoundSnafu, RecordSnafu, SizeSnafu, StoreKeySnafu,
        UnsupportedSnafu, check_document_media,
    },
};

const DIGEST: u8 = b'd';
const CID: u8 = b'c';
const TAG: u8 = b't';

/// How the registry digest and CAS key were verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// Both hashes were computed locally.
    SelfHashed,
    /// Both hashes were checked against a descriptor fetched from a registry.
    Imported {
        /// The registry-qualified source reference.
        from: String,
    },
}

/// What the map records for one OCI digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    /// The OCI digest the blob was pushed under.
    pub digest: Digest,
    /// The raw BLAKE3 CID of the same bytes, the key in the CAS.
    pub cid: Blake3,
    /// The blob's size in bytes.
    pub size: u64,
    /// The media type given when the digest was first stored.
    pub media_type: String,
    /// How the digest mapping was verified.
    pub evidence: Evidence,
}

/// A parsed manifest or index, read through [`Rosetta::document`].
#[derive(Clone, Debug, PartialEq)]
pub enum Document {
    /// An image manifest, OCI or Docker schema 2.
    Manifest(Box<Manifest>),
    /// An image index or Docker manifest list.
    Index(Index),
}

/// OCI blobs kept byte for byte in a CAS, found by OCI digest.
///
/// The CAS keys bytes by BLAKE3; OCI names them by SHA-256 or SHA-512. A
/// Rosetta store keeps both names of each blob in a [Prolly map] on the same
/// CAS, so a registry or builder can serve the exact bytes a client pushed.
/// It is a value: each change returns a new [`Rosetta::root`] and leaves
/// earlier roots readable.
///
/// - [`Rosetta::put`] hashes the bytes with both functions. It refuses bytes
///   that do not have the claimed digest and records the CID it computed. A
///   digest already present keeps its first media type.
/// - [`Rosetta::get`] checks the bytes the CAS returns against the recorded
///   CID, the requested digest and the recorded size, so a faulty or
///   malicious store cannot substitute bytes.
/// - [`Rosetta::digest_of`] maps a CID back to the first digest it was
///   pushed under. Pushing the same bytes under another algorithm's digest
///   adds a forward entry only.
/// - [`Rosetta::tag`] points a repository tag at a stored manifest or index;
///   [`Rosetta::resolve`] reads it back.
///
/// The model `OciRosetta` in the repository's formal models states these
/// rules, with SHA-256 and SHA-512 digests. It proves the push-then-pull
/// round trip, that the reverse entry is the first digest stored and never
/// changes, and, for digests of one algorithm, that two digests never share
/// a CID. Hash collision resistance is assumed.
///
/// ```
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_oci::Rosetta;
/// use covalence_cas_trait::Cas;
/// use covalence_oci_spec::{Algorithm, Digest, Reference, media_type};
///
/// let mut store = Rosetta::empty(MemoryCas::default().into_dyn())?;
/// let manifest = br#"{"schemaVersion":2}"#;
/// let digest = Digest::sha256(manifest);
/// let info = store.put(&digest, media_type::OCI_MANIFEST, manifest.as_slice().into())?;
/// assert_eq!(store.get(&digest)?.as_deref(), Some(manifest.as_slice()));
/// assert_eq!(store.digest_of(&info.cid)?, Some(digest.clone()));
/// let repository = "library/example".parse()?;
/// store.tag(&repository, &"latest".parse()?, &digest)?;
/// let (resolved, _) = store.resolve(&repository, &Reference::Tag("latest".parse()?))?.unwrap();
/// assert_eq!(resolved.digest, digest);
/// assert!(store.put(&Digest::sha256(b"other"), "x", manifest.as_slice().into()).is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// [Prolly map]: covalence_cas_prolly::Map
#[derive(Clone)]
pub struct Rosetta {
    cas: Arc<dyn Cas>,
    map: Map,
}

impl fmt::Debug for Rosetta {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Rosetta")
            .field("root", &self.map.root())
            .finish_non_exhaustive()
    }
}

impl Rosetta {
    /// An empty store on `cas`.
    pub fn empty(cas: Arc<dyn Cas>) -> Result<Self, ImageError> {
        Ok(Self {
            map: Map::empty(cas.clone())?,
            cas,
        })
    }

    /// Reopen the store whose [`Rosetta::root`] is `root`. Entries are read
    /// and checked when used.
    pub fn open(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Self {
        Self {
            map: Map::open(cas.clone(), root),
            cas,
        }
    }

    /// The CID of the map: every digest, reverse entry and tag.
    pub fn root(&self) -> Cid<Bdasl> {
        self.map.root()
    }

    /// Store `bytes`, which must have `digest`, and return their entry.
    ///
    /// Storing a digest again writes the bytes to the CAS again, repairing a
    /// lost block, and returns the existing entry.
    ///
    /// Errors: [`ImageError::Unsupported`] for an unregistered digest
    /// algorithm, [`ImageError::Spec`] if the bytes do not have the digest,
    /// and store failures.
    pub fn put(
        &mut self,
        digest: &Digest,
        media_type: &str,
        bytes: Bytes,
    ) -> Result<BlobInfo, ImageError> {
        ensure!(
            digest.registered().is_some(),
            UnsupportedSnafu {
                reason: "descriptor digest algorithm"
            }
        );
        digest.verify(&bytes)?;
        self.put_fact(digest, media_type, Fact::of(bytes), Evidence::SelfHashed)
    }

    /// Verify an exact-length stream and store its SHA-256 and BLAKE3 mapping.
    ///
    /// The supplied size must already be within the caller's admission limit.
    /// Both hashes consume the same chunks. The CAS takes one whole block, so
    /// one object's bytes are retained in memory before the map is updated.
    pub fn put_stream(
        &mut self,
        digest: &Digest,
        media_type: &str,
        size: u64,
        reader: impl Read,
        evidence: Evidence,
    ) -> Result<BlobInfo, ImageError> {
        ensure!(
            digest.registered() == Some(Algorithm::Sha256),
            UnsupportedSnafu {
                reason: "registry stream digest must be SHA-256"
            }
        );
        let mut sha = sha2::Sha256::new();
        let fact = Fact::read_from(reader.take(size.saturating_add(1)), |chunk| {
            sha.update(chunk)
        })
        .map_err(|source| ImageError::Transfer {
            source: Box::new(source),
        })?;
        let actual = fact.bytes().len() as u64;
        ensure!(
            actual == size,
            SizeSnafu {
                digest: digest.clone(),
                expected: size,
                actual
            }
        );
        if sha.finalize().as_slice() != digest.raw()? {
            return Err(covalence_oci_spec::Error::Mismatch.into());
        }
        self.put_fact(digest, media_type, fact, evidence)
    }

    fn put_fact(
        &mut self,
        digest: &Digest,
        media_type: &str,
        fact: Fact<Blake3>,
        evidence: Evidence,
    ) -> Result<BlobInfo, ImageError> {
        let size = fact.bytes().len() as u64;
        let cid = *fact.claim();
        let stored = self.cas.put_fact(fact.widen())?;
        ensure!(stored == cid.into(), StoreKeySnafu);
        self.insert(BlobInfo {
            digest: digest.clone(),
            media_type: media_type.into(),
            cid,
            size,
            evidence,
        })
    }

    /// Record an admitted image's verified mappings and source reference.
    ///
    /// The image must have been admitted on the same CAS handle. The first
    /// mapping and its evidence are kept if the digest was already recorded.
    pub fn record_import(&mut self, image: &Image, from: &str) -> Result<(), ImageError> {
        self.record_descriptors(
            image.store(),
            image.verified_descriptors(),
            |digest| image.native_cid(digest),
            from,
        )
    }

    /// Record a verified standalone artifact's mappings and source reference.
    ///
    /// The artifact must have been admitted on the same CAS handle.
    pub fn record_artifact(&mut self, artifact: &Artifact, from: &str) -> Result<(), ImageError> {
        self.record_descriptors(
            artifact.store(),
            artifact.verified_descriptors(),
            |digest| artifact.native_cid(digest),
            from,
        )
    }

    fn record_descriptors<'a>(
        &mut self,
        store: &Arc<dyn Cas>,
        descriptors: impl Iterator<Item = &'a covalence_oci_spec::Descriptor>,
        native_cid: impl Fn(&Digest) -> Option<Cid<Bdasl>>,
        from: &str,
    ) -> Result<(), ImageError> {
        ensure!(
            Arc::ptr_eq(&self.cas, store),
            InvalidSnafu {
                reason: "imported closure and Rosetta must share a CAS handle",
            }
        );
        let mut next = self.clone();
        for descriptor in descriptors {
            let cid = native_cid(&descriptor.digest)
                .and_then(|cid| cid.raw_blake3())
                .context(RecordSnafu)?;
            next.insert(BlobInfo {
                digest: descriptor.digest.clone(),
                cid,
                size: descriptor.size,
                media_type: descriptor.media_type.clone(),
                evidence: Evidence::Imported { from: from.into() },
            })?;
        }
        self.map = next.map;
        Ok(())
    }

    /// Verify and copy a mapping from another catalog on the same CAS handle.
    ///
    /// Returns the checked bytes and source entry. Existing entries retain
    /// their original media type and evidence.
    pub fn copy_verified(
        &mut self,
        source: &Self,
        digest: &Digest,
    ) -> Result<(BlobInfo, Bytes), ImageError> {
        ensure!(
            Arc::ptr_eq(&self.cas, &source.cas),
            InvalidSnafu {
                reason: "source and destination catalogs must share a CAS handle",
            }
        );
        let info = source.info(digest)?.context(NotFoundSnafu {
            digest: digest.clone(),
        })?;
        let bytes = source.read(&info)?;
        self.insert(info.clone())?;
        Ok((info, bytes))
    }

    fn insert(&mut self, info: BlobInfo) -> Result<BlobInfo, ImageError> {
        let BlobInfo {
            ref digest,
            cid,
            size,
            ref media_type,
            ..
        } = info;
        if let Some(existing) = self.info(digest)? {
            return Ok(existing);
        }
        let raw: Cid<Bdasl> = cid.into();
        let mut fields = vec![
            Value::Link(raw.with_codec(Codec::Raw)),
            Value::Integer(size.try_into().map_err(|_| RecordSnafu.build())?),
            Value::String(media_type.clone()),
        ];
        if let Evidence::Imported { from } = &info.evidence {
            fields.push(Value::String(from.clone()));
        }
        let mut edits = vec![covalence_cas_prolly::Edit::Insert(
            key(DIGEST, digest.as_str().as_bytes()),
            Value::List(fields),
        )];
        // The reverse entry keeps the first digest the bytes were stored
        // under, whatever digests of other algorithms follow.
        if self.digest_of(&cid)?.is_none() {
            edits.push(covalence_cas_prolly::Edit::Insert(
                key(CID, &cid.to_bytes()),
                Value::String(digest.to_string()),
            ));
        }
        // The map takes edits in key order.
        edits.sort_by(|a, b| a.key().cmp(b.key()));
        self.map = self.map.apply(edits)?;
        Ok(info)
    }

    /// The entry for `digest`, without reading the blob.
    pub fn info(&self, digest: &Digest) -> Result<Option<BlobInfo>, ImageError> {
        let Some(value) = self.map.get(&key(DIGEST, digest.as_str().as_bytes()))? else {
            return Ok(None);
        };
        let Value::List(fields) = value else {
            return RecordSnafu.fail();
        };
        let [
            Value::Link(cid),
            Value::Integer(size),
            Value::String(media_type),
            evidence @ ..,
        ] = fields.as_slice()
        else {
            return RecordSnafu.fail();
        };
        Ok(Some(BlobInfo {
            digest: digest.clone(),
            cid: cid.raw_blake3().context(RecordSnafu)?,
            size: (*size).try_into().map_err(|_| RecordSnafu.build())?,
            media_type: media_type.clone(),
            evidence: match evidence {
                [] => Evidence::SelfHashed,
                [Value::String(from)] => Evidence::Imported { from: from.clone() },
                _ => return RecordSnafu.fail(),
            },
        }))
    }

    /// The exact bytes stored for `digest`, or `None` if it was never stored.
    ///
    /// Errors: [`ImageError::MissingBlock`] if the CAS lost the bytes,
    /// [`ImageError::Cid`] if it returns bytes with another BLAKE3 hash,
    /// [`ImageError::Spec`] if they lack the digest, and
    /// [`ImageError::Size`] if their length differs from the entry's.
    pub fn get(&self, digest: &Digest) -> Result<Option<Bytes>, ImageError> {
        let Some(info) = self.info(digest)? else {
            return Ok(None);
        };
        self.read(&info).map(Some)
    }

    fn read(&self, info: &BlobInfo) -> Result<Bytes, ImageError> {
        let raw: Cid<Bdasl> = info.cid.into();
        let bytes = self
            .cas
            .get(&info.cid.into())?
            .context(MissingBlockSnafu { cid: raw })?;
        info.cid.check(&bytes)?;
        info.digest.verify(&bytes)?;
        ensure!(
            bytes.len() as u64 == info.size,
            SizeSnafu {
                digest: info.digest.clone(),
                expected: info.size,
                actual: bytes.len() as u64,
            }
        );
        Ok(bytes)
    }

    /// The digest the blob with `cid` was first stored under, if any.
    ///
    /// Storing the same bytes later under a digest of another algorithm, such
    /// as SHA-512 after SHA-256, adds a forward entry and leaves this one.
    pub fn digest_of(&self, cid: &Blake3) -> Result<Option<Digest>, ImageError> {
        match self.map.get(&key(CID, &cid.to_bytes()))? {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.parse()?)),
            Some(_) => RecordSnafu.fail(),
        }
    }

    /// Point `tag` of `repository` at the stored manifest or index `digest`,
    /// replacing an earlier target.
    ///
    /// Errors: [`ImageError::NotFound`] if the digest is not stored and
    /// [`ImageError::Unsupported`] if it is not a manifest or index.
    pub fn tag(&mut self, repository: &Name, tag: &Tag, digest: &Digest) -> Result<(), ImageError> {
        let info = self.info(digest)?.context(NotFoundSnafu {
            digest: digest.clone(),
        })?;
        ensure!(
            media_type::MANIFESTS.contains(&info.media_type.as_str()),
            UnsupportedSnafu {
                reason: "tags name manifests or indexes"
            }
        );
        self.map = self
            .map
            .insert(tag_key(repository, tag), Value::String(digest.to_string()))?;
        Ok(())
    }

    /// The entry and checked bytes `reference` names in `repository`: a tag
    /// set by [`Rosetta::tag`], or a stored digest. `None` if neither.
    /// Read errors are those of [`Rosetta::get`].
    pub fn resolve(
        &self,
        repository: &Name,
        reference: &Reference,
    ) -> Result<Option<(BlobInfo, Bytes)>, ImageError> {
        let digest = match reference {
            Reference::Digest(digest) => digest.clone(),
            Reference::Tag(tag) => match self.map.get(&tag_key(repository, tag))? {
                None => return Ok(None),
                Some(Value::String(text)) => text.parse()?,
                Some(_) => return RecordSnafu.fail(),
            },
        };
        let Some(info) = self.info(&digest)? else {
            return Ok(None);
        };
        let bytes = self.read(&info)?;
        Ok(Some((info, bytes)))
    }

    /// The stored manifest or index `digest`, parsed according to its media
    /// type, with its entry. `None` if it is not stored.
    ///
    /// Errors: those of [`Rosetta::get`]; [`ImageError::Unsupported`] if the
    /// media type is not a manifest or index; [`ImageError::Spec`] if the
    /// JSON does not parse; [`ImageError::Invalid`] if the document's own
    /// media type differs from the entry's.
    pub fn document(&self, digest: &Digest) -> Result<Option<(BlobInfo, Document)>, ImageError> {
        let Some(info) = self.info(digest)? else {
            return Ok(None);
        };
        let bytes = self.read(&info)?;
        let descriptor = covalence_oci_spec::Descriptor {
            media_type: info.media_type.clone(),
            digest: info.digest.clone(),
            size: info.size,
            urls: Vec::new(),
            annotations: Default::default(),
            platform: None,
            extra: Default::default(),
        };
        let document = if media_type::is_index(&info.media_type) {
            let index = Index::from_json(&bytes)?;
            check_document_media(&descriptor, index.media_type.as_deref())?;
            Document::Index(index)
        } else if media_type::is_image_manifest(&info.media_type) {
            let manifest = Manifest::from_json(&bytes)?;
            check_document_media(&descriptor, manifest.media_type.as_deref())?;
            Document::Manifest(Box::new(manifest))
        } else {
            return UnsupportedSnafu {
                reason: "not a manifest or index",
            }
            .fail();
        };
        Ok(Some((info, document)))
    }
}

fn key(prefix: u8, rest: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(rest.len() + 1);
    key.push(prefix);
    key.extend_from_slice(rest);
    key.into()
}

/// `t<repository>:<tag>`: neither part holds a `:`.
fn tag_key(repository: &Name, tag: &Tag) -> Bytes {
    key(TAG, format!("{repository}:{tag}").as_bytes())
}
