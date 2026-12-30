//! The Lean toolchain the project names, which every Lake run waits for.
//!
//! A `lean-toolchain` naming a Lean release or nightly
//! (`leanprover/lean4:v4.22.0`, `leanprover/lean4:nightly-2026-11-05`) runs
//! from elan's directory for it, `$ELAN_HOME/toolchains/<elan's name>`
//! (`~/.elan` without `ELAN_HOME`), without elan. When that directory is
//! missing, `get`, `dependencies` and `build` install it while they check the
//! Git dependencies out and download the seed: from the pool, else from the
//! release archive elan downloads. `put` publishes that archive to the pool.
//! `LAKE`, or any other toolchain name, runs that Lake as found.
//!
//! In the pool, under `lake/toolchains/`:
//!
//! - `<os>-<arch>/<elan's name>`: the JSON [`Record`] of the release.
//! - `cas/sha2-256/<digest>/bytes.zst`: the release's `.tar.zst` archive
//!   byte for byte, which is a Zstandard frame of the tar under whose SHA-256
//!   CID it is kept. Every read checks it.
//!
//! The record names `lean --version`, so a restore knows its pool scope, and
//! downloads its seed, before the toolchain arrives.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, OnceLock},
    thread,
    time::Instant,
};

use covalence_kv_trait::Kv;
use covalence_lib_cid::Sha256;
use covalence_lib_data::Bytes;
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{
    blobs::Blobs,
    error::{Error, IoResult, Result, encode, invalid, json},
    overlay,
    project::{host_cache_dir, output, run},
    storage,
};

/// The index elan reads for the releases of `leanprover/lean4` and its
/// nightlies.
const RELEASES: &str = "https://release.lean-lang.org";
const CAS: &str = "lake/toolchains/cas";
/// A single decoder consumes the archive in order. Keep up to four 8 MiB
/// ranges in flight so downloads overlap unpacking without queuing more
/// than 32 MiB of compressed payload alongside a concurrent seed restore.
const PARTS: usize = 4;

/// A release toolchain, as elan installs it.
#[derive(Debug, PartialEq, Eq)]
struct Release {
    /// The `lean-toolchain` line, such as `leanprover/lean4:v4.22.0`.
    name: String,
    /// The GitHub repository elan downloads it from.
    origin: &'static str,
    tag: String,
    /// `$ELAN_HOME/toolchains/<elan's name>`.
    home: PathBuf,
}

impl Release {
    /// The release `name` names, if it names a Lean release or nightly.
    fn parse(name: &str, toolchains: &Path) -> Option<Self> {
        let tag = name.strip_prefix("leanprover/lean4:")?;
        let origin = if nightly(tag) {
            "leanprover/lean4-nightly"
        } else if stable(tag) {
            "leanprover/lean4"
        } else {
            return None;
        };
        Some(Self {
            name: name.to_owned(),
            origin,
            tag: tag.to_owned(),
            // elan writes `/` as `--` and `:` as `---`.
            home: toolchains.join(format!("{}---{tag}", origin.replace('/', "--"))),
        })
    }

    fn directory(&self) -> &str {
        self.home
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    }

    fn key(&self) -> Result<String> {
        Ok(format!(
            "lake/toolchains/{}/{}",
            platform()?.0,
            self.directory()
        ))
    }

    /// The release's `.tar.zst` archive for this platform, as elan finds it.
    fn url(&self) -> Result<String> {
        let index: serde_json::Value = json(output("curl", &mut curl(RELEASES))?.as_bytes())?;
        let suffix = format!("-{}.tar.zst", platform()?.1);
        let url = index
            .as_object()
            .into_iter()
            .flat_map(|channels| channels.values())
            .filter_map(serde_json::Value::as_array)
            .flatten()
            .filter(|release| release["name"].as_str() == Some(&self.tag))
            .filter_map(|release| release["assets"].as_array())
            .flatten()
            .filter(|asset| {
                asset["name"]
                    .as_str()
                    .is_some_and(|name| name.ends_with(&suffix))
            })
            .find_map(|asset| asset["browser_download_url"].as_str())
            .ok_or_else(|| {
                invalid(format!(
                    "{RELEASES} lists no {suffix} archive of {}",
                    self.name
                ))
            })?;
        if !url.starts_with("https://") {
            return Err(invalid(format!(
                "{RELEASES} names a non-HTTPS archive {url}"
            )));
        }
        Ok(url.to_owned())
    }
}

