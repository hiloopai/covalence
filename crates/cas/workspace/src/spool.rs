//! Append-only files holding the bytes written in each layer.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

/// The spool files of one workspace: `spool/<layer>`, one per layer.
///
/// Bytes are only appended. The journal records where each write's bytes
/// are; bytes past the last recorded write (from a write whose journal
/// record never committed) are never read.
pub(crate) struct Spool {
    dir: PathBuf,
    files: HashMap<u64, File>,
    /// The append offset of each open file.
    ends: HashMap<u64, u64>,
    /// Whether a file was created since the directory was last synced.
    dir_dirty: bool,
}

impl Spool {
    /// The spool in `dir`, created if missing.
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        crate::fsx::create_dir_durably(dir)?;
        Ok(Spool {
            dir: dir.to_owned(),
            files: HashMap::new(),
            ends: HashMap::new(),
            dir_dirty: false,
        })
    }

    fn path(&self, layer: u64) -> PathBuf {
        self.dir.join(layer.to_string())
    }

    /// The file of `layer`, opened (and created, if `create`) on first use.
    fn file(&mut self, layer: u64, create: bool) -> io::Result<Option<&File>> {
        if !self.files.contains_key(&layer) {
            let path = self.path(layer);
            let existed = path.exists();
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(create)
                .truncate(false)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound && !create => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            let end = file.metadata()?.len();
            self.files.insert(layer, file);
            self.ends.insert(layer, end);
            if create && !existed {
                self.dir_dirty = true;
            }
        }
        Ok(self.files.get(&layer))
    }

    /// Append `bytes` to the file of `layer` and return their offset.
    ///
    /// On failure, including a short write, nothing refers to the bytes and
    /// the next append writes after them.
    pub(crate) fn append(&mut self, layer: u64, bytes: &[u8]) -> io::Result<u64> {
        self.file(layer, true)?;
        let end = self.ends[&layer];
        let result = self.files[&layer].write_all_at(bytes, end);
        match result {
            Ok(()) => {
                self.ends.insert(layer, end + bytes.len() as u64);
                Ok(end)
            }
            Err(error) => {
                // Forget the handle: the next append reopens the file and
                // writes after whatever reached it.
                self.files.remove(&layer);
                self.ends.remove(&layer);
                Err(error)
            }
        }
    }

    /// Read exactly `buf.len()` bytes of `layer` from `offset`.
    pub(crate) fn read(&mut self, layer: u64, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        match self.file(layer, false)? {
            Some(file) => file.read_exact_at(buf, offset),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("spool file of layer {layer} is missing"),
            )),
        }
    }

    /// Sync the data of `layer`'s file, if it exists, then the directory if
    /// a file was created since it was last synced: what the journal is
    /// about to acknowledge must be reachable after a crash of the machine.
    pub(crate) fn sync(&mut self, layer: u64) -> io::Result<()> {
        if let Some(file) = self.file(layer, false)? {
            file.sync_data()?;
        }
        if self.dir_dirty {
            self.sync_dir()?;
            self.dir_dirty = false;
        }
        Ok(())
    }

    /// Whether the directory must be synced before the next acknowledgement.
    pub(crate) fn dir_dirty(&self) -> bool {
        self.dir_dirty
    }

    /// Delete `layer`'s file, if it exists.
    pub(crate) fn remove(&mut self, layer: u64) -> io::Result<()> {
        self.files.remove(&layer);
        self.ends.remove(&layer);
        match fs::remove_file(self.path(layer)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The layers that have a spool file.
    pub(crate) fn layers(&self) -> io::Result<Vec<u64>> {
        let mut layers = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            if let Some(layer) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            {
                layers.push(layer);
            }
        }
        layers.sort_unstable();
        Ok(layers)
    }

    /// Sync the spool directory, so created and removed files persist.
    pub(crate) fn sync_dir(&self) -> io::Result<()> {
        File::open(&self.dir)?.sync_all()
    }
}

/// A read-only view of a spool, for a snapshot build running beside the
/// writers.
pub(crate) struct SpoolReader {
    dir: PathBuf,
    files: HashMap<u64, File>,
}

impl SpoolReader {
    pub(crate) fn new(dir: &Path) -> Self {
        SpoolReader {
            dir: dir.to_owned(),
            files: HashMap::new(),
        }
    }

    /// Read exactly `buf.len()` bytes of `layer` from `offset`.
    pub(crate) fn read(&mut self, layer: u64, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if !self.files.contains_key(&layer) {
            let file = File::open(self.dir.join(layer.to_string()))?;
            self.files.insert(layer, file);
        }
        self.files[&layer].read_exact_at(buf, offset)
    }
}
