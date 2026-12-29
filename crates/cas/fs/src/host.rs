//! Transfer directories of regular files between a Unix filesystem and a block store.

use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map},
    ffi::OsStr,
    fs::{File, Metadata, Permissions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Component, Path},
};

use covalence_cas_trait::{Get, GetExt, Put};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Fact, Format};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::ensure;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};

use crate::{
    Directory, DirectoryCidSnafu, Entry, EntryKind, Error, LeafMode, LimitSnafu, MalformedSnafu,
    MissingAfterWriteSnafu, RekeyedSnafu,
};

const MAX_DEPTH: usize = 64;
const MAX_NAME: usize = 255;

// Bound pending file data to 2 MiB. Larger files keep the prehashed put_fact path.
const BATCH_FILES: usize = 32;
const BATCH_FILE_BYTES: usize = 64 << 10;

/// Inclusive bounds on the expanded snapshot, counting repeated content per path.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum number of regular files.
    pub max_files: usize,
    /// Maximum number of files and directories below the root.
    pub max_entries: usize,
    /// Maximum length of one regular file in bytes.
    pub max_file_bytes: u64,
    /// Maximum sum of file lengths in bytes.
    pub max_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_files: 10_000,
            max_entries: 20_000,
            max_file_bytes: 32 << 20,
            max_bytes: 256 << 20,
        }
    }
}

impl Limits {
    fn entries(&mut self, count: usize, depth: usize) -> Result<(), Error> {
        ensure!(
            count == 0 || depth <= MAX_DEPTH,
            LimitSnafu {
                limit: "maximum depth"
            }
        );
        ensure!(
            count <= self.max_entries,
            LimitSnafu {
                limit: "max_entries"
            }
        );
        self.max_entries -= count;
        Ok(())
    }

    fn file(&mut self) -> Result<(), Error> {
        ensure!(self.max_files > 0, LimitSnafu { limit: "max_files" });
        self.max_files -= 1;
        Ok(())
    }

    fn bytes(&mut self, len: u64) -> Result<(), Error> {
        ensure!(
            len <= self.max_file_bytes,
            LimitSnafu {
                limit: "max_file_bytes"
            }
        );
        ensure!(len <= self.max_bytes, LimitSnafu { limit: "max_bytes" });
        self.max_bytes -= len;
        Ok(())
    }
}

impl From<rustix::io::Errno> for Error {
    fn from(errno: rustix::io::Errno) -> Self {
        Self::Io {
            source: errno.into(),
        }
    }
}

fn invalid(path: &Path, message: &'static str) -> Error {
    Error::InvalidInput {
        message,
        path: path.into(),
    }
}

fn valid_name(name: &[u8]) -> bool {
    name.len() <= MAX_NAME
        && !matches!(name, b"" | b"." | b"..")
        && !name.iter().any(|b| matches!(b, 0 | b'/' | b'\\' | b':'))
}

fn read_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY
}

// O_NOFOLLOW covers only the last component of an open. Walk even the
// caller-supplied path one component at a time, including with a trailing '/'.
fn open_dir(path: &Path) -> Result<File, Error> {
    let flags = read_flags() | OFlags::DIRECTORY;
    let start = if path.is_absolute() { "/" } else { "." };
    let mut dir = fs::open(start, flags, Mode::empty())?;
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => dir = fs::openat(&dir, name, flags, Mode::empty())?,
            _ => return Err(invalid(path, "invalid host path")),
        }
    }
    Ok(dir.into())
}

/// Store a stable directory as raw files and return its DRISL BLAKE3 root CID.
///
/// Exclusions are exact slash-separated paths relative to the root. Excluding
/// a directory skips its subtree. Only regular, singly linked files and
/// directories are accepted. Keep the source unchanged throughout the scan.
///
/// Small files may be written together with [`Put::put_many`].
/// Checks every write receipt and reads back all distinct blocks after the
/// last write. Failure can leave blocks in the store.
pub fn import_snapshot(
    cas: &(impl Get + Put + ?Sized),
    source: &Path,
    exclude: &[&str],
    limits: Limits,
) -> Result<Cid<Bdasl>, Error> {
    if source.as_os_str().is_empty() {
        return Err(invalid(source, "empty source path"));
    }
    for path in exclude {
        if !path.split('/').all(|part| valid_name(part.as_bytes())) {
            return Err(invalid(
                Path::new(path),
                "expected a relative exclusion path",
            ));
        }
    }
    let mut scan = Scan {
        cas,
        exclude: exclude.iter().map(|s| s.as_bytes()).collect(),
        remaining: limits,
        seen: BTreeSet::new(),
        pending: Vec::new(),
    };
    let root = scan.directory(&open_dir(source)?, Path::new(""), 0)?;
    for cid in scan.seen {
        ensure!(
            cas.get_fact(&cid.into())?.is_some(),
            MissingAfterWriteSnafu { cid }
        );
    }
    Ok(root)
}

