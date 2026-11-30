use std::{
    fs,
    io::{self, Read, Seek},
    path::Path,
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid};

use crate::Error;

/// Check for a nonempty canary as raw bytes, base64 or hex.
pub fn scan_secret_canary(canary: &[u8], haystack: &[u8]) -> bool {
    CanaryScanner::new(canary).is_some_and(|scanner| scanner.contains(haystack))
}

/// Search build outputs for a canary without including the canary in reports.
pub struct CanaryScanner {
    needles: Vec<Vec<u8>>,
    overlap: usize,
}

impl CanaryScanner {
    /// Prepare raw, padded and unpadded base64, and lower- and uppercase hex patterns.
    ///
    /// Returns `None` for an empty canary.
    pub fn new(canary: &[u8]) -> Option<Self> {
        if canary.is_empty() {
            return None;
        }
        let mut needles = vec![canary.to_vec()];
        needles.extend(
            [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
                .map(|encoding| encoding.encode(canary).into_bytes()),
        );
        let alphabet = [b"0123456789abcdef", b"0123456789ABCDEF"];
        for hex in alphabet {
            needles.push(
                canary
                    .iter()
                    .flat_map(|&byte| [hex[usize::from(byte >> 4)], hex[usize::from(byte & 15)]])
                    .collect(),
            );
        }
        needles.sort_unstable();
        needles.dedup();
        let overlap = needles.iter().map(Vec::len).max()? - 1;
        Some(Self { needles, overlap })
    }

    /// Check the supplied bytes for any spelling of the canary.
    pub fn contains(&self, bytes: &[u8]) -> bool {
        self.needles
            .iter()
            .any(|needle| bytes.windows(needle.len()).any(|window| window == needle))
    }

    /// Scan a stream, including matches split across reads.
    pub fn scan_reader(&self, mut reader: impl Read) -> io::Result<bool> {
        let mut window = vec![0; self.overlap + 64 * 1024];
        let mut retained = 0;
        loop {
            let size = match reader.read(&mut window[retained..]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if size == 0 {
                return Ok(false);
            }
            let end = retained + size;
            if self.contains(&window[..end]) {
                return Ok(true);
            }
            retained = self.overlap.min(end);
            window.copy_within(end - retained..end, 0);
        }
    }

    /// Scan raw bytes and, if gzip or Zstandard is detected, the decoded stream.
    pub fn scan_blob(&self, mut reader: impl Read + Seek) -> io::Result<bool> {
        let mut magic = [0; 4];
        let mut len = 0;
        while len < magic.len() {
            match reader.read(&mut magic[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        reader.rewind()?;
        if self.scan_reader(&mut reader)? {
            return Ok(true);
        }
        reader.rewind()?;
        match &magic[..len] {
            [0x1f, 0x8b, ..] => self.scan_reader(flate2::read::MultiGzDecoder::new(reader)),
            [0x28, 0xb5, 0x2f, 0xfd] | [0x50..=0x5f, 0x2a, 0x4d, 0x18] => {
                let mut decoder = zstd::stream::read::Decoder::new(reader)?;
                decoder.window_log_max(27)?;
                self.scan_reader(decoder)
            }
            _ => Ok(false),
        }
    }

    /// Scan a filesystem path, including names, ordinary files and symlink targets.
    ///
    /// A directory is scanned recursively. Symlinks are read as link text.
    /// Use this on quiescent output directories, OCI layouts or log trees.
    pub fn scan_path(&self, path: &Path) -> io::Result<bool> {
        if path
            .file_name()
            .is_some_and(|name| self.contains(name.as_encoded_bytes()))
        {
            return Ok(true);
        }
        let kind = fs::symlink_metadata(path)?.file_type();
        if kind.is_symlink() {
            return Ok(self.contains(fs::read_link(path)?.as_os_str().as_encoded_bytes()));
        }
        if kind.is_file() {
            return self.scan_blob(fs::File::open(path)?);
        }
        if !kind.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported canary scan input",
            ));
        }
        for item in fs::read_dir(path)? {
            if self.scan_path(&item?.path())? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Scan the checked CAS objects named by the supplied CIDs.
    ///
    /// A recipe record's original Dockerfile and serialized parameters are
    /// both in its object. Include all other CIDs to scan separately.
    pub fn scan_cas(
        &self,
        cas: &dyn Cas,
        cids: impl IntoIterator<Item = Cid<Bdasl>>,
    ) -> Result<bool, Error> {
        for cid in cids {
            let fact = cas.get_fact(&cid.into())?.ok_or(Error::Missing { cid })?;
            if self.scan_blob(io::Cursor::new(fact.bytes()))? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
