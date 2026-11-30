use covalence_cas_trait::Cas;
use covalence_git_object::{Kind, Object};
use covalence_lib_cid::{Blake3, Claim, Format, Sha256};
use covalence_lib_data::Bytes;

use crate::{Error, store_content};

/// The payload named by a canonical, extension-free Git LFS v1 pointer blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LfsPointer {
    /// The SHA-256 CID of the payload, not the Git ID of the pointer.
    pub oid: Sha256,
    /// The declared payload length in bytes.
    pub size: u64,
}

impl LfsPointer {
    /// Recognize a three-line pointer without fetching or replacing its payload.
    ///
    /// Other pointer versions, extensions and noncanonical encodings are
    /// left as opaque blobs by the importer.
    pub fn parse(object: &Object) -> Option<Self> {
        if object.kind != Kind::Blob || object.content.len() >= 1024 {
            return None;
        }
        let text = std::str::from_utf8(&object.content).ok()?;
        let rest = text.strip_prefix("version https://git-lfs.github.com/spec/v1\noid sha256:")?;
        let (digest, size) = rest.strip_suffix('\n')?.split_once("\nsize ")?;
        if digest.len() != 64
            || digest.bytes().any(|byte| byte.is_ascii_uppercase())
            || !size.bytes().all(|byte| byte.is_ascii_digit())
            || size.len() > 1 && size.starts_with('0')
        {
            return None;
        }
        let mut bytes = [0; 32];
        hex::decode_to_slice(digest, &mut bytes).ok()?;
        Some(Self {
            oid: Sha256::new(Format::SHA2_256, &bytes).ok()?,
            size: size.parse::<i64>().ok()?.try_into().ok()?,
        })
    }

    /// Check the raw length and SHA-256, then store the payload under raw BLAKE3.
    pub fn store_payload(&self, cas: &dyn Cas, payload: Bytes) -> Result<Blake3, Error> {
        if payload.len() as u64 != self.size || self.oid.check(&payload).is_err() {
            return Err(Error::Payload);
        }
        store_content(cas, payload)
    }
}