fn nightly(tag: &str) -> bool {
    tag.strip_prefix("nightly-").is_some_and(|date| {
        date.len() == 10
            && date.bytes().enumerate().all(|(index, b)| {
                if index == 4 || index == 7 {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            })
    })
}

fn stable(tag: &str) -> bool {
    let Some(version) = tag.strip_prefix('v') else {
        return false;
    };
    let (version, candidate) = version.split_once("-rc").unwrap_or((version, "1"));
    let numbers = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    numbers(candidate) && version.split('.').count() == 3 && version.split('.').all(numbers)
}

/// The pool's platform, and elan's name for it in release archives.
fn platform() -> Result<(String, String)> {
    let (os, informal) = match env::consts::OS {
        "linux" => ("linux", "linux"),
        "macos" => ("darwin", "darwin"),
        os => return Err(invalid(format!("no Lean release archive for {os}"))),
    };
    let informal = match env::consts::ARCH {
        "x86_64" => informal.to_owned(),
        "aarch64" => format!("{informal}_aarch64"),
        arch => return Err(invalid(format!("no Lean release archive for {arch}"))),
    };
    Ok((format!("{os}-{}", env::consts::ARCH), informal))
}

fn curl(url: &str) -> Command {
    let mut command = Command::new("curl");
    command
        .args(["--fail", "--location", "--silent", "--show-error"])
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--retry",
            "3",
        ])
        .arg(url);
    command
}

/// Where this host keeps the pool's archive `tar` of `release`, beside
/// Lake's cache, so a host that keeps that cache only unpacks it.
fn kept_archive(release: &Release, tar: &Sha256) -> Option<PathBuf> {
    host_cache_dir().map(|cache| {
        archives(&cache)
            .join(release.directory())
            .join(format!("{tar}.tar.zst"))
    })
}

/// The folder of kept archives in the Lake cache `cache`, one subfolder per
/// toolchain, named as elan names its directory.
pub(crate) fn archives(cache: &Path) -> PathBuf {
    cache.join("covalence").join("toolchains")
}

/// elan's directory name for the release `name` names, if it names one.
pub(crate) fn elan_directory(name: &str) -> Option<String> {
    Release::parse(name, Path::new("")).map(|release| release.directory().to_owned())
}

/// A release in the pool.
#[derive(Debug, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Record {
    /// The archive these bytes are.
    url: String,
    /// The SHA-256 CID of the tar the archive decodes to.
    tar: String,
    /// What the toolchain's `lean --version` prints.
    version: String,
}

/// How this run gets its toolchain.
enum Plan {
    /// As found.
    Present,
    /// From the pool.
    Pool(Arc<dyn Kv>, Record),
    /// From the release archive.
    Release,
}

/// The Lake this command runs, and the install every Lake run waits for.
#[derive(Default)]
pub(crate) struct Lean {
    /// The release `lean-toolchain` names; `None` runs `LAKE`, else `lake`
    /// from `PATH`.
    release: Option<Release>,
    /// Whether this run installs the toolchain, the bundled `leantar` and the
    /// Lake overlay before Lake runs.
    prepares: bool,
    plan: OnceLock<std::result::Result<Plan, Arc<Error>>>,
    ready: OnceLock<std::result::Result<(), Arc<Error>>>,
}

fn shared<T>(result: &std::result::Result<T, Arc<Error>>) -> Result<&T> {
    result.as_ref().map_err(|source| Error::Toolchain {
        source: source.clone(),
    })
}

/// The `leantar` beside this executable, which the release archive bundles.
fn bundled_leantar() -> Result<Option<PathBuf>> {
    let path = env::current_exe()
        .operation("locate cov-lake-cache")?
        .with_file_name("leantar")
        .with_extension(env::consts::EXE_EXTENSION);
    Ok(path.is_file().then_some(path))
}

impl Lean {
    /// The Lake for the project at `root`. With `prepares`, the first Lake
    /// run waits for [`Lean::ready`].
    pub fn new(root: &Path, prepares: bool) -> Result<Self> {
        let release = match env::var_os("LAKE") {
            Some(_) => None,
            None => match name(root)? {
                Some(name) => {
                    let elan = env::var_os("ELAN_HOME")
                        .filter(|home| !home.is_empty())
                        .map(PathBuf::from)
                        .or_else(|| {
                            env::var_os("HOME").map(|home| PathBuf::from(home).join(".elan"))
                        });
                    // Elsewhere, elan installs what Lake needs.
                    elan.filter(|_| platform().is_ok())
                        .and_then(|elan| Release::parse(&name, &elan.join("toolchains")))
                }
                None => None,
            },
        };
        Ok(Self {
            release,
            prepares,
            ..Self::default()
        })
    }

