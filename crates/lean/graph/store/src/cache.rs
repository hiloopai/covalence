//! The facts cache: per-module extraction results by facts key
//! ([`crate::keys`]).
//!
//! The cache depends only on what was read (the module's bytes, the reader
//! version and the source kind), never on the project, the commit or the
//! database, so one cache directory can be shared by every project and
//! commit: an `.olean` that is byte-identical between two commits is decoded
//! once. The default directory is per user (`$XDG_CACHE_HOME/lean-graph`).
//!
//! [`Blobs`] maps a facts key to a `postcard`-encoded [`olean::ModuleFacts`].
//! [`DirBlobs`] stores `dir/xy/<key>.facts`, where `xy` are the key's last
//! two characters. A covalence store fits the trait as a CAS for the blob
//! (`Put::put(bytes) → Cid`) plus a `kv` index from facts key to that CID.

use crate::{Error, Result, keys::Key};
use std::path::{Path, PathBuf};

/// A blob store keyed by facts key.
pub trait Blobs: Sync {
    #[doc = "Look up an entry by its dense index."]
    fn get(&self, key: &Key) -> Result<Option<Vec<u8>>>;
    #[doc = "Store encoded facts under the supplied derivation key."]
    fn put(&self, key: &Key, bytes: &[u8]) -> Result<()>;
}

/// Blobs in a directory, two-level fan-out, written atomically.
pub struct DirBlobs {
    #[doc = "The dir recorded for this value."]
    pub dir: PathBuf,
}

impl DirBlobs {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new(dir: &Path) -> Result<DirBlobs> {
        std::fs::create_dir_all(dir).map_err(|e| Error::Io {
            path: dir.to_path_buf(),
            source: e,
        })?;
        Ok(DirBlobs {
            dir: dir.to_path_buf(),
        })
    }

    fn path(&self, key: &Key) -> PathBuf {
        let key = key.to_string();
        self.dir
            .join(&key[key.len() - 2..])
            .join(format!("{key}.facts"))
    }
}

impl Blobs for DirBlobs {
    fn get(&self, key: &Key) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(key)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io {
                path: self.path(key),
                source: e,
            }),
        }
    }

    fn put(&self, key: &Key, bytes: &[u8]) -> Result<()> {
        let p = self.path(key);
        let io = |e| Error::Io {
            path: p.clone(),
            source: e,
        };
        std::fs::create_dir_all(p.parent().unwrap()).map_err(io)?;
        let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, bytes).map_err(io)?;
        std::fs::rename(&tmp, &p).map_err(io)
    }
}

/// The default cache directory: `$LEAN_GRAPH_CACHE`, else
/// `$XDG_CACHE_HOME/lean-graph`, else `~/.cache/lean-graph`.
pub fn default_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LEAN_GRAPH_CACHE") {
        return d.into();
    }
    if let Some(d) = std::env::var_os("XDG_CACHE_HOME") {
        return Path::new(&d).join("lean-graph");
    }
    match std::env::var_os("HOME") {
        Some(h) => Path::new(&h).join(".cache/lean-graph"),
        None => PathBuf::from(".lean-graph/cache"),
    }
}

#[doc = "Encode module facts using the versioned cache representation."]
pub fn encode(f: &olean::ModuleFacts) -> Vec<u8> {
    postcard::to_stdvec(f).expect("facts serialise")
}

#[doc = "Decode cached module facts, rejecting incompatible or malformed entries."]
pub fn decode(key: &Key, b: &[u8]) -> Result<olean::ModuleFacts> {
    postcard::from_bytes(b).map_err(|e| Error::Cache {
        key: key.to_string(),
        why: e.to_string(),
    })
}

/// A facts cache backed by a CAS and an explicit derivation-key index.
///
/// The index maps an extraction key to the CID of its encoded facts. A facts
/// key describes inputs; it is not the hash of the resulting facts bytes.
pub struct CasBlobs {
    /// The content-addressed store holding encoded facts.
    pub cas: std::sync::Arc<dyn covalence_cas_trait::Cas>,
    /// The mutable index from extraction keys to fact CIDs.
    pub index: std::sync::Arc<dyn covalence_kv_trait::Kv>,
}
impl Blobs for CasBlobs {
    fn get(&self, key: &Key) -> Result<Option<Vec<u8>>> {
        use covalence_cas_trait::GetExt;
        let Some(cid) = self
            .index
            .get(&key.to_bytes())
            .map_err(|e| Error::other(e.to_string()))?
        else {
            return Ok(None);
        };
        let cid =
            covalence_lib_cid::Cid::from_bytes(&cid).map_err(|e| Error::other(e.to_string()))?;
        let fact = self
            .cas
            .get_fact(&cid)
            .map_err(|e| Error::other(e.to_string()))?;
        Ok(fact.map(|f| f.bytes().to_vec()))
    }
    fn put(&self, key: &Key, bytes: &[u8]) -> Result<()> {
        let cid = self
            .cas
            .put(bytes.to_vec().into())
            .map_err(|e| Error::other(e.to_string()))?;
        self.index
            .put(&key.to_bytes(), cid.to_bytes().into())
            .map_err(|e| Error::other(e.to_string()))
    }
}
