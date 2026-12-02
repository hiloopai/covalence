use std::sync::Arc;

use covalence_cas_fs::{Directory, Trees};
use covalence_cas_trait::{Cas, GetExt};
use covalence_cas_xorb::{XorbPackOptions, XorbStore, put_large_blob_bytes};
use covalence_lib_cid::{Bdasl, Cid, Format};
use sha2::{Digest, Sha256};

use crate::{Artifact, ArtifactEncoding, BodyEncoding, Error, Operation, invalid};

/// The maximum byte count for an artifact stored as one raw block.
pub const RAW_ARTIFACT_LIMIT: usize = 2 * 1024 * 1024;

const MAX_VERIFIED_XORB_BYTES: u64 = 1024 * 1024 * 1024;

/// The largest body that can also be included in its entity record.
pub const INLINE_BODY_LIMIT: usize = 16 * 1024;

/// The CAS location and measured digests of stored artifact content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredArtifact {
    /// The storage layout.
    pub encoding: ArtifactEncoding,
    /// The raw block, Xorb manifest, or directory CID.
    pub content: Cid<Bdasl>,
    /// The byte count of the blob or canonical root directory record.
    pub size: u64,
    /// The BLAKE3 digest of the measured bytes.
    pub blake3: [u8; 32],
    /// The SHA-256 digest of the measured bytes.
    pub sha256: [u8; 32],
}

impl StoredArtifact {
    fn measure(encoding: ArtifactEncoding, content: Cid<Bdasl>, bytes: &[u8]) -> Self {
        Self {
            encoding,
            content,
            size: bytes.len() as u64,
            blake3: *blake3::hash(bytes).as_bytes(),
            sha256: Sha256::digest(bytes).into(),
        }
    }
}

pub(crate) fn raw(cas: &dyn Cas, bytes: Cid<Bdasl>) -> Result<covalence_lib_data::Bytes, Error> {
    Ok(cas
        .get_fact(&bytes.into())
        .context("read content")?
        .ok_or_else(|| invalid("missing content"))?
        .bytes()
        .clone())
}

/// Store a blob using a raw block or a chunked Xorb manifest according to its size.
pub fn ingest_blob(cas: &dyn Cas, bytes: &[u8]) -> Result<StoredArtifact, Error> {
    let (encoding, content) = if bytes.len() <= RAW_ARTIFACT_LIMIT {
        (ArtifactEncoding::Raw, put_raw(cas, bytes)?)
    } else {
        let (_, cid) = put_large_blob_bytes(cas, bytes, &XorbPackOptions::default())
            .context("pack artifact")?;
        (
            ArtifactEncoding::Xorb,
            Cid::try_from(cid).context("type Xorb manifest CID")?,
        )
    };
    Ok(StoredArtifact::measure(encoding, content, bytes))
}

/// Store text as raw content and return its link and optional inline copy.
pub fn ingest_body(cas: &dyn Cas, text: &str) -> Result<(Cid<Bdasl>, Option<String>), Error> {
    Ok((
        put_raw(cas, text.as_bytes())?,
        (text.len() <= INLINE_BODY_LIMIT).then(|| text.to_owned()),
    ))
}

pub(crate) fn put_raw(cas: &dyn Cas, bytes: &[u8]) -> Result<Cid<Bdasl>, Error> {
    let digest = blake3::hash(bytes);
    let cid = cas.put(bytes.to_vec().into()).context("store raw block")?;
    let typed =
        Cid::new(covalence_lib_cid::Format::BLAKE3, digest.as_bytes()).context("type raw CID")?;
    if !cid.same_multihash(&typed) {
        return Err(invalid("store returned a different digest"));
    }
    Cid::try_from(typed).context("type BDASL CID")
}

/// Store a directory whose children are already in CAS.
///
/// Size and digests cover its canonical root record, which links its descendants.
pub fn ingest_directory(cas: Arc<dyn Cas>, directory: &Directory) -> Result<StoredArtifact, Error> {
    let content = Trees::new(cas.clone())
        .store(directory)
        .context("store directory")?;
    let bytes = raw(&*cas, content)?;
    walk_tree(cas, content, |_, _| Ok(()))?;
    Ok(StoredArtifact::measure(
        ArtifactEncoding::FsDir,
        content,
        &bytes,
    ))
}