    /// The Lake executable.
    pub fn program(&self) -> OsString {
        match &self.release {
            Some(release) => release.home.join("bin/lake").into(),
            None => env::var_os("LAKE").unwrap_or_else(|| "lake".into()),
        }
    }

    fn plan(&self) -> Result<&Plan> {
        shared(self.plan.get_or_init(|| {
            let plan = || {
                let Some(release) = self
                    .release
                    .as_ref()
                    .filter(|r| self.prepares && !r.home.is_dir())
                else {
                    return Ok(Plan::Present);
                };
                // Without a pool, the release comes from its publisher.
                if env::var_os("LAKE_CI_BUCKET").is_none() {
                    return Ok(Plan::Release);
                }
                let kv = storage::store_with(PARTS)?;
                let key = release.key()?;
                let record = kv.get(key.as_bytes()).map_err(|source| Error::Store {
                    operation: format!("read {key}"),
                    source,
                })?;
                Ok(match record {
                    Some(bytes) => Plan::Pool(kv, json(&bytes)?),
                    None => Plan::Release,
                })
            };
            plan().map_err(Arc::new)
        }))
    }

    /// `lean --version` and the `leantar` executable a toolchain still
    /// arriving from the pool will have: its record's, and the bundled one.
    /// `None` when it is installed or comes from elsewhere.
    pub fn predicted(&self) -> Result<Option<(String, PathBuf)>> {
        Ok(match self.plan()? {
            Plan::Pool(_, record) => {
                bundled_leantar()?.map(|leantar| (record.version.clone(), leantar))
            }
            Plan::Present | Plan::Release => None,
        })
    }

    /// Wait until the toolchain is installed, with the bundled `leantar` and
    /// Lake overlay, when this run prepares it; the first caller installs it.
    pub fn ready(&self, root: &Path) -> Result<()> {
        if !self.prepares {
            return Ok(());
        }
        shared(
            self.ready
                .get_or_init(|| self.prepare(root).map_err(Arc::new)),
        )
        .copied()
    }

    fn prepare(&self, root: &Path) -> Result<()> {
        let started = Instant::now();
        let sysroot = match &self.release {
            Some(release) => {
                match self.plan()? {
                    Plan::Present => {}
                    Plan::Pool(kv, record) => {
                        let tar: Sha256 = record
                            .tar
                            .parse()
                            .map_err(|_| invalid("invalid toolchain record CID"))?;
                        let kept = kept_archive(release, &tar);
                        let local = match kept.as_deref().filter(|path| path.is_file()) {
                            Some(path) => {
                                match install(release, |directory| from_kept(path, &tar, directory))
                                {
                                    Ok(bytes) => Some(bytes),
                                    Err(error) => {
                                        // A damaged copy is a miss: the pool's checked bytes replace it.
                                        eprintln!(
                                            "Lake cache: the kept Lean archive failed, so it comes from the pool again: {:?}",
                                            covalence_lib_error::miette::Report::new(error)
                                        );
                                        fs::remove_file(path)
                                            .operation(format!("remove {}", path.display()))?;
                                        None
                                    }
                                }
                            }
                            None => None,
                        };
                        let source = if local.is_some() {
                            "this host's copy"
                        } else {
                            "the pool"
                        };
                        let bytes = match local {
                            Some(bytes) => bytes,
                            None => install(release, |directory| {
                                from_pool(kv, &tar, directory, kept.as_deref())
                            })?,
                        };
                        let version = output(
                            "Lean",
                            Command::new(release.home.join("bin/lean")).arg("--version"),
                        )?;
                        if version != record.version {
                            return Err(invalid(format!(
                                "the pool's {} reports {version:?}, its record {:?}",
                                release.name, record.version
                            )));
                        }
                        println!(
                            "Lake cache: installed Lean {} from {source} ({:.1} GB unpacked) in {:.1} s",
                            release.tag,
                            bytes as f64 / 1e9,
                            started.elapsed().as_secs_f64()
                        );
                    }
                    Plan::Release => {
                        let url = release.url()?;
                        install(release, |directory| from_release(&url, directory))?;
                        println!(
                            "Lake cache: installed Lean {} from {url} in {:.1} s",
                            release.tag,
                            started.elapsed().as_secs_f64()
                        );
                    }
                }
                release.home.clone()
            }
            None => {
                // Elan selects the toolchain from the project's cwd; an empty
                // Lake directory avoids loading the workspace.
                let empty = tempfile::tempdir().operation("create toolchain query directory")?;
                PathBuf::from(output(
                    "Lean",
                    Command::new(self.program())
                        .current_dir(root)
                        .arg("--dir")
                        .arg(empty.path())
                        .args(["env", "lean", "--print-prefix"]),
                )?)
            }
        };
        if let Some(leantar) = bundled_leantar()? {
            let target = sysroot
                .join("bin/leantar")
                .with_extension(env::consts::EXE_EXTENSION);
            if !overlay::same(&leantar, &target)? {
                overlay::replace(&leantar, &target)?;
            }
        }
        overlay::apply(&sysroot)?;
        if let (Some(release), Some(path)) = (&self.release, env::var_os("GITHUB_PATH")) {
            // Later steps of the job find `lake` and `lean` without elan.
            let mut file = File::options()
                .append(true)
                .open(&path)
                .operation("open GITHUB_PATH")?;
            writeln!(file, "{}", release.home.join("bin").display())
                .operation("write GITHUB_PATH")?;
        }
        Ok(())
    }