struct Scan<'a, C: ?Sized> {
    cas: &'a C,
    exclude: HashSet<&'a [u8]>,
    remaining: Limits,
    seen: BTreeSet<Cid<Bdasl>>,
    pending: Vec<Fact<Cid<Bdasl>>>,
}

impl<C: Put + ?Sized> Scan<'_, C> {
    fn store(&mut self, fact: Fact<Cid<Bdasl>>) -> Result<Cid<Bdasl>, Error> {
        let cid = *fact.claim();
        let raw = cid.with_codec(Codec::Raw);
        if !self.seen.insert(raw) {
            return Ok(cid);
        }
        if cid.codec() == Codec::Raw.code() && fact.bytes().len() <= BATCH_FILE_BYTES {
            self.pending.push(fact);
            if self.pending.len() == BATCH_FILES {
                self.flush()?;
            }
        } else {
            self.flush()?;
            self.put_one(fact.with_codec(Codec::Raw.code())?)?;
        }
        Ok(cid)
    }

    fn put_one(&self, fact: Fact<Cid<Bdasl>>) -> Result<(), Error> {
        let cid = *fact.claim();
        let key = self.cas.put_fact(fact.widen())?;
        ensure!(key == cid.into(), RekeyedSnafu { cid, key });
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        if self.pending.len() < 2 {
            if let Some(fact) = self.pending.pop() {
                self.put_one(fact)?;
            }
            return Ok(());
        }
        let blocks = self.pending.iter().map(|f| f.bytes().clone()).collect();
        let keys = self.cas.put_many(blocks)?;
        if keys.len() != self.pending.len() {
            return Err(covalence_cas_trait::Error::Mismatch.into());
        }
        for (fact, key) in self.pending.drain(..).zip(keys) {
            let cid = *fact.claim();
            ensure!(key == cid.into(), RekeyedSnafu { cid, key });
        }
        Ok(())
    }

    fn directory(&mut self, dir: &File, path: &Path, depth: usize) -> Result<Cid<Bdasl>, Error> {
        let before = dir.metadata()?;
        let mut names = Vec::new();
        for item in Dir::read_from(dir)? {
            let item = item?;
            let name = item.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let relative = path.join(OsStr::from_bytes(name));
            if !valid_name(name) {
                return Err(invalid(&relative, "invalid snapshot name"));
            }
            if self.exclude.contains(relative.as_os_str().as_bytes()) {
                continue;
            }
            self.remaining.entries(1, depth + 1)?;
            names.push(Bytes::copy_from_slice(name));
        }
        names.sort_unstable();
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            let component = OsStr::from_bytes(&name);
            let relative = path.join(component);
            let stat = fs::statat(dir, component, AtFlags::SYMLINK_NOFOLLOW)?;
            let (kind, flags) = match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => (EntryKind::Directory, read_flags() | OFlags::DIRECTORY),
                FileType::RegularFile if stat.st_nlink == 1 => (EntryKind::Leaf, read_flags()),
                _ => return Err(invalid(&relative, "link or special file in source")),
            };
            let file = File::from(fs::openat(dir, component, flags, Mode::empty())?);
            let opened = fs::fstat(&file)?;
            if (stat.st_dev, stat.st_ino) != (opened.st_dev, opened.st_ino) {
                return Err(invalid(&relative, "source changed during import"));
            }
            let cid = match kind {
                EntryKind::Directory => {
                    self.flush()?;
                    self.directory(&file, &relative, depth + 1)?
                }
                EntryKind::Leaf => self.file(&file, &relative)?,
            };
            entries.push(Entry { name, kind, cid });
        }
        // Finish and check every child write before checking and storing its parent.
        self.flush()?;
        check_unchanged(dir, &before, path)?;
        self.store(Directory::new(LeafMode::Bytes, entries)?.block()?)
    }

    fn file(&mut self, file: &File, path: &Path) -> Result<Cid<Bdasl>, Error> {
        let before = file.metadata()?;
        if !before.is_file() || before.nlink() != 1 {
            return Err(invalid(path, "expected a singly linked regular file"));
        }
        self.remaining.file()?;
        self.remaining.bytes(before.len())?;
        let reader = file.take(before.len().saturating_add(1));
        let fact = Fact::<Blake3>::read_from(reader, |_| {})?;
        if fact.bytes().len() as u64 != before.len() {
            return Err(invalid(path, "source length changed during import"));
        }
        check_unchanged(file, &before, path)?;
        self.store(fact.widen())
    }
}

