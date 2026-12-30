//! The host-wide layer in front of the pool, inside Lake's own cache.
//!
//! Lake keeps artifacts and input-to-output mappings in its cache directory,
//! which every worktree and checkout on a host shares. Beside them this keeps
//! the map nodes it has read or built, and, per scope and package, the root
//! whose mappings a restore last installed and the root whose artifacts it
//! last installed too. A restore then transfers only the difference.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_serde::{Deserialize, Serialize};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat, open, openat, statat};
use sha2::{Digest, Sha256};

use crate::{
    error::{Error, IoResult, Result, invalid},
    mapping,
    project::Project,
    storage,
};

/// What a restore installed from a root.
#[derive(Clone, Copy)]
pub(crate) enum Installed {
    /// Its mappings; Lake fetches artifacts when a build needs them.
    Mappings,
    /// Its mappings and every artifact they name.
    Artifacts,
}

impl Installed {
    fn directory(self) -> &'static str {
        match self {
            Self::Mappings => "mapped",
            Self::Artifacts => "installed",
        }
    }
}

pub(crate) struct Local {
    directory: PathBuf,
    nodes: Arc<dyn Cas>,
}

/// Lake's seven-file module descriptor, in sorted JSON key order.
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Module<'a> {
    c: &'a str,
    i: &'a str,
    m: bool,
    #[serde(borrow)]
    o: [&'a str; 3],
    r: &'a str,
    rs: &'a str,
}

impl<'a> Module<'a> {
    pub(crate) fn names(&self) -> Option<mapping::Names<'a>> {
        let mut names = mapping::Names::default();
        let [olean, server, private] = self.o;
        let files = [self.c, self.i, olean, server, private, self.r, self.rs];
        for (index, file) in files.iter().enumerate() {
            names.file(file).ok()?;
            // Value's traversal order can depend on preserve_order.
            // Leave the first-alias decision to that reader on any tie.
            if files[..index].iter().any(|prev| prev[..16] == file[..16]) {
                return None;
            }
        }
        Some(names)
    }
}

/// Read common Lake output records without building a JSON tree.
///
/// On `None`, use the general decoder for other shapes and diagnostics.
// Accept only known fields: skipping arbitrary metadata could bypass
// Value's UTF-8 and nesting checks. All other shapes use the full reader.
pub(crate) fn borrowed_names(bytes: &[u8]) -> Option<mapping::Names<'_>> {
    #[derive(Deserialize)]
    #[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
    struct Record<'a, T> {
        data: T,
        #[serde(rename = "service")]
        _service: Option<&'a str>,
        #[serde(rename = "schemaVersion")]
        _schema: Option<&'a str>,
    }

    // Derived structs also accept positional arrays, unlike record.get.
    // A second brace is just a hint to try the module shape. Both readers
    // must consume the entire record and validate every artifact name.
    let rest = bytes.strip_prefix(b"{")?;
    let mut names = mapping::Names::default();
    if rest.contains(&b'{') {
        let module = serde_json::from_slice::<Record<Module>>(bytes).ok()?.data;
        return module.names();
    } else if rest.contains(&b'[') {
        return None;
    } else if rest.contains(&b'.') {
        let file = serde_json::from_slice::<Record<&str>>(bytes).ok()?.data;
        names.file(file).ok()?;
    } else {
        // A numeric hash needs an owned .art name but not a JSON tree.
        // Extensionless filenames still go through the full reader.
        let hash = serde_json::from_slice::<Record<serde_json::Number>>(bytes)
            .ok()?
            .data;
        names.number(&hash).ok()?;
    }
    Some(names)
}

// Keep one filename buffer per scan or worker batch.
fn output_name<'a>(input: &str, buffer: &'a mut String) -> &'a str {
    input.clone_into(buffer);
    buffer.push_str(".json");
    buffer
}

/// Reuse the path lookup, never a directory listing or a file result.
/// Check `current` before accepting a scan's results.
pub(crate) struct Directory {
    path: PathBuf,
    handle: Option<fs::File>,
}

