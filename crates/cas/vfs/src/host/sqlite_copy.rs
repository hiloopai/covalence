use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{self, Path},
    time::Duration,
};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_sqlite::{Connection, Error as SqlError, ResultCode, ToSql};

use crate::{Profile, Tree, closure};

use super::{Consistency, Error, Require, Source, admit, capabilities, snapshot};

impl Consistency {
    fn code(self) -> u8 {
        match self {
            Self::Immutable => 0,
            Self::CallerAsserted => 1,
            Self::Scan => 2,
        }
    }

    fn decode(value: u8) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Immutable),
            1 => Ok(Self::CallerAsserted),
            2 => Ok(Self::Scan),
            _ => Err(Error::Receipt),
        }
    }
}

/// A verified transfer with a durable local SQLite decision.
///
/// SQLite synchronized this decision and preceding payload commits. It is
/// not a replica acknowledgment or a retention lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The immutable tree verified in the destination.
    pub root: Cid<Bdasl>,
    /// How the original source was captured.
    pub consistency: Consistency,
    /// The first successful attempt's payload counts, replayed unchanged.
    pub copied: closure::Copied,
}

fn binding(
    source: Source<'_>,
    require: Require,
    consistency: Consistency,
) -> Result<Vec<u8>, Error> {
    let mut key = vec![
        1,
        u8::from(require == Require::PointInTime),
        consistency.code(),
    ];
    match source {
        Source::Host(path) => {
            key.push(0);
            key.extend(path::absolute(path)?.as_os_str().as_encoded_bytes());
        }
        Source::Immutable(tree) => {
            if tree.profile() != Profile::CANDIDATE {
                return Err(Error::Unsupported {
                    reason: "only the candidate filesystem profile is supported",
                });
            }
            key.push(1);
            key.extend(tree.root().to_string().bytes());
        }
        Source::Captured(cut) => {
            key.push(2);
            key.extend(cut.tree().root().to_string().bytes());
        }
    }
    Ok(key)
}

fn destination_parent(destination: &Path) -> Result<&Path, Error> {
    destination.parent().ok_or(Error::Unsupported {
        reason: "expected a SQLite database path with a parent directory",
    })
}

fn check_destination(source: Source<'_>, destination: &Path) -> Result<(), Error> {
    if let Source::Host(from) = source {
        // Resolve through the filesystem, not lexically: a `..` after a
        // symlink follows the linked directory's parent. The file itself
        // can be absent, but the parent must exist.
        let root = fs::canonicalize(from)?;
        let parent = fs::canonicalize(destination_parent(destination)?)?;
        let resolved = match fs::canonicalize(destination) {
            Ok(path) => Some(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if parent.starts_with(&root) || resolved.is_some_and(|p| p.starts_with(&root)) {
            return Err(Error::Unsupported {
                reason: "destination is inside the source directory",
            });
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn lock_destination(source: Source<'_>, destination: &Path) -> Result<File, Error> {
    // Darwin flock can conflict with SQLite's byte-range locks on the same
    // inode. Serialize tree copies on their parent instead; SQLite does not
    // lock the directory. Avoid opening an extra descriptor on an existing DB.
    let lock = File::open(destination_parent(destination)?)?;
    lock.lock()?;
    match fs::metadata(destination) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            check_destination(source, destination)?;
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)
            {
                // A normal SQLite opener can create the file without this lock.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    fs::metadata(destination)?;
                }
                other => drop(other?),
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(lock)
}

#[cfg(not(target_os = "macos"))]
fn lock_destination(source: Source<'_>, destination: &Path) -> Result<File, Error> {
    // Serialize the check/transfer/publish sequence without holding a SQLite
    // writer transaction while storing children.
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let lock = match options.open(destination) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            check_destination(source, destination)?;
            // Do not create the database through a dangling symlink.
            match options.clone().create_new(true).open(destination) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => options.open(destination)?,
                other => other?,
            }
        }
        Err(e) => return Err(e.into()),
    };
    lock.lock()?;
    Ok(lock)
}

fn saved_receipt(
    destination: &Path,
    request_id: &str,
    key: &[u8],
) -> Result<Option<Receipt>, Error> {
    // Lookup must not create the destination or initialize a receipt table.
    let db = Connection::open_read_only(destination)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let journal_exists: bool = db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type='table' AND name='tree_copy_v1')",
        (),
        |row| row.column(0),
    )?;
    if !journal_exists {
        return Ok(None);
    }
    let prior = db.query_row_with(
        "SELECT source, root, consistency, blocks, bytes FROM tree_copy_v1 WHERE request_id=?1",
        (request_id,),
        |r| {
            Ok((
                r.column::<Vec<u8>>(0)?,
                r.column::<String>(1)?,
                u8::try_from(r.column::<i64>(2)?)
                    .map_err(|_| SqlError::new(ResultCode::MISMATCH))?,
                r.column::<i64>(3)?,
                r.column::<i64>(4)?,
            ))
        },
    )?;
    let Some((source, root, code, blocks, bytes)) = prior else {
        return Ok(None);
    };
    if source != key {
        return Err(Error::Request);
    }
    Ok(Some(Receipt {
        root: root.parse().map_err(|_| Error::Receipt)?,
        consistency: Consistency::decode(code)?,
        copied: closure::Copied {
            blocks: blocks.try_into().map_err(|_| Error::Receipt)?,
            bytes: bytes.try_into().map_err(|_| Error::Receipt)?,
        },
    }))
}