fn check_unchanged(file: &File, before: &Metadata, path: &Path) -> Result<(), Error> {
    let after = file.metadata()?;
    if before.nlink() != after.nlink()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || before.modified()? != after.modified()?
    {
        return Err(invalid(path, "source changed during import"));
    }
    Ok(())
}

/// Verify a snapshot in memory and write it into a new Unix directory.
///
/// Supply a DRISL BLAKE3 root in the v1 directory format with raw BLAKE3
/// leaves. The parent must exist and remain under the caller's control.
/// Repeated file links share verified bytes during this export, but each
/// path counts against the limits and gets its own inode and mode 0644.
/// Directories get mode 0755.
///
/// Block and limit failures leave the destination untouched. A local I/O
/// failure after creation can leave a partial directory private to its owner.
pub fn export_snapshot(
    cas: &(impl Get + ?Sized),
    root: Cid<Bdasl>,
    destination: &Path,
    mut limits: Limits,
) -> Result<(), Error> {
    ensure!(
        root.format() == Format::DRISL_BLAKE3,
        DirectoryCidSnafu { cid: root }
    );
    let name = destination
        .file_name()
        .ok_or_else(|| invalid(destination, "expected a new directory name"))?;
    let parent = open_dir(destination.parent().expect("path with file name"))?;
    match fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Err(rustix::io::Errno::EXIST.into()),
        Err(rustix::io::Errno::NOENT) => {}
        Err(err) => return Err(err.into()),
    }
    let tree = Node::load(cas, root, &mut limits, 0, &mut HashMap::new())?;
    tree.write(&parent, name)
}

enum Node {
    File(Bytes),
    Directory(Vec<(Bytes, Node)>),
}

impl Node {
    fn load(
        cas: &(impl Get + ?Sized),
        cid: Cid<Bdasl>,
        remaining: &mut Limits,
        depth: usize,
        files: &mut HashMap<Cid<Bdasl>, Bytes>,
    ) -> Result<Self, Error> {
        let raw = cid.with_codec(Codec::Raw);
        ensure!(
            raw.format() == Format::BLAKE3,
            MalformedSnafu {
                message: "expected a BLAKE3 link"
            }
        );
        let fetch = || cas.get_fact(&raw.into())?.ok_or(Error::Missing { cid });
        if cid == raw {
            remaining.file()?;
            let bytes = match files.entry(cid) {
                hash_map::Entry::Occupied(entry) => entry.into_mut(),
                hash_map::Entry::Vacant(entry) => entry.insert(fetch()?.bytes().clone()),
            };
            remaining.bytes(bytes.len() as u64)?;
            return Ok(Self::File(bytes.clone()));
        }
        let fact = fetch()?;
        let bytes = fact.bytes();
        // Bound decoding before constructing DRISL values. The v1 tuple head,
        // tag, mode and list head take at most 31 bytes. Each child adds at
        // most 45 bytes of framing and CID in addition to its name.
        let max_len = remaining
            .max_entries
            .saturating_mul(MAX_NAME + 45)
            .saturating_add(31);
        ensure!(
            bytes.len() <= max_len,
            LimitSnafu {
                limit: "directory size for max_entries"
            }
        );
        let directory = Directory::decode(bytes)?;
        ensure!(
            directory.mode() == LeafMode::Bytes,
            MalformedSnafu {
                message: "expected raw leaves"
            }
        );
        remaining.entries(directory.children().len(), depth + 1)?;
        let mut children = Vec::with_capacity(directory.children().len());
        for entry in directory.children() {
            ensure!(
                valid_name(&entry.name),
                MalformedSnafu {
                    message: "invalid snapshot name"
                }
            );
            let child = Self::load(cas, entry.cid, remaining, depth + 1, files)?;
            children.push((entry.name.clone(), child));
        }
        Ok(Self::Directory(children))
    }

    fn write(self, parent: &File, name: &OsStr) -> Result<(), Error> {
        match self {
            Self::Directory(children) => {
                fs::mkdirat(parent, name, Mode::RWXU)?;
                let dir = File::from(fs::openat(
                    parent,
                    name,
                    read_flags() | OFlags::DIRECTORY,
                    Mode::empty(),
                )?);
                for (child, node) in children {
                    node.write(&dir, OsStr::from_bytes(&child))?;
                }
                dir.set_permissions(Permissions::from_mode(0o755))?;
            }
            Self::File(bytes) => {
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::CLOEXEC
                    | OFlags::NOFOLLOW;
                let mut file =
                    File::from(fs::openat(parent, name, flags, Mode::RUSR | Mode::WUSR)?);
                file.write_all(&bytes)?;
                file.set_permissions(Permissions::from_mode(0o644))?;
            }
        }
        Ok(())
    }
}
