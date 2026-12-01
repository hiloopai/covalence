//! A local storage authority: one SQLite block store with refs, domains and
//! retention claims kept beside it, and a lock file that makes collection
//! exclusive. An authority is bound to the directory it opened.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{AtFlags, Mode, OFlags};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, GetExt, Put};
use covalence_lib_cid::{Bdasl, Cid, Fact, Format, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::Connection;
use covalence_lib_sqlite::Transaction;

use crate::Error;
use crate::records::{Checker, Fields, get_value, put_value};

const BLOCKS: &str = "blocks.sqlite";
const NEXT: &str = "blocks.next.sqlite";
const META: &str = "authority.sqlite";
const LOCK: &str = "authority.lock";
const RECEIPT: &str = "vc.cov.prover.receipt.v1";
/// The `kind` of a checker ref in the refs table. Data refs are `data`.
const CHECKER: &str = "checker";

/// A ref's target and the number of times it has been published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    /// The current target.
    pub target: Cid<Bdasl>,
    /// 1 after the first publish or install, incremented by each later move.
    pub generation: u64,
}

/// What a checkpoint of the block store showed, as recorded in a receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Durability {
    /// Always `single-host`: one store on one disk, with no replica.
    pub scope: String,
    /// The block store's journal mode, as SQLite reports it.
    pub journal_mode: String,
    /// The sync level of the connection that ran the checkpoint.
    pub synchronous: String,
    /// WAL frames the checkpoint found.
    pub log_frames: u64,
    /// WAL frames it copied into the database file.
    pub checkpointed_frames: u64,
}

/// The authority's statement that it retains a root's closure under a claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// The retained root.
    pub root: Cid<Bdasl>,
    /// The claim's name.
    pub claim: String,
    /// The block store's identity.
    pub authority: String,
    /// Blocks in the root's closure, each read and checked.
    pub blocks: u64,
    /// Their total length.
    pub bytes: u64,
    /// How the closure was made durable before the receipt was written.
    pub durability: Durability,
}

impl Receipt {
    fn value(&self) -> Result<Value, Error> {
        let d = &self.durability;
        let int = |n: u64| {
            i64::try_from(n)
                .map(Value::Integer)
                .map_err(|_| Error::Invalid {
                    reason: "a count does not fit a DASL integer",
                })
        };
        let durability = BTreeMap::from([
            ("scope".to_owned(), Value::String(d.scope.clone())),
            (
                "journal_mode".to_owned(),
                Value::String(d.journal_mode.clone()),
            ),
            (
                "synchronous".to_owned(),
                Value::String(d.synchronous.clone()),
            ),
            ("log_frames".to_owned(), int(d.log_frames)?),
            (
                "checkpointed_frames".to_owned(),
                int(d.checkpointed_frames)?,
            ),
        ]);
        Ok(Value::Map(BTreeMap::from([
            ("$type".to_owned(), Value::String(RECEIPT.into())),
            ("root".to_owned(), Value::Link(self.root)),
            ("claim".to_owned(), Value::String(self.claim.clone())),
            (
                "authority".to_owned(),
                Value::String(self.authority.clone()),
            ),
            ("blocks".to_owned(), int(self.blocks)?),
            ("bytes".to_owned(), int(self.bytes)?),
            ("durability".to_owned(), Value::Map(durability)),
        ])))
    }

    /// Read a stored receipt.
    ///
    /// The root may be a raw or a DRISL block, as for [`Authority::retain`].
    /// A record with missing, extra or mistyped fields fails with
    /// [`Error::Invalid`].
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        let value = get_value(cas, cid)?.ok_or(Error::Missing { blocks: vec![cid] })?;
        let mut f = Fields::open(
            value,
            RECEIPT,
            &[
                "root",
                "claim",
                "authority",
                "blocks",
                "bytes",
                "durability",
            ],
        )?;
        let invalid = || Error::Invalid {
            reason: "malformed receipt",
        };
        let count = |v: Value| match v {
            Value::Integer(n) if n >= 0 => Ok(n as u64),
            _ => Err(invalid()),
        };
        let root = match f.value("root") {
            Value::Link(cid) if [Format::BLAKE3, Format::DRISL_BLAKE3].contains(&cid.format()) => {
                cid
            }
            _ => return Err(invalid()),
        };
        let mut d = Fields::nested(
            f.value("durability"),
            &[
                "scope",
                "journal_mode",
                "synchronous",
                "log_frames",
                "checkpointed_frames",
            ],
        )?;
        Ok(Self {
            root,
            claim: f.string("claim")?,
            authority: f.string("authority")?,
            blocks: count(f.value("blocks"))?,
            bytes: count(f.value("bytes"))?,
            durability: Durability {
                scope: d.string("scope")?,
                journal_mode: d.string("journal_mode")?,
                synchronous: d.string("synchronous")?,
                log_frames: count(d.value("log_frames"))?,
                checkpointed_frames: count(d.value("checkpointed_frames"))?,
            },
        })
    }
}

/// A retention claim: the retained root and the receipt for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The retained root.
    pub root: Cid<Bdasl>,
    /// The authority's receipt.
    pub receipt: Cid<Bdasl>,
}

/// What [`Authority::collect`] kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Collected {
    /// Live roots: ref targets, holds of open domains, claimed roots and receipts.
    pub roots: u64,
    /// Blocks and bytes before collection.
    pub before: (u64, u64),
    /// Blocks and bytes after.
    pub after: (u64, u64),
}

fn io<T>(result: rustix::io::Result<T>) -> Result<T, Error> {
    result.map_err(|e| std::io::Error::from(e).into())
}