    /// Publish the release archive of the toolchain this run used, unless the
    /// pool holds it.
    pub fn publish(&self, kv: &Arc<dyn Kv>) -> Result<()> {
        let Some(release) = &self.release else {
            return Ok(());
        };
        let key = release.key()?;
        let store_error = |operation: &str| {
            let operation = format!("{operation} {key}");
            move |source| Error::Store { operation, source }
        };
        if kv.exists(key.as_bytes()).map_err(store_error("inspect"))? {
            return Ok(());
        }
        let started = Instant::now();
        let version = output(
            "Lean",
            Command::new(release.home.join("bin/lean")).arg("--version"),
        )?;
        let url = release.url()?;
        let archive = tempfile::NamedTempFile::new().operation("stage Lean release archive")?;
        run("curl", curl(&url).arg("--output").arg(archive.path()))?;
        let (tar, bytes) = Blobs::new(kv.clone(), CAS).put_frame(archive.path())?;
        let record = Record {
            url,
            tar: tar.to_string(),
            version,
        };
        // The archive first, so a record never names a missing one.
        kv.put(key.as_bytes(), Bytes::copy_from_slice(&encode(&record)?))
            .map_err(store_error("publish"))?;
        println!(
            "Lake cache: published Lean {} to the pool ({bytes} bytes) in {:.1} s",
            release.tag,
            started.elapsed().as_secs_f64()
        );
        Ok(())
    }
}