/// Capture and copy the missing closure to a local, file-backed SQLite CAS.
///
/// After verification, SQLite commits a receipt with `synchronous=FULL` in
/// the same WAL as the payload. The ID is scoped to this database and bound
/// to the source selector and requested consistency. After a lost reply it
/// verifies the saved destination closure and replays the original decision
/// and counts without checking the current source path. A missing or damaged
/// destination block fails verification; the retry does not recapture or repair.
/// A different ID for a complete destination sends no payload but can write
/// receipt metadata. If no receipt committed, a retry can capture afresh.
///
/// Use an ordinary local path on a filesystem supporting SQLite WAL and
/// advisory locks. Keep the database, its name and its parent under trusted
/// local control; do not replace it or open it under aliases while in use.
/// On macOS, tree copies to databases in the same directory are serialized.
pub fn copy_to(
    destination: &Path,
    source: Source<'_>,
    request_id: &str,
    require: Require,
    quiescent: bool,
) -> Result<Receipt, Error> {
    let consistency = capabilities(source, quiescent);
    admit(consistency, require)?;
    if request_id.is_empty() {
        return Err(Error::Request);
    }
    if destination == Path::new(":memory:") {
        return Err(Error::Unsupported {
            reason: "copy requires a file-backed SQLite destination",
        });
    }
    // Both SQLite connections must name the same file, not an SQLite URI or
    // unnamed temporary database selected by a special connection string.
    let destination = path::absolute(destination)?;
    let key = binding(source, require, consistency)?;

    let _lock = lock_destination(source, &destination)?;
    if let Some(receipt) = saved_receipt(&destination, request_id, &key)? {
        let store = SqliteCas::open(&destination)?.into_dyn();
        Tree::open(store, Profile::CANDIDATE, receipt.root).verify()?;
        return Ok(receipt);
    }

    check_destination(source, &destination)?;
    let cut = snapshot(source, require, quiescent)?;
    let store = SqliteCas::open(&destination)?.into_dyn();
    let db = Connection::open(&destination)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let journal: String = db.query_one_with("PRAGMA journal_mode", (), |row| row.column(0))?;
    if journal != "wal" {
        return Err(Error::Unsupported {
            reason: "the destination does not support SQLite WAL",
        });
    }
    db.execute_batch(
        "PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS tree_copy_v1 (
            request_id TEXT PRIMARY KEY, source BLOB NOT NULL, root TEXT NOT NULL,
            consistency INTEGER NOT NULL, blocks INTEGER NOT NULL, bytes INTEGER NOT NULL
        ) WITHOUT ROWID;",
    )?;
    let root = cut.tree().root();
    let copied = closure::copy(cut.tree().cas().as_ref(), store.as_ref(), [root])?;
    Tree::open(store, Profile::CANDIDATE, root).verify()?;
    // A write to the same WAL at FULL synchronizes all preceding frames.
    // If those frames were checkpointed, SQLite syncs before recycling them.
    db.execute(
        "INSERT INTO tree_copy_v1 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        &[
            request_id.to_sql(),
            key.to_sql(),
            root.to_string().to_sql(),
            i64::from(consistency.code()).to_sql(),
            i64::try_from(copied.blocks)
                .map_err(|_| Error::Receipt)?
                .to_sql(),
            i64::try_from(copied.bytes)
                .map_err(|_| Error::Receipt)?
                .to_sql(),
        ],
    )?;
    Ok(Receipt {
        root,
        consistency,
        copied,
    })
}