impl Directory {
    /// Use full paths for small scans or a search-only directory.
    pub(crate) fn new(path: PathBuf, inputs: usize) -> Self {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        // For a handful of records the open and identity checks cost more
        // than walking the parent path. The count is only a hint.
        let handle = if inputs >= 32 {
            open(&path, flags, Mode::empty()).ok().map(Into::into)
        } else {
            None
        };
        Self { path, handle }
    }

    // Don't let a short relative lookup make an otherwise overlong full
    // path look usable to Lake. Leave long paths to the OS as before.
    fn relative(&self, name: &OsStr) -> Option<&fs::File> {
        const SHORT_PATH: usize = 1024;
        self.handle
            .as_ref()
            .filter(|_| self.path.as_os_str().len() + 1 + name.len() < SHORT_PATH)
    }

    /// Check a single validated file name, following symlinks as usual.
    pub(crate) fn is_file(&self, name: &str) -> bool {
        self.try_is_file(name).unwrap_or(false)
    }

    /// Like `is_file`, but preserve lookup errors for build diagnostics.
    pub(crate) fn try_is_file(&self, name: &str) -> io::Result<bool> {
        Ok(self.file_len(name)?.is_some())
    }

    // Use the full path for leaf symlinks, including on reads below.
    // Otherwise the parent and leaf get separate symlink limits.
    fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        let Some(dir) = self.relative(name) else {
            return Ok(None);
        };
        let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok((!FileType::from_raw_mode(stat.st_mode).is_symlink()).then_some(stat))
    }

    /// Length of a regular file, or `None` for another kind of entry.
    pub(crate) fn file_len(&self, name: &str) -> io::Result<Option<u64>> {
        if let Some(stat) = self.stat(name.as_ref())? {
            let kind = FileType::from_raw_mode(stat.st_mode);
            return Ok(kind.is_file().then_some(stat.st_size as u64));
        }
        let metadata = self.path.join(name).metadata()?;
        Ok(metadata.is_file().then_some(metadata.len()))
    }

    /// Modification time of a single file name, following symlinks.
    pub(crate) fn modified(&self, name: impl AsRef<OsStr>) -> io::Result<SystemTime> {
        let name = name.as_ref();
        if let Some(stat) = self.stat(name)?
            && let Ok(seconds) = u64::try_from(stat.st_mtime)
            && let Ok(nanos) = u32::try_from(stat.st_mtime_nsec)
            && nanos < 1_000_000_000
            && let Some(time) = SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
        {
            return Ok(time);
        }
        // Let std resolve links and handle pre-epoch or unusual timestamps.
        self.path.join(name).metadata()?.modified()
    }

    /// Read a validated file name through EOF, reusing storage on relative lookups.
    pub(crate) fn read(&self, name: impl AsRef<OsStr>, bytes: &mut Vec<u8>) -> io::Result<()> {
        let name = name.as_ref();
        if let Some(dir) = self.relative(name) {
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
            match openat(dir, name, flags, Mode::empty()) {
                Ok(fd) => {
                    bytes.clear();
                    // Avoid a size query for each small record. The limit
                    // exceeds any Vec length, so trailing bytes still count.
                    fs::File::from(fd).take(u64::MAX).read_to_end(bytes)?;
                    return Ok(());
                }
                Err(rustix::io::Errno::LOOP) => {}
                Err(error) => return Err(error.into()),
            }
        }
        *bytes = fs::read(self.path.join(name))?;
        Ok(())
    }

    fn has_artifacts(&self, bytes: &[u8]) -> Result<bool> {
        if let Some(names) = borrowed_names(bytes) {
            return Ok(names.into_files().all(|name| self.is_file(&name)));
        }
        let record: serde_json::Value = crate::error::json(bytes)?;
        Ok(mapping::names(&record["data"])?
            .iter()
            .all(|name| self.is_file(name)))
    }

    fn check_serial<'a>(
        &self,
        artifacts: &Self,
        inputs: impl Iterator<Item = &'a str>,
    ) -> Result<bool> {
        let mut bytes = Vec::new();
        let mut buffer = String::new();
        for input in inputs {
            let name = output_name(input, &mut buffer);
            match self.read(name, &mut bytes) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(source) => {
                    return Err(Error::Io {
                        operation: format!("read {}", self.path.join(name).display()),
                        source,
                    });
                }
            }
            if !artifacts.has_artifacts(&bytes)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // Never follow an output link or wait on a pipe ahead of an earlier miss.
    // Leave unusual files, long paths and read errors to the serial reader.
    fn read_ahead(&self, name: &OsStr, bytes: &mut Vec<u8>) -> Option<()> {
        const LIMIT: u64 = 64 * 1024;
        let dir = self.relative(name)?;
        let stat = self.stat(name).ok()??;
        if !FileType::from_raw_mode(stat.st_mode).is_file() || stat.st_size as u64 > LIMIT {
            return None;
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let fd = openat(dir, name, flags, Mode::empty()).ok()?;
        bytes.clear();
        let size = fs::File::from(fd).take(LIMIT + 1).read_to_end(bytes).ok()?;
        (size as u64 <= LIMIT).then_some(())
    }

    fn check_parallel<'a>(
        &self,
        artifacts: &Self,
        mut inputs: impl Iterator<Item = &'a str>,
        workers: usize,
    ) -> Result<bool> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        enum Batch {
            Checked(Result<bool>),
            SerialFrom(usize),
        }

        // A cleared cache should miss before we start any workers.
        if !self.check_serial(artifacts, inputs.by_ref().take(32))? {
            return Ok(false);
        }
        // Bound read-ahead and scratch space even for very large installs.
        let mut window = Vec::new();
        loop {
            window.clear();
            window.extend(inputs.by_ref().take(4096));
            if window.is_empty() {
                return Ok(true);
            }
            let batches: Vec<_> = window.chunks(64).collect();
            let stop = AtomicUsize::new(batches.len());
            let results = storage::parallel_with(workers, &batches, |i, batch| {
                if i > stop.load(Ordering::Relaxed) {
                    return Ok(Batch::SerialFrom(0));
                }
                let mut bytes = Vec::new();
                let mut buffer = String::new();
                for (j, input) in batch.iter().enumerate() {
                    let name = output_name(input, &mut buffer);
                    if self.read_ahead(name.as_ref(), &mut bytes).is_none() {
                        stop.fetch_min(i, Ordering::Relaxed);
                        return Ok(Batch::SerialFrom(j));
                    }
                    let result = artifacts.has_artifacts(&bytes);
                    if !matches!(result, Ok(true)) {
                        stop.fetch_min(i, Ordering::Relaxed);
                        return Ok(Batch::Checked(result));
                    }
                }
                Ok(Batch::Checked(Ok(true)))
            })?;
            // Resolve in input order: an earlier miss wins over a later
            // error and vice versa, even across serial fallbacks.
            for (batch, result) in batches.into_iter().zip(results) {
                let intact = match result {
                    Batch::Checked(result) => result?,
                    Batch::SerialFrom(j) => {
                        self.check_serial(artifacts, batch[j..].iter().copied())?
                    }
                };
                if !intact {
                    return Ok(false);
                }
            }
        }
    }

    /// Reject files found in a directory detached during the scan.
    pub(crate) fn current(&self) -> bool {
        let Some(dir) = &self.handle else {
            return true;
        };
        let Ok(before) = dir.metadata() else {
            return false;
        };
        self.path
            .metadata()
            .is_ok_and(|now| before.dev() == now.dev() && before.ino() == now.ino())
    }
}