/// A file's device and inode.
#[allow(clippy::unnecessary_cast)] // the field types differ between platforms
fn node(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

/// The directory an authority opened, bound for the authority's life.
///
/// The path is resolved once, to an absolute path without symlinks, and the
/// directory is held open, so its device and inode stay its own. The lock
/// file, file creation, staging cleanup, swap and directory sync go through
/// the held directory. SQLite opens files by path, so each step that does
/// checks before and after that the path still names the held directory and
/// the file there is the same, and SQLite never creates a file by path.
struct Root {
    path: PathBuf,
    dir: File,
    node: (u64, u64),
}

impl Root {
    /// Create `dir` if needed, resolve it and hold it open.
    fn bind(dir: &Path) -> Result<Self, Error> {
        fs::create_dir_all(dir)?;
        let path = fs::canonicalize(dir)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let dir = File::from(io(rustix::fs::open(&path, flags, Mode::empty()))?);
        let root = Self {
            node: node(&io(rustix::fs::fstat(&dir))?),
            path,
            dir,
        };
        root.check()?;
        Ok(root)
    }

    fn displaced(&self) -> Error {
        Error::Displaced {
            path: self.path.clone(),
        }
    }

    /// Fail with [`Error::Displaced`] unless `holds`. Every binding check
    /// ends here.
    fn ensure(&self, holds: bool) -> Result<(), Error> {
        #[cfg(test)]
        let holds = holds && !faults::trip();
        if holds { Ok(()) } else { Err(self.displaced()) }
    }

    /// Fail with [`Error::Displaced`] unless the path still names the held
    /// directory.
    fn check(&self) -> Result<(), Error> {
        use rustix::io::Errno;
        match rustix::fs::stat(&self.path) {
            Ok(stat) => self.ensure(node(&stat) == self.node),
            Err(Errno::NOENT | Errno::NOTDIR) => self.ensure(false),
            Err(e) => io(Err(e)),
        }
    }

    /// A SQLite URI for a file of the directory that opens it read-write
    /// but never creates it (`mode=rw`).
    fn uri(&self, name: &str) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let mut uri = String::from("file:");
        for &b in self.path.join(name).as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                uri.push(b as char);
            } else {
                uri.push_str(&format!("%{b:02X}"));
            }
        }
        uri.push_str("?mode=rw");
        PathBuf::from(uri)
    }

    /// The device and inode of a file in the held directory, if it exists.
    fn file(&self, name: &str) -> Result<Option<(u64, u64)>, Error> {
        match rustix::fs::statat(&self.dir, name, AtFlags::empty()) {
            Ok(stat) => Ok(Some(node(&stat))),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => io(Err(e)),
        }
    }

    /// Open a file of the held directory read-write, creating it if needed.
    fn create(&self, name: &str, mode: u32) -> Result<File, Error> {
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC;
        let mode = Mode::from_bits_truncate(mode);
        Ok(File::from(io(rustix::fs::openat(
            &self.dir, name, flags, mode,
        ))?))
    }

    /// Open the held directory's lock file, creating it if needed.
    fn lock(&self) -> Result<File, Error> {
        self.create(LOCK, 0o666)
    }

    /// Remove a file of the held directory, if it exists.
    fn remove(&self, name: &str) -> Result<(), Error> {
        #[cfg(test)]
        faults::record(format!("unlink {name}"));
        match rustix::fs::unlinkat(&self.dir, name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(e) => io(Err(e)),
        }
    }

    /// Remove a SQLite database and its sidecar files, if they exist.
    fn remove_database(&self, name: &str) -> Result<(), Error> {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            self.remove(&format!("{name}{suffix}"))?;
        }
        Ok(())
    }

    /// Open the SQLite database `name` of the held directory by path, and
    /// answer it with the file's device and inode.
    ///
    /// With `create`, a missing file is first created through the held
    /// directory; otherwise it must exist. SQLite opens the path read-write
    /// without creating it. Fails with [`Error::Displaced`] unless the path
    /// names the held directory before and after, and the file there is the
    /// same before and after; that failure outranks one of `open`.
    fn open<T>(
        &self,
        name: &str,
        create: bool,
        open: impl FnOnce(PathBuf) -> Result<T, Error>,
    ) -> Result<(T, (u64, u64)), Error> {
        self.check()?;
        if create {
            self.create(name, 0o644)?;
        }
        let file = self.file(name)?;
        self.ensure(file.is_some())?;
        let opened = open(self.uri(name));
        self.check()?;
        self.ensure(self.file(name)? == file)?;
        Ok((opened?, file.unwrap_or_default()))
    }

    /// Fail with an injected error at the step `name`; tests only.
    fn fault(&self, name: &'static str) -> Result<(), Error> {
        #[cfg(test)]
        if let Some(displaced) = faults::step(name) {
            return Err(if displaced {
                self.displaced()
            } else {
                std::io::Error::other(format!("injected at {name}")).into()
            });
        }
        let _ = name;
        Ok(())
    }
}

/// Test-only fault injection, per thread.
#[cfg(test)]
pub(crate) mod faults {
    use std::cell::{Cell, RefCell};

    thread_local! {
        /// Binding checks to pass before one fails.
        static CHECKS: Cell<Option<u32>> = const { Cell::new(None) };
        /// Steps that fail once each, and whether as `Displaced` (else as I/O).
        static STEPS: RefCell<Vec<(&'static str, bool)>> = const { RefCell::new(Vec::new()) };
        /// Unlink and rename requests in held directories, in order, while tracing.
        static OPS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    /// Fail the binding check after `n` more pass (`None`: none fails).
    pub(crate) fn checks(n: Option<u32>) {
        CHECKS.set(n);
    }

    /// Whether a check was failed since [`checks`] armed one.
    pub(crate) fn tripped() -> bool {
        CHECKS.get().is_none()
    }

    /// Fail the step `name` once, as `Displaced` or as an I/O error.
    pub(crate) fn fail(name: &'static str, displaced: bool) {
        STEPS.with_borrow_mut(|steps| steps.push((name, displaced)));
    }

    /// Disarm every fault.
    pub(crate) fn clear() {
        CHECKS.set(None);
        STEPS.with_borrow_mut(Vec::clear);
    }

    /// Record unlink and rename requests until [`traced`].
    pub(crate) fn trace() {
        OPS.set(Some(Vec::new()));
    }

    /// Stop recording; the requests recorded, in order.
    pub(crate) fn traced() -> Vec<String> {
        OPS.take().unwrap_or_default()
    }

    pub(super) fn record(op: String) {
        OPS.with_borrow_mut(|ops| {
            if let Some(ops) = ops {
                ops.push(op);
            }
        });
    }

    pub(super) fn trip() -> bool {
        match CHECKS.get() {
            Some(0) => {
                CHECKS.set(None);
                true
            }
            Some(n) => {
                CHECKS.set(Some(n - 1));
                false
            }
            None => false,
        }
    }

    pub(super) fn step(name: &str) -> Option<bool> {
        STEPS.with_borrow_mut(|steps| {
            let at = steps.iter().position(|(step, _)| *step == name)?;
            Some(steps.remove(at).1)
        })
    }
}

/// The block store as [`Authority::cas`] hands it out.
///
/// Each one holds the directory's lock shared, on its own open file, until the
/// last clone is dropped. So no collection can replace the store under it.
struct Blocks {
    /// `None` once the authority failed: every operation then fails.
    store: Option<SqliteCas>,
    /// The device and inode of the store's file.
    file: (u64, u64),
    _shared: Option<File>,
}

impl Blocks {
    /// Lock `root` shared, waiting while a collection holds the lock, then
    /// open its store, creating it first if `create`.
    fn open(root: &Root, create: bool) -> Result<Self, Error> {
        let lock = root.lock()?;
        lock.lock_shared()?;
        // Collection holds the lock exclusively, so none is running now: a
        // staging store can only be left over from one that failed.
        root.remove_database(NEXT)?;
        let (store, file) = root.open(BLOCKS, create, |path| Ok(SqliteCas::open(path)?))?;
        Ok(Self {
            store: Some(store),
            file,
            _shared: Some(lock),
        })
    }

    /// A store that holds no lock and fails every operation, used while
    /// collecting and after a collection failed to reopen the store.
    fn failed() -> Self {
        Self {
            store: None,
            file: (0, 0),
            _shared: None,
        }
    }

    fn store(&self) -> Result<&SqliteCas, covalence_cas_trait::Error> {
        self.store
            .as_ref()
            .ok_or_else(|| covalence_cas_trait::Error::Backend {
                source: Box::new(std::io::Error::other(FAILED)),
            })
    }
}

const FAILED: &str = "the authority failed: open its directory again";

/// The future of a failed store's answer.
fn refused<'a, T: Send + 'a>(error: covalence_cas_trait::Error) -> CasFuture<'a, T> {
    Box::pin(std::future::ready(Err(error)))
}

impl Get for Blocks {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        self.store()?.get_unchecked(key)
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, covalence_cas_trait::Error> {
        Get::size_unchecked(self.store()?, key)
    }