fn walk_tree(
    cas: Arc<dyn Cas>,
    content: Cid<Bdasl>,
    mut leaf: impl FnMut(Cid<Bdasl>, &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let trees = Trees::new(cas.clone());
    let mut dirs = vec![content];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(cid) = dirs.pop() {
        if !seen.insert(cid) {
            continue;
        }
        let dir = trees
            .load(cid)
            .context("read directory")?
            .ok_or_else(|| invalid("missing directory"))?;
        for child in dir.children() {
            match child.kind {
                covalence_cas_fs::EntryKind::Directory => dirs.push(child.cid),
                covalence_cas_fs::EntryKind::Leaf => leaf(child.cid, &raw(&*cas, child.cid)?)?,
            }
        }
    }
    Ok(())
}

/// Check an artifact's layout, size, and both digests against stored content.
///
/// A Xorb artifact may contain at most 1 GiB of decoded data.
pub fn verify_artifact(cas: Arc<dyn Cas>, artifact: &Artifact) -> Result<(), Error> {
    let mut remaining = MAX_VERIFIED_XORB_BYTES;
    verify_artifact_with_budget(cas, artifact, &mut remaining)
}

pub(crate) fn verify_artifact_with_budget(
    cas: Arc<dyn Cas>,
    artifact: &Artifact,
    remaining_xorb_bytes: &mut u64,
) -> Result<(), Error> {
    let format = artifact.content.format();
    if !match artifact.encoding {
        ArtifactEncoding::Raw => matches!(format, Format::BLAKE3 | Format::SHA2_256),
        ArtifactEncoding::Xorb | ArtifactEncoding::FsDir => format == Format::DRISL_BLAKE3,
    } {
        return Err(invalid("artifact codec"));
    }
    let (size, blake3, sha256) = match artifact.encoding {
        ArtifactEncoding::Raw | ArtifactEncoding::FsDir => {
            if artifact.encoding == ArtifactEncoding::FsDir {
                walk_tree(cas.clone(), artifact.content, |_, _| Ok(()))?;
            }
            let bytes = raw(&*cas, artifact.content)?;
            let stored = StoredArtifact::measure(artifact.encoding, artifact.content, &bytes);
            (stored.size, stored.blake3, stored.sha256)
        }
        ArtifactEncoding::Xorb => {
            let store =
                XorbStore::open(&*cas, &artifact.content.into()).context("open Xorb artifact")?;
            let decoded_bytes = store.manifest().total_bytes();
            if decoded_bytes > MAX_VERIFIED_XORB_BYTES || decoded_bytes > *remaining_xorb_bytes {
                return Err(invalid("Xorb decoded byte verification limit exceeded"));
            }
            if decoded_bytes != artifact.size {
                return Err(invalid("artifact size, layout or digest mismatch"));
            }
            *remaining_xorb_bytes -= decoded_bytes;
            let mut writer = Digests::default();
            store.write_to(&mut writer).context("read Xorb artifact")?;
            (
                writer.size,
                *writer.blake3.finalize().as_bytes(),
                writer.sha256.finalize().into(),
            )
        }
    };
    if (size, blake3, sha256) != (artifact.size, artifact.blake3, artifact.sha256)
        || artifact.encoding == ArtifactEncoding::Raw && size > RAW_ARTIFACT_LIMIT as u64
        || artifact.encoding == ArtifactEncoding::Xorb && size <= RAW_ARTIFACT_LIMIT as u64
    {
        return Err(invalid("artifact size, layout or digest mismatch"));
    }
    Ok(())
}

#[derive(Default)]
struct Digests {
    size: u64,
    blake3: blake3::Hasher,
    sha256: Sha256,
}

impl std::io::Write for Digests {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.size += buf.len() as u64;
        self.blake3.update(buf);
        self.sha256.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn body_text(
    cas: Arc<dyn Cas>,
    cid: Cid<Bdasl>,
    encoding: BodyEncoding,
    inline: Option<&str>,
) -> Result<String, Error> {
    match encoding {
        BodyEncoding::Raw => {
            let bytes = raw(&*cas, cid)?;
            let text = std::str::from_utf8(&bytes).context("read UTF-8 body")?;
            if inline.is_some_and(|s| s != text) {
                return Err(invalid("inline text differs from stored body"));
            }
            Ok(text.into())
        }
        BodyEncoding::FsDir => {
            let mut text = String::new();
            walk_tree(cas, cid, |cid, bytes| {
                if cid.format().codec == covalence_lib_cid::Multicodec::RAW
                    && let Ok(part) = std::str::from_utf8(bytes)
                {
                    text.push_str(part);
                    text.push('\n');
                }
                Ok(())
            })?;
            Ok(text)
        }
    }
}

pub(crate) fn inline_body(encoding: BodyEncoding, text: &str) -> Option<String> {
    (encoding == BodyEncoding::Raw && text.len() <= INLINE_BODY_LIMIT).then(|| text.to_owned())
}