/// The toolchain name elan would use in `root`: `ELAN_TOOLCHAIN`, else the
/// nearest `lean-toolchain` in it or above it.
fn name(root: &Path) -> Result<Option<String>> {
    if let Some(name) = env::var_os("ELAN_TOOLCHAIN") {
        return Ok(name.into_string().ok());
    }
    for directory in root.ancestors() {
        match fs::read_to_string(directory.join("lean-toolchain")) {
            Ok(name) => return Ok(Some(name.trim().to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(Error::Io {
                    operation: "read Lean toolchain".into(),
                    source,
                });
            }
        }
    }
    Ok(None)
}

/// Fill a new directory beside the release's home with `fill`, then move it
/// there, as elan does; another process that got there first wins.
fn install<T>(release: &Release, fill: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let toolchains = release
        .home
        .parent()
        .ok_or_else(|| invalid("elan's toolchain directory has no parent"))?;
    fs::create_dir_all(toolchains).operation(format!("create {}", toolchains.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{}.", release.directory()))
        .tempdir_in(toolchains)
        .operation("create toolchain staging directory")?;
    let filled = fill(staging.path())?;
    match fs::rename(staging.path(), &release.home) {
        Ok(()) => {
            // Its path is the home now; keep it from deletion.
            let _home = staging.keep();
            Ok(filled)
        }
        Err(_) if release.home.is_dir() => Ok(filled),
        Err(source) => Err(Error::Io {
            operation: format!("install {}", release.home.display()),
            source,
        }),
    }
}

const BLOCK_BYTES: usize = 256 * 1024;

/// Unpack into `directory` the tar that `fetch` writes, once it checks it;
/// the tar's length. `what` names the archive in errors.
fn unpack_from(
    what: &str,
    directory: &Path,
    fetch: impl FnOnce(&mut dyn Write) -> Result<Option<u64>>,
) -> Result<u64> {
    // At most 1 MiB queued, plus the current block on each side.
    let (reader, mut writer) = crate::blobs::archive_pipe::<BLOCK_BYTES>(4);
    thread::scope(|scope| {
        let unpacking = scope.spawn(move || unpack(reader, directory));
        let fetched = fetch(&mut writer).and_then(|bytes| {
            writer.flush().operation("send toolchain archive")?;
            Ok(bytes)
        });
        drop(writer);
        let unpacked = unpacking.join().unwrap_or(Err(Error::Worker));
        match (fetched, unpacked) {
            (Ok(Some(bytes)), Ok(())) => Ok(bytes),
            (Ok(None), _) => Err(invalid(format!("{what} is missing"))),
            // Either side failing breaks the other's stream; report both.
            (Err(fetch), Err(unpack)) => Err(invalid(format!("{fetch}; {unpack}"))),
            (Err(error), Ok(())) | (Ok(Some(_)), Err(error)) => Err(error),
        }
    })
}

/// Download, check and unpack the pool's archive `tar` into `directory`,
/// keeping its bytes at `keep` once they check; the tar's length.
fn from_pool(kv: &Arc<dyn Kv>, tar: &Sha256, directory: &Path, keep: Option<&Path>) -> Result<u64> {
    let blobs = Blobs::new(kv.clone(), CAS);
    let what = format!("the pool's Lean archive {tar}");
    let Some(keep) = keep else {
        return unpack_from(&what, directory, |writer| blobs.get_to(tar, writer));
    };
    let parent = keep
        .parent()
        .ok_or_else(|| invalid("the toolchain archive cache has no parent"))?;
    fs::create_dir_all(parent).operation(format!("create {}", parent.display()))?;
    let mut staged = covalence_cas_fs::materialize::Mode::Private
        .stage(keep)
        .operation("stage Lean archive copy")?;
    let bytes = unpack_from(&what, directory, |writer| {
        blobs.get_keeping(tar, writer, staged.writer())
    })?;
    // One archive per toolchain: a record names one. Others' staged copies stay.
    for (path, name) in crate::gc::children(parent)? {
        if name.ends_with(".tar.zst") && path != keep {
            fs::remove_file(&path).operation(format!("remove {}", path.display()))?;
        }
    }
    staged
        .commit()
        .operation(format!("keep {}", keep.display()))?;
    Ok(bytes)
}

/// Check and unpack the archive `tar` this host kept at `path` into
/// `directory`; the tar's length.
fn from_kept(path: &Path, tar: &Sha256, directory: &Path) -> Result<u64> {
    let mut file = File::open(path).operation(format!("open {}", path.display()))?;
    unpack_from(&path.display().to_string(), directory, |writer| {
        crate::blobs::decode_file(tar, writer, &mut file)
    })
}

/// Download and unpack the release archive at `url` into `directory`.
fn from_release(url: &str, directory: &Path) -> Result<()> {
    let mut child = curl(url)
        .stdout(Stdio::piped())
        .spawn()
        .operation("start curl")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| invalid("curl has no output"))?;
    let unpacked = zstd::stream::read::Decoder::new(stdout)
        .operation("start Zstandard")
        .and_then(|decoder| unpack(decoder, directory));
    let status = child.wait().operation("wait for curl")?;
    unpacked?;
    if !status.success() {
        return Err(Error::Process {
            program: "curl",
            status,
        });
    }
    Ok(())
}

/// Batch writes for new regular files larger than tar's 8 KiB copy buffer.
/// Return false without consuming any data for tar to handle the entry,
/// including replacements and old-style directories with a trailing slash.
#[cfg(unix)]
fn try_unpack_file(
    entry: &mut tar::Entry<'_, impl Read>,
    destination: &Path,
    buffer: &mut [u8],
) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, UNIX_EPOCH};

    if !entry.header().entry_type().is_file()
        || entry.size() <= 8 * 1024
        || entry.path_bytes().ends_with(b"/")
    {
        return Ok(false);
    }
    let (Ok(mode), Ok(mtime)) = (entry.header().mode(), entry.header().mtime()) else {
        return Ok(false);
    };
    // Match tar's defaults: zero timestamps become one second past the
    // epoch, both file times are set, and special mode bits are stripped.
    let Some(time) = UNIX_EPOCH.checked_add(Duration::from_secs(mtime.max(1))) else {
        return Ok(false);
    };
    let mut file = match File::options()
        .write(true)
        .create_new(true)
        .open(destination)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut remaining = entry.size();
    while remaining > 0 {
        let len = remaining.min(buffer.len() as u64) as usize;
        entry.read_exact(&mut buffer[..len])?;
        file.write_all(&buffer[..len])?;
        remaining -= len as u64;
    }
    file.set_times(fs::FileTimes::new().set_accessed(time).set_modified(time))?;
    file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
    Ok(true)
}