    fn get_range_unchecked(
        &self,
        key: &Cid,
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Get::get_range_unchecked(self.store()?, key, start, len)
    }

    fn get(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Get::get(self.store()?, key)
    }
}

impl AsyncGet for Blocks {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        match self.store() {
            Ok(store) => AsyncGet::aget_unchecked(store, key),
            Err(e) => refused(e),
        }
    }

    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        match self.store() {
            Ok(store) => AsyncGet::asize_unchecked(store, key),
            Err(e) => refused(e),
        }
    }

    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        match self.store() {
            Ok(store) => AsyncGet::aget_range_unchecked(store, key, start, len),
            Err(e) => refused(e),
        }
    }

    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        match self.store() {
            Ok(store) => AsyncGet::aget(store, key),
            Err(e) => refused(e),
        }
    }
}

impl Put for Blocks {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        Put::put(self.store()?, bytes)
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, covalence_cas_trait::Error> {
        Put::put_fact(self.store()?, fact)
    }
}

impl AsyncPut for Blocks {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        match self.store() {
            Ok(store) => AsyncPut::aput(store, bytes),
            Err(e) => refused(e),
        }
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        match self.store() {
            Ok(store) => AsyncPut::aput_fact(store, fact),
            Err(e) => refused(e),
        }
    }
}

impl Cas for Blocks {
    fn has(&self, key: &Cid) -> Result<bool, covalence_cas_trait::Error> {
        self.store()?.has(key)
    }

    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, covalence_cas_trait::Error> {
        self.store()?.missing(keys)
    }

    fn info(&self) -> Result<Value, covalence_cas_trait::Error> {
        self.store()?.info()
    }

    fn stats(&self) -> Result<Value, covalence_cas_trait::Error> {
        self.store()?.stats()
    }
}

/// A block store with generation-checked refs, domains and retention claims.
///
/// Everything lives in one directory: the SQLite block store, a separate
/// SQLite file for refs, domains, holds and claims (synchronous `FULL`), and
/// the lock file `authority.lock`. Live roots are ref targets, roots held by
/// open domains, and claimed roots with their receipts. [`Authority::collect`]
/// keeps exactly their closures.
///
/// A ref is either a data ref or a checker ref, for good:
///
/// - [`Authority::publish`] creates and moves data refs;
/// - [`Authority::install`] creates a checker ref, once per name;
/// - only a certified promotion ([`promote`](crate::promote), or
///   [`certify`](crate::certify) then [`Certified::apply`](crate::Certified::apply))
///   moves a checker ref. Every other write refuses it, also after reopening.
///
/// Every open authority, and every store handle from [`Authority::cas`], holds
/// the lock file shared while it lives. Collection holds it exclusively, so it
/// never runs while another handle on the directory is open, in this process
/// or any other. Opening the SQLite files directly bypasses this lock.
///
/// An authority stays bound to the directory it opened. A later change of
/// working directory has no effect. If the path comes to name another
/// directory or none (the directory was moved, replaced or swapped for a
/// symlink), or the block store file in it was replaced, retaining (its
/// checkpoint) and collecting fail with [`Error::Displaced`] before their
/// commit points. Other operations keep using the files the authority already
/// has open.
///
/// Each write has one commit point; an error before it leaves the refs,
/// domains, holds and claims unchanged:
///
/// - [`Authority::publish`], [`Authority::install`], [`Authority::hold`] and
///   [`Authority::close`]: their table transaction;
/// - [`Authority::retain`]: the claim's insert, after the receipt is durable;
/// - [`Authority::collect`]: the rename of the new store over the old one.
///   After it, an error is [`Error::Committed`].
pub struct Authority {
    root: Root,
    blocks: Arc<Blocks>,
    meta: Connection,
    // A caller coordinates transaction scopes by owning the authority.
    _single_caller: std::marker::PhantomData<std::cell::Cell<()>>,
}

fn text(cid: Cid<Bdasl>) -> String {
    cid.to_string()
}

fn parse(text: &str) -> Result<Cid<Bdasl>, Error> {
    text.parse().map_err(|_| Error::Invalid {
        reason: "authority table holds an invalid CID",
    })
}

fn begin(meta: &Connection) -> Result<Transaction<'_>, Error> {
    Ok(Transaction::immediate(meta)?)
}

/// A ref's kind, target and generation, read in `tx`.
fn row(tx: &Transaction<'_>, name: &str) -> Result<Option<(String, String, u64)>, Error> {
    Ok(tx.query_row_with(
        "SELECT kind, target, generation FROM refs WHERE name = ?1",
        (name,),
        |r| {
            Ok((
                r.column::<String>(0)?,
                r.column::<String>(1)?,
                r.column::<i64>(2)? as u64,
            ))
        },
    )?)
}

/// The blocks and bytes in the closure of `root`, every block read and checked.
///
/// Fails with [`Error::Missing`] listing every unavailable block found.
pub fn closure(cas: &dyn Cas, root: Cid<Bdasl>) -> Result<(u64, u64), Error> {
    let (mut blocks, mut bytes) = (0, 0);
    let mut seen = HashSet::from([root]);
    let mut pending = vec![root];
    let mut missing = Vec::new();
    while let Some(cid) = pending.pop() {
        let fact = match cas.get_fact(&cid.into()) {
            Ok(Some(fact)) => fact,
            Ok(None) => {
                missing.push(cid);
                continue;
            }
            Err(
                covalence_cas_trait::Error::Mismatch | covalence_cas_trait::Error::Check { .. },
            ) => {
                return Err(Error::Corrupt { cid });
            }
            Err(source) => return Err(Error::Store { source }),
        };
        blocks += 1;
        bytes += fact.bytes().len() as u64;
        for link in covalence_cas_vfs::closure::links(cid, fact.bytes())? {
            if seen.insert(link) {
                pending.push(link);
            }
        }
    }
    if !missing.is_empty() {
        return Err(Error::Missing { blocks: missing });
    }
    Ok((blocks, bytes))
}

fn stats(cas: &SqliteCas) -> Result<(u64, u64), Error> {
    let Value::Map(stats) = cas.stats()? else {
        return Err(Error::Invalid {
            reason: "store statistics",
        });
    };
    let get = |k: &str| match stats.get(k) {
        Some(Value::Integer(n)) => Ok(*n as u64),
        _ => Err(Error::Invalid {
            reason: "store statistics",
        }),
    };
    Ok((get("blocks")?, get("bytes")?))
}