impl Local {
    pub fn open(project: &Project) -> Result<Self> {
        Self::at(project.cache_dir()?)
    }

    /// The layer in the Lake cache `directory`.
    pub fn at(directory: PathBuf) -> Result<Self> {
        let state = directory.join("covalence");
        fs::create_dir_all(&state).operation("create local pool directory")?;
        let nodes = SqliteCas::open(state.join("nodes.db")).map_err(|source| Error::Cas {
            operation: "open local map nodes".into(),
            source,
        })?;
        Ok(Self {
            directory,
            nodes: Arc::new(nodes),
        })
    }

    /// Lake's cache directory.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn nodes(&self) -> Arc<dyn Cas> {
        self.nodes.clone()
    }

    fn installed_path(&self, level: Installed, scope: &str, package: &str) -> Result<PathBuf> {
        mapping::segment_path(scope)?;
        mapping::segment_path(package)?;
        Ok(self
            .directory
            .join("covalence")
            .join(level.directory())
            .join(scope)
            .join(package))
    }

    /// Where this host records that it installed `level` of an upstream
    /// snapshot, named by a digest of the request because its scope holds
    /// characters no path segment may.
    fn upstream_path(&self, level: Installed, request: &[&str]) -> PathBuf {
        let mut hash = Sha256::new();
        for part in request {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        self.directory
            .join("covalence")
            .join("upstream")
            .join(level.directory())
            .join(data_encoding::HEXLOWER.encode(&hash.finalize()))
    }

    /// Whether this host installed at least `level` of the upstream snapshot
    /// that `request` names. Installed artifacts include the mappings.
    pub fn upstream_installed(&self, level: Installed, request: &[&str]) -> bool {
        [level, Installed::Artifacts]
            .into_iter()
            .any(|level| self.upstream_path(level, request).exists())
    }

    /// Records that this host installed `level` of an upstream snapshot.
    pub fn set_upstream_installed(&self, level: Installed, request: &[&str]) -> Result<()> {
        let path = self.upstream_path(level, request);
        let parent = path
            .parent()
            .ok_or_else(|| invalid("upstream marker has no parent"))?;
        fs::create_dir_all(parent).operation("create upstream marker directory")?;
        crate::atomic::write(&path, request.join("\n") + "\n", "write upstream marker")
    }

    /// Whether what a record of `level` claims for `package` is still in
    /// Lake's cache: an output record for each of `inputs`, and with
    /// artifacts, every artifact those records name. A record outlives what
    /// it describes when someone empties Lake's cache by hand, and trusting
    /// it then restores nothing.
    pub fn intact<'a>(
        &self,
        level: Installed,
        package: &str,
        inputs: impl IntoIterator<Item = &'a str>,
    ) -> Result<bool> {
        let inputs = inputs.into_iter();
        let count = inputs.size_hint().0;
        let outputs = Directory::new(self.directory.join("outputs").join(package), count);
        if matches!(level, Installed::Mappings) {
            let mut buffer = String::new();
            for input in inputs {
                if !outputs.is_file(output_name(input, &mut buffer)) {
                    return Ok(false);
                }
            }
            return Ok(outputs.current());
        }
        let artifacts = Directory::new(self.directory.join("artifacts"), count);
        let workers = mapping::check_workers(&outputs.path, count);
        let intact = if workers > 1 && storage::on_tmpfs(&artifacts.path) {
            outputs.check_parallel(&artifacts, inputs, workers)?
        } else {
            outputs.check_serial(&artifacts, inputs)?
        };
        Ok(intact && outputs.current() && artifacts.current())
    }

    /// The root whose `level` was last installed for `package` in `scope`.
    pub fn installed(
        &self,
        level: Installed,
        scope: &str,
        package: &str,
    ) -> Result<Option<Cid<Bdasl>>> {
        let path = self.installed_path(level, scope, package)?;
        match fs::read_to_string(&path) {
            Ok(text) => text
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| invalid(format!("invalid installed root in {}", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(Error::Io {
                operation: format!("read {}", path.display()),
                source,
            }),
        }
    }

    pub fn set_installed(
        &self,
        level: Installed,
        scope: &str,
        package: &str,
        root: Cid<Bdasl>,
    ) -> Result<()> {
        let path = self.installed_path(level, scope, package)?;
        let parent = path
            .parent()
            .ok_or_else(|| invalid("installed root has no parent"))?;
        fs::create_dir_all(parent).operation("create installed root directory")?;
        let mut pending =
            tempfile::NamedTempFile::new_in(parent).operation("stage installed root")?;
        io::Write::write_all(&mut pending, format!("{root}\n").as_bytes())
            .operation("write installed root")?;
        pending
            .persist(&path)
            .map_err(|error| error.error)
            .operation("save installed root")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_install_record_holds_only_while_lakes_cache_has_what_it_names() {
        let cache = tempfile::tempdir().unwrap();
        let local = Local::at(cache.path().to_owned()).unwrap();
        let outputs = cache.path().join("outputs/demo");
        let artifacts = cache.path().join("artifacts");
        fs::create_dir_all(&outputs).unwrap();
        fs::create_dir_all(&artifacts).unwrap();
        let input = "0123456789abcdef";
        let check = |level| local.intact(level, "demo", [input]).unwrap();
        assert!(!check(Installed::Mappings));
        fs::write(
            outputs.join(format!("{input}.json")),
            r#"{"schemaVersion": "2026-02-25", "service": null, "data": {"o": ["1111111111111111.olean"], "i": "2222222222222222.ilean"}}"#,
        )
        .unwrap();
        assert!(check(Installed::Mappings));
        assert!(!check(Installed::Artifacts));
        fs::write(artifacts.join("1111111111111111.olean"), "o").unwrap();
        fs::write(artifacts.join("2222222222222222.ilean"), "i").unwrap();
        assert!(check(Installed::Artifacts));
        // Lake's artifacts emptied by hand: the record no longer holds.
        fs::remove_dir_all(&artifacts).unwrap();
        assert!(!check(Installed::Artifacts));
    }

    #[test]
    fn a_replaced_cache_directory_cannot_vouch_for_the_install() {
        for (level, replace) in [
            (Installed::Mappings, "outputs/demo"),
            (Installed::Artifacts, "outputs/demo"),
            (Installed::Artifacts, "artifacts"),
        ] {
            let cache = tempfile::tempdir().unwrap();
            let local = Local::at(cache.path().to_owned()).unwrap();
            let outputs = cache.path().join("outputs/demo");
            let artifacts = cache.path().join("artifacts");
            fs::create_dir_all(&outputs).unwrap();
            fs::create_dir_all(&artifacts).unwrap();
            let inputs = (0..64).map(|i| format!("{i:016x}")).collect::<Vec<_>>();
            for input in &inputs {
                fs::write(
                    outputs.join(format!("{input}.json")),
                    format!(r#"{{"data":"{input}.ir"}}"#),
                )
                .unwrap();
                fs::write(artifacts.join(format!("{input}.ir")), "ok").unwrap();
            }
            let names = || inputs.iter().map(String::as_str);
            assert!(local.intact(level, "demo", names()).unwrap());
            let inputs = names().inspect(|input| {
                if *input == "0000000000000020" {
                    let dir = cache.path().join(replace);
                    fs::rename(&dir, cache.path().join("old")).unwrap();
                    fs::create_dir(dir).unwrap();
                }
            });
            assert!(!local.intact(level, "demo", inputs).unwrap());
        }
    }

    #[test]
    fn eager_checks_read_each_record_through_eof_and_follow_file_links() {
        use std::os::unix::fs::symlink;

        let cache = tempfile::tempdir().unwrap();
        let local = Local::at(cache.path().to_owned()).unwrap();
        let outputs = cache.path().join("outputs/demo");
        let artifacts = cache.path().join("artifacts");
        fs::create_dir_all(&outputs).unwrap();
        fs::create_dir_all(&artifacts).unwrap();
        let inputs = ["0000000000000000", "1111111111111111"];
        let check = || {
            local.intact(
                Installed::Artifacts,
                "demo",
                inputs.into_iter().cycle().take(64),
            )
        };
        let data = r#"{"data":"0123456789abcdef.ir"}"#;
        let long = format!("{data}{}", " ".repeat(65536));
        fs::write(outputs.join("0000000000000000.json"), &long).unwrap();
        symlink("record", outputs.join("1111111111111111.json")).unwrap();
        fs::write(outputs.join("record"), data).unwrap();
        symlink("target", artifacts.join("0123456789abcdef.ir")).unwrap();
        assert!(!check().unwrap());
        fs::write(artifacts.join("target"), "ok").unwrap();
        assert!(check().unwrap());
        fs::write(outputs.join("record"), long + "!").unwrap();
        assert!(matches!(check(), Err(Error::Json { .. })));
    }

    #[test]
    fn eager_checks_validate_all_names_before_testing_presence() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = Directory::new(dir.path().to_owned(), 32);
        let check = |record: &str| artifacts.has_artifacts(record.as_bytes());
        let module = r#"{"data":{"c":"0000000000000001.c","i":"0000000000000002.ilean",
            "m":true,"o":["0000000000000003.olean","0000000000000004.olean.server",
            "0000000000000005.olean.private"],"r":"0000000000000006.ir",
            "rs":"0000000000000007.ir.sig"}}"#;
        assert!(!check(module).unwrap());
        // A missing first file must not mask an invalid final filename.
        assert!(check(&module.replace("7.ir.sig", "7../bad")).is_err());
        let record: serde_json::Value = crate::error::json(module.as_bytes()).unwrap();
        for name in mapping::names(&record["data"]).unwrap() {
            fs::write(dir.path().join(name), "ok").unwrap();
        }
        assert!(check(module).unwrap());
        // Duplicate keys use the last value. Unlike GC, the install check
        // treats a missing data field like null (no named artifacts).
        assert!(check(r#"{"data":"../bad","data":"0000000000000001.c"}"#).unwrap());
        assert!(check(r#"{"data":"0000000000000001.c","data":"../bad"}"#).is_err());
        assert!(check("{}").unwrap());
    }

    #[test]
    fn eager_batches_preserve_the_first_miss_or_error_and_read_through_eof() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let outputs = Directory::new(path.to_owned(), 512);
        let artifacts = Directory::new(path.to_owned(), 512);
        let good = "0000000000000000";
        let bad = "1111111111111111";
        let missing = "2222222222222222";
        let link = "3333333333333333";
        let record = r#"{"data":"0000000000000000.ir"}"#;
        fs::write(path.join("0000000000000000.ir"), "ok").unwrap();
        fs::write(path.join(format!("{good}.json")), record).unwrap();
        fs::write(path.join(format!("{bad}.json")), "{").unwrap();
        symlink("large", path.join(format!("{link}.json"))).unwrap();
        let long = format!("{record}{}", " ".repeat(65536));
        fs::write(path.join("large"), &long).unwrap();
        let check = |first, second| {
            let mut inputs = [good; 512];
            inputs[95] = first;
            inputs[96] = second;
            outputs.check_parallel(&artifacts, inputs.into_iter(), 4)
        };
        assert!(check(link, good).unwrap());
        assert!(!check(missing, bad).unwrap());
        assert!(matches!(check(bad, missing), Err(Error::Json { .. })));
        fs::write(
            path.join(format!("{missing}.json")),
            r#"{"data":"2222222222222222.ir"}"#,
        )
        .unwrap();
        assert!(!check(missing, bad).unwrap());
        fs::write(path.join("large"), format!("{long}!")).unwrap();
        assert!(matches!(check(link, missing), Err(Error::Json { .. })));
        fs::write(path.join(format!("{bad}.json")), format!("{long}!")).unwrap();
        let inputs = std::iter::repeat_n(good, 4128).chain([bad]);
        assert!(matches!(
            outputs.check_parallel(&artifacts, inputs, 4),
            Err(Error::Json { .. })
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_and_leaf_share_the_symlink_limit() {
        use std::os::unix::fs::symlink;

        let cache = tempfile::tempdir().unwrap();
        let root = cache.path();
        fs::write(root.join("0"), "ok").unwrap();
        for i in 1..=40 {
            symlink((i - 1).to_string(), root.join(i.to_string())).unwrap();
        }
        symlink(".", root.join("parent")).unwrap();
        let dir = Directory::new(root.join("parent"), 64);
        let mut bytes = Vec::new();
        assert_eq!(
            dir.modified("39").unwrap(),
            root.join("0").metadata().unwrap().modified().unwrap()
        );
        assert!(dir.modified("40").is_err());
        assert!(dir.is_file("39"));
        dir.read("39", &mut bytes).unwrap();
        assert_eq!(bytes, b"ok");
        assert!(!dir.is_file("40"));
        assert!(dir.read("40", &mut bytes).is_err());
    }
}