/// Write a Lean release's tar stream under `directory` without its top
/// folder, as elan does. Only files, folders and symbolic links to paths
/// within the folder they sit in or below are allowed.
fn unpack(reader: impl Read, directory: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    #[cfg(unix)]
    let mut buffer = vec![0; BLOCK_BYTES];
    let inside = |path: &Path| path.components().all(|c| matches!(c, Component::Normal(_)));
    for entry in archive.entries().operation("read Lean archive")? {
        let mut entry = entry.operation("read Lean archive entry")?;
        let path = entry
            .path()
            .operation("read Lean archive path")?
            .into_owned();
        let mut components = path.components();
        components.next();
        let relative = components.as_path();
        if relative.as_os_str().is_empty() {
            continue;
        }
        let allowed = inside(relative)
            && match entry.header().entry_type() {
                tar::EntryType::Regular | tar::EntryType::Directory => true,
                tar::EntryType::Symlink => entry
                    .link_name()
                    .operation("read Lean archive link")?
                    .is_some_and(|target| inside(&target)),
                _ => false,
            };
        if !allowed {
            return Err(invalid(format!(
                "the Lean archive holds an unexpected entry {}",
                path.display()
            )));
        }
        let destination = directory.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).operation(format!("create {}", parent.display()))?;
        }
        let operation = format!("write {}", destination.display());
        #[cfg(unix)]
        if try_unpack_file(&mut entry, &destination, &mut buffer).operation(&operation)? {
            continue;
        }
        entry.unpack(&destination).operation(operation)?;
    }
    // Drain padding too, so the producer can finish checking the stream.
    io::copy(&mut archive.into_inner(), &mut io::sink()).operation("read Lean archive")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_kv_memory::MemoryKv;

    #[test]
    fn release_names_map_to_elans_directories() {
        let elan = Path::new("/e/toolchains");
        let nightly = Release::parse("leanprover/lean4:nightly-2026-11-05", elan).unwrap();
        assert_eq!(nightly.origin, "leanprover/lean4-nightly");
        assert_eq!(
            nightly.home,
            elan.join("leanprover--lean4-nightly---nightly-2026-11-05")
        );
        let stable = Release::parse("leanprover/lean4:v4.22.0-rc3", elan).unwrap();
        assert_eq!(stable.home, elan.join("leanprover--lean4---v4.22.0-rc3"));
        assert_eq!(stable.tag, "v4.22.0-rc3");
        for other in [
            "leanprover/lean4:stable",
            "leanprover/lean4:nightly",
            "leanprover/lean4:nightly-2026-11",
            "leanprover/lean4:v4.22",
            "leanprover/lean4:v4.22.0-rc",
            "leanprover/lean4:v4.22.0/../x",
            "v4.22.0",
            "other/lean4:v4.22.0",
            "/opt/lean",
        ] {
            assert_eq!(Release::parse(other, elan), None, "{other}");
        }
    }

    fn release_archive(entries: &[(&str, tar::EntryType, &[u8], Option<&str>)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, kind, bytes, link) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(if path.contains("/bin/") { 0o755 } else { 0o644 });
            header.set_size(bytes.len() as u64);
            if let Some(link) = link {
                header.set_link_name(link).unwrap();
            }
            // Bypass the builder's path checks to write hostile paths too.
            header.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            builder.append(&header, *bytes).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn fake_release() -> Vec<u8> {
        use tar::EntryType::{Directory, Regular, Symlink};
        release_archive(&[
            ("lean-4-linux/", Directory, b"", None),
            ("lean-4-linux/bin/", Directory, b"", None),
            ("lean-4-linux/bin/lean", Regular, b"lean", None),
            ("lean-4-linux/lib/libz.so.1", Regular, b"z", None),
            ("lean-4-linux/lib/libz.so", Symlink, b"", Some("libz.so.1")),
        ])
    }

    #[cfg(unix)]
    #[test]
    fn a_release_unpacks_without_its_top_folder() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        unpack(&fake_release()[..], directory.path()).unwrap();
        let lean = directory.path().join("bin/lean");
        assert_eq!(fs::read(&lean).unwrap(), b"lean");
        assert_eq!(
            fs::metadata(&lean).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_link(directory.path().join("lib/libz.so")).unwrap(),
            Path::new("libz.so.1")
        );
        assert_eq!(
            fs::read(directory.path().join("lib/libz.so")).unwrap(),
            b"z"
        );
    }

    #[test]
    fn entries_that_leave_the_toolchain_are_rejected() {
        use tar::EntryType::{Link, Regular, Symlink};
        for entries in [
            vec![("lean/../escape", Regular, &b"x"[..], None)],
            vec![("lean/lib/a", Symlink, &b""[..], Some("../../escape"))],
            vec![("lean/lib/a", Symlink, &b""[..], Some("/etc/passwd"))],
            vec![("lean/lib/a", Link, &b""[..], Some("lean/lib/b"))],
        ] {
            let directory = tempfile::tempdir().unwrap();
            let error = unpack(&release_archive(&entries)[..], directory.path()).unwrap_err();
            assert!(error.to_string().contains("unexpected entry"), "{error}");
        }
    }

    #[test]
    fn a_toolchain_stream_keeps_partial_blocks_and_drains_padding() {
        let directory = tempfile::tempdir().unwrap();
        let file: Vec<_> = (0..BLOCK_BYTES * 6 + 13).map(|n| (n % 251) as u8).collect();
        let mut tar = release_archive(&[("lean/bin/lean", tar::EntryType::Regular, &file, None)]);
        tar.extend_from_slice(&vec![0; BLOCK_BYTES * 6]);
        let len = unpack_from("test", directory.path(), |writer| {
            writer.write_all(&tar[..17]).unwrap();
            writer.flush().unwrap();
            writer.flush().unwrap();
            writer.write_all(&tar[17..]).unwrap();
            Ok(Some(tar.len() as u64))
        })
        .unwrap();
        assert_eq!(len, tar.len() as u64);
        assert_eq!(fs::read(directory.path().join("bin/lean")).unwrap(), file);
    }

    #[cfg(unix)]
    #[test]
    fn large_release_files_match_tar_metadata_and_never_write_through_links() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let directory = tempfile::tempdir().unwrap();
        let bytes = vec![37; BLOCK_BYTES + 1];
        let mut tar = release_archive(&[("lean/bin/lean", tar::EntryType::Regular, &bytes, None)]);
        let mut header = tar::Header::from_byte_slice(&tar[..512]).clone();
        header.set_mode(0o6751);
        header.set_cksum();
        tar[..512].copy_from_slice(header.as_bytes());

        let path = directory.path().join("bin/lean");
        unpack(&tar[..], directory.path()).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0o751);
        assert_eq!(metadata.mtime(), 1);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        // A duplicate name must replace a link rather than follow it.
        fs::remove_file(&path).unwrap();
        let other = path.with_file_name("other");
        fs::write(&other, b"untouched").unwrap();
        symlink("other", &path).unwrap();
        unpack(&tar[..], directory.path()).unwrap();
        assert_eq!(fs::read(other).unwrap(), b"untouched");
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn a_short_final_block_never_publishes_the_toolchain() {
        let work = tempfile::tempdir().unwrap();
        let release = Release::parse(
            "leanprover/lean4:nightly-2026-11-05",
            &work.path().join("toolchains"),
        )
        .unwrap();
        let bytes = vec![42; BLOCK_BYTES + 13];
        let tar = release_archive(&[("lean/bin/lean", tar::EntryType::Regular, &bytes, None)]);
        let short = &tar[..512 + bytes.len() - 1];
        assert!(install(&release, |directory| unpack(short, directory)).is_err());
        assert!(!release.home.exists());
        assert_eq!(
            fs::read_dir(release.home.parent().unwrap())
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn rejecting_an_entry_stops_a_long_toolchain_download() {
        let directory = tempfile::tempdir().unwrap();
        let tar = release_archive(&[("lean/../escape", tar::EntryType::Regular, b"", None)]);
        let error = unpack_from("test", directory.path(), |writer| {
            writer.write_all(&tar).unwrap();
            let failure =
                io::copy(&mut io::repeat(0).take(10 * BLOCK_BYTES as u64), writer).unwrap_err();
            assert_eq!(failure.kind(), io::ErrorKind::BrokenPipe);
            Err(invalid("download stopped"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("unexpected entry"));
        assert!(error.to_string().contains("download stopped"));
    }

    #[test]
    fn a_pool_install_checks_the_archive_and_never_leaves_a_partial_toolchain() {
        let kv = MemoryKv::default().into_dyn();
        let work = tempfile::tempdir().unwrap();
        let tar = fake_release();
        let archive = work.path().join("lean.tar.zst");
        fs::write(&archive, zstd::stream::encode_all(&tar[..], 19).unwrap()).unwrap();
        let (cid, _) = Blobs::new(kv.clone(), CAS).put_frame(&archive).unwrap();
        let release = Release::parse(
            "leanprover/lean4:nightly-2026-11-05",
            &work.path().join("elan/toolchains"),
        )
        .unwrap();
        let left = || {
            fs::read_dir(release.home.parent().unwrap())
                .unwrap()
                .count()
        };
        // An archive the pool lacks fails, and so do bytes that fail their
        // check; neither leaves anything behind.
        let missing = Sha256::of(b"other");
        assert!(
            install(&release, |directory| from_pool(
                &kv, &missing, directory, None
            ))
            .is_err()
        );
        let digest = data_encoding::BASE32_NOPAD
            .encode(cid.digest())
            .to_ascii_lowercase();
        let key = format!("{CAS}/sha2-256/{digest}/bytes.zst");
        // A well-formed archive of other bytes unpacks, then fails the check.
        let corrupt = release_archive(&[(
            "lean-4-linux/bin/lean",
            tar::EntryType::Regular,
            b"evil",
            None,
        )]);
        kv.put(
            key.as_bytes(),
            zstd::stream::encode_all(&corrupt[..], 19).unwrap().into(),
        )
        .unwrap();
        assert!(install(&release, |directory| from_pool(&kv, &cid, directory, None)).is_err());
        assert!(!release.home.exists());
        assert_eq!(left(), 0, "a staging directory was left behind");

        // Keeping the download must not publish unchecked bytes or evict
        // the previous archive when the final digest fails.
        let cache = work.path().join("cache");
        fs::create_dir(&cache).unwrap();
        let previous = cache.join("previous.tar.zst");
        fs::write(&previous, b"previous").unwrap();
        let kept = cache.join(format!("{cid}.tar.zst"));
        let result = install(&release, |directory| {
            from_pool(&kv, &cid, directory, Some(&kept))
        });
        assert!(result.is_err());
        assert_eq!(left(), 0);
        assert_eq!(fs::read(&previous).unwrap(), b"previous");
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);

        kv.put(key.as_bytes(), fs::read(&archive).unwrap().into())
            .unwrap();
        install(&release, |directory| from_pool(&kv, &cid, directory, None)).unwrap();
        assert_eq!(fs::read(release.home.join("bin/lean")).unwrap(), b"lean");
        // A second install finds the first and keeps it.
        install(&release, |directory| from_pool(&kv, &cid, directory, None)).unwrap();
        assert_eq!(left(), 1);
    }

    #[test]
    fn a_kept_archive_installs_without_the_pool_and_is_checked() {
        let kv = MemoryKv::default().into_dyn();
        let work = tempfile::tempdir().unwrap();
        let archive = work.path().join("lean.tar.zst");
        let frame = zstd::stream::encode_all(&fake_release()[..], 19).unwrap();
        fs::write(&archive, &frame).unwrap();
        let (cid, _) = Blobs::new(kv.clone(), CAS).put_frame(&archive).unwrap();
        let release = Release::parse(
            "leanprover/lean4:nightly-2026-11-05",
            &work.path().join("elan/toolchains"),
        )
        .unwrap();
        let kept = work
            .path()
            .join("cache/kept")
            .join(format!("{cid}.tar.zst"));
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(kept.with_file_name("older.tar.zst"), "an older release").unwrap();
        install(&release, |directory| {
            from_pool(&kv, &cid, directory, Some(&kept))
        })
        .unwrap();
        // The pool's bytes, kept as they are, and only that archive.
        assert_eq!(fs::read(&kept).unwrap(), frame);
        assert_eq!(fs::read_dir(kept.parent().unwrap()).unwrap().count(), 1);

        fs::remove_dir_all(&release.home).unwrap();
        install(&release, |directory| from_kept(&kept, &cid, directory)).unwrap();
        assert_eq!(fs::read(release.home.join("bin/lean")).unwrap(), b"lean");

        // A copy that decodes to other bytes fails its check and installs nothing.
        fs::remove_dir_all(&release.home).unwrap();
        let other = release_archive(&[(
            "lean-4-linux/bin/lean",
            tar::EntryType::Regular,
            b"evil",
            None,
        )]);
        fs::write(&kept, zstd::stream::encode_all(&other[..], 19).unwrap()).unwrap();
        assert!(install(&release, |directory| from_kept(&kept, &cid, directory)).is_err());
        assert!(!release.home.exists());
        assert_eq!(
            fs::read_dir(release.home.parent().unwrap())
                .unwrap()
                .count(),
            0
        );
    }
}