/// Copy every WAL frame of a SQLite database into its main file and sync it.
///
/// Runs a `FULL` checkpoint from a fresh connection with `synchronous = FULL`,
/// opening `path`, a URI from [`Root::uri`]. Fails with [`Error::Busy`] unless
/// every frame found was copied.
fn checkpoint(path: &Path) -> Result<Durability, Error> {
    let db = Connection::open(path)?;
    db.execute_batch("PRAGMA synchronous = FULL")?;
    let journal_mode: String = db.query_one_with("PRAGMA journal_mode", (), |r| r.column(0))?;
    let synchronous: i64 = db.query_one_with("PRAGMA synchronous", (), |r| r.column(0))?;
    let (busy, log, done): (i64, i64, i64) =
        db.query_one_with("PRAGMA wal_checkpoint(FULL)", (), |r| {
            Ok((r.column(0)?, r.column(1)?, r.column(2)?))
        })?;
    if busy != 0 || log != done {
        return Err(Error::Busy);
    }
    Ok(Durability {
        scope: "single-host".into(),
        journal_mode,
        synchronous: if synchronous == 2 { "full" } else { "other" }.into(),
        log_frames: log as u64,
        checkpointed_frames: done as u64,
    })
}

impl Authority {
    /// Open or create an authority in `dir`.
    ///
    /// Resolves `dir` once, to an absolute path without symlinks, and holds
    /// the directory open: the authority acts on that directory for its whole
    /// life. Takes the directory's lock shared, waiting while a collection
    /// holds it, and keeps it until this authority and every handle from
    /// [`Authority::cas`] are dropped. A new block store gets a fresh 256-bit
    /// identity, kept across reopen and collection.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let root = Root::bind(dir.as_ref())?;
        let blocks = Arc::new(Blocks::open(&root, true)?);
        let (meta, _) = root.open(META, true, |path| {
            let meta = Connection::open(path)?;
            meta.execute_batch(
                "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS refs (
               name TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('data', 'checker')),
               target TEXT NOT NULL, generation INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS arenas (
               id INTEGER PRIMARY KEY AUTOINCREMENT, meta TEXT NOT NULL, open INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS holds (
               arena INTEGER NOT NULL, root TEXT NOT NULL, PRIMARY KEY (arena, root));
             CREATE TABLE IF NOT EXISTS claims (
               name TEXT PRIMARY KEY, root TEXT NOT NULL, receipt TEXT NOT NULL);",
            )?;
            Ok(meta)
        })?;
        let authority = Self {
            root,
            blocks,
            meta,
            _single_caller: std::marker::PhantomData,
        };
        // Openers take the table file's write lock in turn, so only the first
        // names a new store.
        let tx = begin(&authority.meta)?;
        let store = authority.store()?;
        if store.id()?.is_none() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let seed = format!(
                "{}\0{}\0{nanos}",
                authority.root.path.display(),
                std::process::id()
            );
            store.set_id(O256::from_array(*blake3::hash(seed.as_bytes()).as_bytes()))?;
        }
        tx.commit()?;
        Ok(authority)
    }

    /// The open block store, or [`Error::Failed`] once a collection could not
    /// reopen it.
    fn store(&self) -> Result<&SqliteCas, Error> {
        self.blocks.store.as_ref().ok_or(Error::Failed)
    }

    /// Fail with [`Error::Displaced`] unless the path still names the held
    /// directory and the store file in it is the one this authority opened.
    fn bound(&self) -> Result<(), Error> {
        self.root.check()?;
        self.root
            .ensure(self.root.file(BLOCKS)? == Some(self.blocks.file))
    }

    /// Checkpoint this authority's block store from a fresh connection,
    /// failing closed unless the path reaches it before and after.
    fn checkpoint(&self) -> Result<Durability, Error> {
        self.bound()?;
        let durability = checkpoint(&self.root.uri(BLOCKS))?;
        self.bound()?;
        Ok(durability)
    }

    /// The block store, for reads and writes.
    ///
    /// The handle keeps the directory locked shared until it is dropped, so
    /// drop every handle before [`Authority::collect`].
    pub fn cas(&self) -> Arc<dyn Cas> {
        self.blocks.clone()
    }

    /// The block store's identity.
    pub fn id(&self) -> Result<String, Error> {
        Ok(self
            .store()?
            .id()?
            .map(|id| id.to_string())
            .unwrap_or_default())
    }

    /// The current head of a ref, data or checker.
    pub fn head(&self, name: &str) -> Result<Option<Head>, Error> {
        self.meta
            .query_row_with(
                "SELECT target, generation FROM refs WHERE name = ?1",
                (name,),
                |r| Ok((r.column::<String>(0)?, r.column::<i64>(1)?)),
            )?
            .map(|(target, generation)| {
                Ok(Head {
                    target: parse(&target)?,
                    generation: generation as u64,
                })
            })
            .transpose()
    }

    /// The head of a checker ref; `None` if `name` is absent or a data ref.
    pub(crate) fn checker(&self, name: &str) -> Result<Option<Head>, Error> {
        let kind: Option<String> =
            self.meta
                .query_row_with("SELECT kind FROM refs WHERE name = ?1", (name,), |r| {
                    r.column(0)
                })?;
        if kind.as_deref() != Some(CHECKER) {
            return Ok(None);
        }
        self.head(name)
    }

    /// Point a data ref at `target` if its generation is still `expected` (0 for absent).
    ///
    /// Fails with:
    ///
    /// - [`Error::Protected`] if `name` is a checker ref, whatever `expected` is;
    /// - [`Error::Missing`] unless the target's whole closure is present and checked;
    /// - [`Error::Stale`] if another publish came first.
    ///
    /// Returns the new generation otherwise.
    pub fn publish(&self, name: &str, expected: u64, target: Cid<Bdasl>) -> Result<u64, Error> {
        self.store()?;
        // Kinds never change, so a checker ref is refused before any read.
        if self.checker(name)?.is_some() {
            return Err(Error::Protected { name: name.into() });
        }
        closure(&*self.blocks, target)?;
        let tx = begin(&self.meta)?;
        let current = match row(&tx, name)? {
            Some((kind, _, _)) if kind == CHECKER => {
                return Err(Error::Protected { name: name.into() });
            }
            Some((_, _, generation)) => generation,
            None => 0,
        };
        if current != expected {
            return Err(Error::Stale {
                name: name.into(),
                expected,
                current,
            });
        }
        tx.execute(
            "INSERT INTO refs (name, kind, target, generation) VALUES (?1, 'data', ?2, ?3)
             ON CONFLICT (name) DO UPDATE SET target = ?2, generation = ?3",
            (&(name), &(text(target)), &((expected + 1) as i64)),
        )?;
        tx.commit()?;
        Ok(expected + 1)
    }

    /// Create the checker ref `name` at the manifest `checker`, generation 1.
    ///
    /// This is the only way to create a checker ref, once per name. After it,
    /// only a certified promotion moves the ref. Fails with:
    ///
    /// - [`Error::Stale`] (expected 0) if a ref named `name` exists, data or
    ///   checker, whatever `checker` is;
    /// - [`Error::Missing`] unless the manifest's whole closure is present and checked;
    /// - [`Error::Invalid`] if `checker` is not a checker manifest.
    pub fn install(&self, name: &str, checker: Cid<Bdasl>) -> Result<Head, Error> {
        let exists = |current| Error::Stale {
            name: name.into(),
            expected: 0,
            current,
        };
        self.store()?;
        // Refs are never deleted, so an existing name is refused before any read.
        if let Some(head) = self.head(name)? {
            return Err(exists(head.generation));
        }
        closure(&*self.blocks, checker)?;
        Checker::load(&*self.blocks, checker)?;
        let tx = begin(&self.meta)?;
        if let Some((_, _, current)) = row(&tx, name)? {
            return Err(exists(current));
        }
        tx.execute(
            "INSERT INTO refs (name, kind, target, generation) VALUES (?1, 'checker', ?2, 1)",
            (&(name), &(text(checker))),
        )?;
        tx.commit()?;
        Ok(Head {
            target: checker,
            generation: 1,
        })
    }

    /// Move the checker ref `name` from exactly `expected` to `target` and
    /// record the claim `claim` on `record` with `receipt`, in one transaction.
    ///
    /// Answers the new generation and the claim's receipt, or `Err` with the
    /// checker ref's current generation (0 if `name` is absent or a data ref)
    /// when it does not name exactly `expected`; then nothing changes. A claim
    /// of that name on another root fails with [`Error::Claimed`].
    pub(crate) fn advance(
        &self,
        name: &str,
        expected: Head,
        target: Cid<Bdasl>,
        claim: &str,
        record: Cid<Bdasl>,
        receipt: Cid<Bdasl>,
    ) -> Result<Result<(u64, Cid<Bdasl>), u64>, Error> {
        self.store()?;
        closure(&*self.blocks, target)?;
        let tx = begin(&self.meta)?;
        match row(&tx, name)? {
            Some((kind, at, generation))
                if kind == CHECKER
                    && at == text(expected.target)
                    && generation == expected.generation => {}
            Some((kind, _, generation)) if kind == CHECKER => return Ok(Err(generation)),
            _ => return Ok(Err(0)),
        }
        let earlier = tx.query_row_with(
            "SELECT root, receipt FROM claims WHERE name = ?1",
            (claim,),
            |r| Ok((r.column::<String>(0)?, r.column::<String>(1)?)),
        )?;
        let receipt = match earlier {
            None => {
                tx.execute(
                    "INSERT INTO claims (name, root, receipt) VALUES (?1, ?2, ?3)",
                    (&(claim), &(text(record)), &(text(receipt))),
                )?;
                receipt
            }
            Some((root, first)) if root == text(record) => parse(&first)?,
            Some(_) => return Err(Error::Claimed { name: claim.into() }),
        };
        tx.execute(
            "UPDATE refs SET target = ?2, generation = ?3 WHERE name = ?1",
            (
                &(name),
                &(text(target)),
                &((expected.generation + 1) as i64),
            ),
        )?;
        tx.commit()?;
        Ok(Ok((expected.generation + 1, receipt)))
    }

    /// Open a job domain whose holds keep roots live until it closes.
    pub fn domain(&self, meta: &str) -> Result<u64, Error> {
        self.store()?;
        self.meta
            .execute("INSERT INTO arenas (meta, open) VALUES (?1, 1)", (meta,))?;
        Ok(self.meta.last_insert_rowid() as u64)
    }

    /// Keep `root` and its closure live while `domain` is open.
    ///
    /// The domain check and the hold are one transaction, so a hold never
    /// outlives a [`Authority::close`] that ran first. Fails with
    /// [`Error::Closed`] if the domain is unknown or closed.
    pub fn hold(&self, domain: u64, root: Cid<Bdasl>) -> Result<(), Error> {
        self.store()?;
        closure(&*self.blocks, root)?;
        let tx = begin(&self.meta)?;
        let open: Option<i64> = tx.query_row_with(
            "SELECT open FROM arenas WHERE id = ?1",
            (domain as i64,),
            |r| r.column(0),
        )?;
        if open != Some(1) {
            return Err(Error::Closed { domain });
        }
        tx.execute(
            "INSERT OR IGNORE INTO holds (arena, root) VALUES (?1, ?2)",
            (&(domain as i64), &(text(root))),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Close a job domain and return the number of holds released.
    ///
    /// Blocks it held stay readable until [`Authority::collect`], and after
    /// that only if another live root reaches them.
    pub fn close(&self, domain: u64) -> Result<u64, Error> {
        self.store()?;
        let tx = begin(&self.meta)?;
        if tx.execute_changed(
            "UPDATE arenas SET open = 0 WHERE id = ?1 AND open = 1",
            (domain as i64,),
        )? != 1
        {
            return Err(Error::Closed { domain });
        }
        let released =
            tx.execute_changed("DELETE FROM holds WHERE arena = ?1", (domain as i64,))?;
        tx.commit()?;
        Ok(released as u64)
    }

    /// Check `root`'s whole closure, make the block store durable and store a
    /// receipt for the claim `name`. Records no claim.
    ///
    /// Fails with [`Error::Displaced`] unless the path still reaches this
    /// authority's store file, so a receipt never reports another store's
    /// checkpoint. A failure after the receipt is stored leaves it as an
    /// unreferenced block.
    pub(crate) fn receipt(
        &self,
        name: &str,
        root: Cid<Bdasl>,
    ) -> Result<(Cid<Bdasl>, Receipt), Error> {
        self.store()?;
        let (blocks, bytes) = closure(&*self.blocks, root)?;
        let receipt = Receipt {
            root,
            claim: name.into(),
            authority: self.id()?,
            blocks,
            bytes,
            durability: self.checkpoint()?,
        };
        let cid = put_value(&*self.blocks, &receipt.value()?)?;
        self.checkpoint()?;
        Ok((cid, receipt))
    }

    /// The first receipt of an existing claim on `root`.
    fn first(
        &self,
        name: &str,
        claim: Claim,
        root: Cid<Bdasl>,
    ) -> Result<(Cid<Bdasl>, Receipt), Error> {
        if claim.root != root {
            return Err(Error::Claimed { name: name.into() });
        }
        Ok((claim.receipt, Receipt::load(&*self.blocks, claim.receipt)?))
    }

    /// Retain `root` under the claim `name` and return the stored receipt.
    ///
    /// The root, a raw or DRISL block, must have its whole closure present and
    /// checked. The authority then copies the block store's WAL into its
    /// database file with a `FULL` checkpoint and sync, writes the receipt,
    /// checkpoints again and records the claim. The receipt's [`Durability`]
    /// is what the first checkpoint observed. Claims are first-writer-wins:
    /// retaining the same root under a taken name returns the first receipt,
    /// also when two handles race; another root fails with [`Error::Claimed`].
    ///
    /// The claim's insert is the commit point. Every check that can fail with
    /// [`Error::Displaced`] or [`Error::Busy`] runs before it, so after any
    /// error no claim is recorded. A receipt stored before the error stays as
    /// an unreferenced block until the next collection.
    pub fn retain(&self, name: &str, root: Cid<Bdasl>) -> Result<(Cid<Bdasl>, Receipt), Error> {
        self.store()?;
        if let Some(claim) = self.claim(name)? {
            return self.first(name, claim, root);
        }
        let (cid, receipt) = self.receipt(name, root)?;
        let inserted = self.meta.execute_changed(
            "INSERT INTO claims (name, root, receipt) VALUES (?1, ?2, ?3)
             ON CONFLICT (name) DO NOTHING",
            (&(name), &(text(root)), &(text(cid))),
        )?;
        if inserted == 1 {
            return Ok((cid, receipt));
        }
        let claim = self.claim(name)?.ok_or(Error::Invalid {
            reason: "a claim disappeared",
        })?;
        self.first(name, claim, root)
    }

    /// The root and receipt of a claim.
    pub fn claim(&self, name: &str) -> Result<Option<Claim>, Error> {
        self.meta
            .query_row_with(
                "SELECT root, receipt FROM claims WHERE name = ?1",
                (name,),
                |r| Ok((r.column::<String>(0)?, r.column::<String>(1)?)),
            )?
            .map(|(root, receipt)| {
                Ok(Claim {
                    root: parse(&root)?,
                    receipt: parse(&receipt)?,
                })
            })
            .transpose()
    }

    fn roots(&self) -> Result<Vec<Cid<Bdasl>>, Error> {
        let mut statement = self.meta.prepare(
            "SELECT target FROM refs UNION SELECT root FROM holds
             UNION SELECT root FROM claims UNION SELECT receipt FROM claims",
        )?;
        let rows = statement.rows(())?.map(|r| r.column::<String>(0));
        let mut roots = Vec::new();
        for row in rows {
            roots.push(parse(&row?)?);
        }
        Ok(roots)
    }

    /// Reclaim every block no live root reaches, by copying.
    ///
    /// Needs the directory to itself: it fails with [`Error::Busy`] while any
    /// other authority or [`Authority::cas`] handle on the directory is open,
    /// in this process or another. Otherwise it holds the directory's lock
    /// exclusively while it removes a staging store left by a failed
    /// collection, reads the live roots, copies their closures into a new
    /// store, checkpoints it, renames it over the old one and syncs the
    /// directory. Opens wait meanwhile. Then it reopens the store under a
    /// shared lock, waiting for any collection that started meanwhile. A crash
    /// leaves either store complete.
    ///
    /// The rename is the commit point. Every check runs before it: that the
    /// path still names the directory this authority opened and the store
    /// file there is its own, under the exclusive lock before reading the old
    /// store and before the swap, and that the old store has this authority's
    /// identity and no log or shared-memory file left, not even an empty one,
    /// since an opener that bypassed the lock may hold it open. Collection
    /// never removes the old store's log or shared-memory file; SQLite does.
    /// Outcomes:
    ///
    /// - `Ok`: the new store replaced the old one, and this authority reads
    ///   and writes it.
    /// - [`Error::Committed`]: the new store replaced the old one, then the
    ///   directory sync, the reopen or the reopened store's identity check
    ///   failed. A fresh [`Authority::open`] reads the new store.
    /// - [`Error::Failed`]: no rename happened, but this authority was failed
    ///   already, or it refused the collection under the lock and then could
    ///   not reopen the store.
    /// - Any other error, [`Error::Displaced`] and [`Error::Busy`] included:
    ///   no rename happened, and this authority still reads and writes the
    ///   unchanged store.
    ///
    /// Without a rename, at most a staging file is left, which the next open
    /// or collection removes. After [`Error::Committed`] or [`Error::Failed`],
    /// this authority fails every later operation except [`Authority::head`]
    /// and [`Authority::claim`] with [`Error::Failed`]: drop it and open the
    /// directory again.
    pub fn collect(&mut self) -> Result<Collected, Error> {
        let id = self.store()?.id()?;
        if Arc::strong_count(&self.blocks) != 1 {
            return Err(Error::Busy);
        }
        self.bound()?;
        let file = self.blocks.file;
        // Close this handle's store and shared lock, then ask for the lock alone.
        self.blocks = Arc::new(Blocks::failed());
        let swapped = self.exclusive(id, file);
        if matches!(swapped, Err(Error::Committed { .. })) {
            return swapped;
        }
        // The exclusive lock is released; reopen shared, waiting for any
        // collection that started meanwhile. The store must keep its identity.
        let reopened = self.root.fault("reopen").and_then(|()| {
            let blocks = Blocks::open(&self.root, false)?;
            self.root.ensure(blocks.store()?.id()? == id)?;
            Ok(blocks)
        });
        match (swapped, reopened) {
            (Ok(collected), Ok(blocks)) => {
                self.blocks = Arc::new(blocks);
                Ok(collected)
            }
            (Ok(collected), Err(source)) => Err(Error::Committed {
                collected,
                source: Box::new(source),
            }),
            (Err(refused), Ok(blocks)) => {
                self.blocks = Arc::new(blocks);
                Err(refused)
            }
            // Nothing committed, but this authority cannot reach its store.
            (Err(_), Err(_)) => Err(Error::Failed),
        }
    }

    /// Take the lock exclusively, collect, swap and sync the directory.
    ///
    /// Any error before the swap leaves the store unchanged; one after it is
    /// [`Error::Committed`].
    fn exclusive(&self, id: Option<O256>, file: (u64, u64)) -> Result<Collected, Error> {
        let lock = self.root.lock()?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Busy),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let collected = self.collect_alone(id, file)?;
        // Committed. Sync the rename while still alone.
        let synced = self
            .root
            .fault("sync")
            .and_then(|()| Ok(self.root.dir.sync_all()?));
        match synced {
            Ok(()) => Ok(collected),
            Err(source) => Err(Error::Committed {
                collected,
                source: Box::new(source),
            }),
        }
    }

    /// Collect while holding the lock exclusively: no other handle is open.
    /// Ends with the rename, the commit point; every check comes before it.
    ///
    /// `id` and `file` are the identity and the file of the store this
    /// authority had open.
    fn collect_alone(&self, id: Option<O256>, file: (u64, u64)) -> Result<Collected, Error> {
        let root = &self.root;
        // The path must still reach this authority's store: its directory,
        // its file and, once open, its identity.
        let reaches = |staged: Option<(u64, u64)>| -> Result<(), Error> {
            root.check()?;
            root.ensure(root.file(BLOCKS)? == Some(file) && root.file(NEXT)? == staged)
        };
        root.remove_database(NEXT)?;
        reaches(None)?;
        let roots = self.roots()?;
        let (before, after, staged) = {
            let (old, opened) = root.open(BLOCKS, false, |path| Ok(SqliteCas::open(path)?))?;
            root.ensure(opened == file)?;
            root.ensure(old.id()? == id)?;
            let (next, staged) = root.open(NEXT, true, |path| Ok(SqliteCas::open(path)?))?;
            reaches(Some(staged))?;
            if let Some(id) = id {
                next.set_id(id)?;
            }
            covalence_cas_vfs::closure::copy(&old, &next, roots.iter().copied())?;
            (stats(&old)?, stats(&next)?, Some(staged))
        };
        reaches(staged)?;
        checkpoint(&root.uri(NEXT))?;
        reaches(staged)?;
        // Every handle of ours on the old store is closed, so SQLite has copied
        // its log into the file and removed the log and shared-memory files.
        // Either one left, even empty, may be held open by an opener that
        // bypassed the lock: refuse, and leave both to SQLite.
        for suffix in ["-wal", "-shm"] {
            if root.file(&format!("{BLOCKS}{suffix}"))?.is_some() {
                return Err(Error::Busy);
            }
        }
        for suffix in ["-wal", "-shm"] {
            root.remove(&format!("{NEXT}{suffix}"))?;
        }
        root.fault("swap")?;
        // Rename within the held directory: the commit point.
        #[cfg(test)]
        faults::record(format!("rename {NEXT} {BLOCKS}"));
        io(rustix::fs::renameat(&root.dir, NEXT, &root.dir, BLOCKS))?;
        Ok(Collected {
            roots: roots.len() as u64,
            before,
            after,
        })
    }
}

/// Fault injection on both sides of each commit point; a fresh authority
/// checks every answer.
#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::put_text;

    /// A store's identity, claimed root and unreferenced block.
    struct Seeded {
        id: String,
        root: Cid<Bdasl>,
        junk: Cid<Bdasl>,
    }

    /// An authority on `dir` with one claimed root and one unreferenced block.
    fn seed(dir: &Path) -> (Authority, Seeded) {
        let a = Authority::open(dir).unwrap();
        let root = put_text(&*a.cas(), b"claimed\n").unwrap();
        let junk = put_text(&*a.cas(), b"unreferenced\n").unwrap();
        a.retain("claim", root).unwrap();
        let id = a.id().unwrap();
        (a, Seeded { id, root, junk })
    }

    /// Whether a fresh authority on `dir` still holds the unreferenced block.
    /// The identity, the claim and its closure must be intact either way.
    fn junk_kept(dir: &Path, seeded: &Seeded) -> bool {
        let a = Authority::open(dir).unwrap();
        assert_eq!(a.id().unwrap(), seeded.id);
        let claim = a.claim("claim").unwrap().unwrap();
        assert_eq!(claim.root, seeded.root);
        closure(&*a.cas(), claim.receipt).unwrap();
        a.cas().has(&seeded.junk.into()).unwrap()
    }

    /// The handle refuses everything but `head` and `claim`.
    fn failed(a: &mut Authority, seeded: &Seeded) {
        assert!(matches!(a.id(), Err(Error::Failed)));
        assert!(matches!(a.collect(), Err(Error::Failed)));
        assert!(matches!(a.retain("late", seeded.root), Err(Error::Failed)));
        assert!(matches!(a.domain("late"), Err(Error::Failed)));
        assert!(a.cas().has(&seeded.root.into()).is_err());
        assert!(a.claim("claim").unwrap().is_some());
        assert!(a.claim("late").unwrap().is_none());
    }

    /// The handle still reads its store.
    fn usable(a: &Authority, seeded: &Seeded) {
        assert_eq!(a.id().unwrap(), seeded.id);
        closure(&*a.cas(), seeded.root).unwrap();
    }

    /// Fail each binding check of a collection in turn. Before the swap the
    /// answer is `Displaced`, the handle works and nothing changed; after it
    /// the answer is `Committed`, the handle is failed and a fresh handle
    /// sees the collection.
    #[test]
    fn each_check_reports_its_side_of_the_swap() {
        let (mut refused, mut committed) = (0, 0);
        for n in 0.. {
            let dir = tempfile::tempdir().unwrap();
            let (mut a, seeded) = seed(dir.path());
            faults::checks(Some(n));
            let result = a.collect();
            let tripped = faults::tripped();
            faults::clear();
            if !tripped {
                let collected = result.unwrap();
                assert_eq!((collected.before.0, collected.after.0), (3, 2));
                usable(&a, &seeded);
                drop(a);
                assert!(!junk_kept(dir.path(), &seeded));
                break;
            }
            match result {
                Err(Error::Displaced { .. }) => {
                    assert_eq!(committed, 0, "check {n}: refused after a commit");
                    refused += 1;
                    usable(&a, &seeded);
                    drop(a);
                    assert!(junk_kept(dir.path(), &seeded), "check {n}: unchanged");
                }
                Err(Error::Committed { collected, source }) => {
                    assert!(matches!(*source, Error::Displaced { .. }), "check {n}");
                    assert_eq!((collected.before.0, collected.after.0), (3, 2));
                    committed += 1;
                    failed(&mut a, &seeded);
                    drop(a);
                    assert!(!junk_kept(dir.path(), &seeded), "check {n}: committed");
                }
                other => panic!("check {n}: {other:?}"),
            }
        }
        eprintln!("{refused} checks refuse before the swap, {committed} report a commit after it");
        assert!(refused > 0 && committed > 0);
    }

    /// A refusal under the lock whose reopen fails too: nothing changed, but
    /// the handle is failed.
    #[test]
    fn refusal_then_failed_reopen_is_failed() {
        for displaced in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut a, seeded) = seed(dir.path());
            faults::fail("swap", true);
            faults::fail("reopen", displaced);
            let result = a.collect();
            faults::clear();
            assert!(matches!(result, Err(Error::Failed)), "{result:?}");
            failed(&mut a, &seeded);
            drop(a);
            assert!(junk_kept(dir.path(), &seeded));
        }
    }

    /// The last step before the swap, and each step after it, failing as
    /// `Displaced` or as an I/O error.
    #[test]
    fn each_step_reports_its_side_of_the_swap() {
        for (step, after) in [("swap", false), ("sync", true), ("reopen", true)] {
            for displaced in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (mut a, seeded) = seed(dir.path());
                faults::fail(step, displaced);
                let result = a.collect();
                faults::clear();
                let label = format!("{step}, displaced {displaced}: {result:?}");
                match result {
                    Err(Error::Committed { source, .. }) if after => {
                        assert_eq!(
                            matches!(*source, Error::Displaced { .. }),
                            displaced,
                            "{label}"
                        );
                        failed(&mut a, &seeded);
                    }
                    Err(Error::Displaced { .. }) if !after && displaced => usable(&a, &seeded),
                    Err(Error::Io { .. }) if !after && !displaced => usable(&a, &seeded),
                    _ => panic!("{label}"),
                }
                drop(a);
                assert_eq!(junk_kept(dir.path(), &seeded), !after, "{label}");
            }
        }
    }

    /// An opener that bypassed the lock holds the old store's log open, empty
    /// after a `TRUNCATE` checkpoint or with frames. Collection answers `Busy`
    /// without requesting an unlink of any of the store's files: the main
    /// file, log and shared-memory file stay as they were, and both handles
    /// still read. Once that opener closes, the authority's last close lets
    /// SQLite remove both, and collection commits, again without such an
    /// unlink before the rename.
    #[test]
    fn open_log_is_left_to_sqlite() {
        use std::os::unix::fs::MetadataExt;

        /// Unlinks of the live store's files requested before the rename, or
        /// in the whole trace if there is none.
        fn live_unlinks(ops: &[String]) -> Vec<&str> {
            ops.iter()
                .take_while(|op| !op.starts_with("rename "))
                .filter_map(|op| op.strip_prefix("unlink "))
                .filter(|name| name.starts_with(BLOCKS))
                .collect()
        }
        // Device, inode and length of the store's file, log and shared memory.
        let files = |dir: &Path| {
            ["", "-wal", "-shm"].map(|suffix| {
                let meta = fs::metadata(dir.join(format!("{BLOCKS}{suffix}"))).unwrap();
                (meta.dev(), meta.ino(), meta.len())
            })
        };
        let count = |db: &Connection| -> i64 {
            db.query_one_with("SELECT count(*) FROM blobs", (), |r| r.column(0))
                .unwrap()
        };
        for empty in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (mut a, seeded) = seed(dir.path());
            let stray = Connection::open(dir.path().join(BLOCKS)).unwrap();
            if empty {
                let busy: i64 = stray
                    .query_one_with("PRAGMA wal_checkpoint(TRUNCATE)", (), |r| r.column(0))
                    .unwrap();
                assert_eq!(busy, 0);
            }
            let blobs = count(&stray);
            let before = files(dir.path());
            assert_eq!(before[1].2 == 0, empty, "log of {} bytes", before[1].2);

            faults::trace();
            let result = a.collect();
            let ops = faults::traced();
            let unlinked = live_unlinks(&ops);
            assert!(unlinked.is_empty(), "empty {empty}: unlinked {unlinked:?}");
            assert!(
                matches!(result, Err(Error::Busy)),
                "empty {empty}: {result:?}"
            );
            assert!(!ops.iter().any(|op| op.starts_with("rename ")), "{ops:?}");
            assert_eq!(files(dir.path()), before, "empty {empty}");
            usable(&a, &seeded);
            assert!(a.cas().has(&seeded.junk.into()).unwrap());
            assert_eq!(count(&stray), blobs);

            drop(stray);
            faults::trace();
            let collected = a.collect().unwrap();
            let ops = faults::traced();
            assert!(ops.contains(&format!("rename {NEXT} {BLOCKS}")), "{ops:?}");
            let unlinked = live_unlinks(&ops);
            assert!(unlinked.is_empty(), "empty {empty}: unlinked {unlinked:?}");
            assert_eq!((collected.before.0, collected.after.0), (3, 2));
            usable(&a, &seeded);
            drop(a);
            assert!(!junk_kept(dir.path(), &seeded));
        }
    }

    /// Fail each binding check of a retain in turn: each one precedes the
    /// claim's insert, so no claim is recorded until every check passes.
    #[test]
    fn retain_checks_precede_its_claim() {
        let dir = tempfile::tempdir().unwrap();
        let a = Authority::open(dir.path()).unwrap();
        let root = put_text(&*a.cas(), b"late\n").unwrap();
        let claimed = || Authority::open(dir.path()).unwrap().claim("late").unwrap();
        for n in 0.. {
            faults::checks(Some(n));
            let result = a.retain("late", root);
            let tripped = faults::tripped();
            faults::clear();
            if !tripped {
                let (receipt, _) = result.unwrap();
                assert_eq!(claimed().map(|c| c.receipt), Some(receipt));
                assert!(n > 0);
                return;
            }
            assert!(
                matches!(result, Err(Error::Displaced { .. })),
                "check {n}: {result:?}"
            );
            assert!(claimed().is_none(), "check {n}");
        }
    }

    /// SQLite opens by path only files that exist, also in a directory whose
    /// name needs escaping in a URI: a missing file is refused, not created.
    #[test]
    fn sqlite_never_creates_by_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a b?c#d%e");
        let root = Root::bind(&dir).unwrap();
        assert!(SqliteCas::open(root.uri("absent.sqlite")).is_err());
        assert!(checkpoint(&root.uri("absent.sqlite")).is_err());
        assert!(matches!(
            root.open("absent.sqlite", false, |p| Ok(SqliteCas::open(p)?)),
            Err(Error::Displaced { .. })
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        drop(root);
        let (a, seeded) = seed(&dir);
        drop(a);
        assert!(junk_kept(&dir, &seeded));
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.ends_with("-wal") && !n.ends_with("-shm"))
            .collect();
        names.sort();
        assert_eq!(names, [LOCK, META, BLOCKS]);
    }

    /// The model's collections failing on either side of the swap
    /// (`collect-fault` in the prover-arena vectors).
    #[test]
    fn fault_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../prototypes/cas-provider-laws/vectors/prover-arena.json"
        ))
        .unwrap();
        for case in vectors["collect-fault"].as_array().unwrap() {
            let label = case["case"].as_str().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut handles: BTreeMap<u64, Authority> = BTreeMap::new();
            let mut acked = BTreeSet::new();
            let mut results = Vec::new();
            for op in case["ops"].as_array().unwrap() {
                let h = op["handle"].as_u64().unwrap();
                let result = match op["op"].as_str().unwrap() {
                    "open" => {
                        handles
                            .entry(h)
                            .or_insert_with(|| Authority::open(dir.path()).unwrap());
                        "ok"
                    }
                    "close" => match handles.remove(&h) {
                        Some(_) => "ok",
                        None => "closed",
                    },
                    "retain" => match handles.get(&h) {
                        None => "closed",
                        Some(a) => {
                            let k = op["claim"].as_u64().unwrap();
                            let root = put_text(&*a.cas(), format!("claim {k}").as_bytes());
                            a.retain(&format!("claim/{k}"), root.unwrap()).unwrap();
                            acked.insert(k);
                            "ok"
                        }
                    },
                    "collect" => {
                        // Each step runs only if the collection gets that far.
                        match op["fault"].as_str() {
                            None => {}
                            Some("before-swap") => faults::fail("swap", true),
                            Some("after-swap") => faults::fail("sync", true),
                            Some("refused-reopen") => {
                                faults::fail("swap", true);
                                faults::fail("reopen", false);
                            }
                            Some(other) => panic!("{label}: fault {other}"),
                        }
                        let result = match handles.get_mut(&h).map(Authority::collect) {
                            None => "closed",
                            Some(Ok(_)) => "ok",
                            Some(Err(Error::Busy)) => "busy",
                            Some(Err(Error::Displaced { .. })) => "displaced",
                            // A failed handle is of no further use.
                            Some(Err(Error::Committed { .. })) => {
                                handles.remove(&h);
                                "committed"
                            }
                            Some(Err(Error::Failed)) => {
                                handles.remove(&h);
                                "failed"
                            }
                            Some(Err(e)) => panic!("{label}: {e}"),
                        };
                        faults::clear();
                        result
                    }
                    other => panic!("{label}: op {other}"),
                };
                results.push(result);
            }
            let expect = &case["expect"];
            let list = |key: &str| -> BTreeSet<u64> {
                expect[key]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|k| k.as_u64().unwrap())
                    .collect()
            };
            let expected: Vec<&str> = expect["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_str().unwrap())
                .collect();
            assert_eq!(results, expected, "{label}");
            assert_eq!(acked, list("acked"), "{label}");
            let kept = |a: &Authority| -> BTreeSet<u64> {
                acked
                    .iter()
                    .copied()
                    .filter(|k| {
                        a.claim(&format!("claim/{k}"))
                            .unwrap()
                            .is_some_and(|c| closure(&*a.cas(), c.receipt).is_ok())
                    })
                    .collect()
            };
            for a in handles.values() {
                assert_eq!(kept(a), list("kept"), "{label}: an open handle");
            }
            drop(handles);
            let fresh = Authority::open(dir.path()).unwrap();
            assert_eq!(kept(&fresh), list("kept"), "{label}: a fresh handle");
        }
    }
}
