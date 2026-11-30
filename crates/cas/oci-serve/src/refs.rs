use std::io::{self, Cursor, Read};
use std::sync::{Arc, Mutex};

use covalence_cas_oci::Rosetta;
use covalence_cas_trait::Cas;
use covalence_lib_sqlite::{
    Connection, OptionalExtension,
    rusqlite::{self, Transaction, TransactionBehavior, params},
};

use crate::{Error, Failure};

pub(crate) struct Refs {
    db: Mutex<Connection>,
    cas: Arc<dyn Cas>,
}

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS rosetta (id INTEGER PRIMARY KEY CHECK(id = 0), root TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS blobs (
    repo TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(repo, digest)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS manifests (
    repo TEXT NOT NULL, digest TEXT NOT NULL, descriptor TEXT NOT NULL,
    subject TEXT, artifact TEXT, PRIMARY KEY(repo, digest)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS referrers ON manifests(repo, subject, digest);
CREATE TABLE IF NOT EXISTS tags (
    repo TEXT NOT NULL, tag TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(repo, tag),
    FOREIGN KEY(repo, digest) REFERENCES manifests(repo, digest) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS tag_listing ON tags(repo, tag COLLATE NOCASE, tag);
CREATE TABLE IF NOT EXISTS tag_versions (
    repo TEXT NOT NULL, tag TEXT NOT NULL, version INTEGER NOT NULL,
    PRIMARY KEY(repo, tag)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS tag_insert_version AFTER INSERT ON tags
BEGIN
    INSERT INTO tag_versions VALUES (NEW.repo, NEW.tag, 1)
        ON CONFLICT(repo, tag) DO UPDATE SET version=version+1;
END;
CREATE TRIGGER IF NOT EXISTS tag_update_version AFTER UPDATE ON tags
BEGIN
    INSERT INTO tag_versions VALUES (NEW.repo, NEW.tag, 1)
        ON CONFLICT(repo, tag) DO UPDATE SET version=version+1;
END;
CREATE TRIGGER IF NOT EXISTS tag_delete_version AFTER DELETE ON tags
BEGIN
    INSERT INTO tag_versions VALUES (OLD.repo, OLD.tag, 1)
        ON CONFLICT(repo, tag) DO UPDATE SET version=version+1;
END;
CREATE TABLE IF NOT EXISTS uploads (
    repo TEXT NOT NULL, id TEXT NOT NULL, size INTEGER NOT NULL CHECK(size >= 0 AND size <= 536870912), PRIMARY KEY(repo, id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS chunks (
    repo TEXT NOT NULL, id TEXT NOT NULL, start INTEGER NOT NULL, data BLOB NOT NULL CHECK(length(data) > 0),
    PRIMARY KEY(repo, id, start),
    FOREIGN KEY(repo, id) REFERENCES uploads(repo, id) ON DELETE CASCADE
) WITHOUT ROWID;
";

impl Refs {
    pub(crate) fn new(db: Connection, cas: Arc<dyn Cas>) -> Result<Self, Error> {
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        db.execute_batch(SCHEMA)?;
        let root: Option<String> = db
            .query_row("SELECT root FROM rosetta WHERE id=0", [], |r| r.get(0))
            .optional()?;
        if root.is_none() {
            let root = Rosetta::empty(cas.clone())?.root().to_string();
            db.execute("INSERT OR IGNORE INTO rosetta VALUES (0, ?1)", [root])?;
        }
        Ok(Self {
            db: Mutex::new(db),
            cas,
        })
    }

    pub(crate) fn transaction<T>(
        &self,
        write: bool,
        apply: impl FnOnce(&Transaction<'_>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let mut db = self.db.lock().map_err(|_| Error::State)?;
        let mode = if write {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let tx = db.transaction_with_behavior(mode)?;
        let result = apply(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn rosetta(&self, tx: &Transaction<'_>) -> Result<(String, Rosetta), Failure> {
        let root: String = tx.query_row("SELECT root FROM rosetta WHERE id=0", [], |r| r.get(0))?;
        let cid = root.parse().map_err(|_| Error::State)?;
        Ok((root, self.open_catalog(cid)))
    }
    pub(crate) fn open_catalog(
        &self,
        root: covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>,
    ) -> Rosetta {
        Rosetta::open(self.cas.clone(), root)
    }
}

pub(crate) fn advance(tx: &Transaction<'_>, old: String, map: &Rosetta) -> Result<(), Failure> {
    if tx.execute(
        "UPDATE rosetta SET root=?1 WHERE root=?2",
        params![map.root().to_string(), old],
    )? != 1
    {
        return Err(Error::State.into());
    }
    Ok(())
}

pub(crate) fn tag_version(
    tx: &Transaction<'_>,
    repo: &str,
    tag: &str,
) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT version FROM tag_versions WHERE repo=?1 AND tag=?2",
        params![repo, tag],
        |row| row.get(0),
    )
    .optional()
}

pub(crate) fn has_blob(tx: &Transaction<'_>, repo: &str, digest: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM blobs WHERE repo=?1 AND digest=?2)",
        params![repo, digest],
        |row| row.get(0),
    )
}

pub(crate) fn add_blob(tx: &Transaction<'_>, repo: &str, digest: &str) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO blobs VALUES (?1, ?2)",
        params![repo, digest],
    )?;
    Ok(())
}

pub(crate) fn upload_size(tx: &Transaction<'_>, repo: &str, id: &str) -> Result<u64, Failure> {
    let size: i64 = tx
        .query_row(
            "SELECT size FROM uploads WHERE repo=?1 AND id=?2",
            params![repo, id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(Failure::upload_unknown)?;
    u64::try_from(size).map_err(|_| Error::State.into())
}

pub(crate) fn append(
    tx: &Transaction<'_>,
    repo: &str,
    id: &str,
    start: u64,
    reader: impl Read,
) -> Result<(), Failure> {
    let mut reader = io::BufReader::with_capacity(64 * 1024, reader);
    let mut offset = start;
    let mut chunk = [0; 64 * 1024];
    loop {
        let len = reader.read(&mut chunk)?;
        if len == 0 {
            break;
        }
        tx.execute(
            "INSERT INTO chunks VALUES (?1, ?2, ?3, ?4)",
            params![repo, id, offset as i64, &chunk[..len]],
        )?;
        offset += len as u64;
    }
    tx.execute(
        "UPDATE uploads SET size=?3 WHERE repo=?1 AND id=?2",
        params![repo, id, offset as i64],
    )?;
    Ok(())
}

pub(crate) struct UploadReader<'a> {
    tx: &'a Transaction<'a>,
    repo: &'a str,
    id: &'a str,
    size: u64,
    next: u64,
    chunk: Cursor<Vec<u8>>,
}

impl<'a> UploadReader<'a> {
    pub(crate) fn new(tx: &'a Transaction<'a>, repo: &'a str, id: &'a str, size: u64) -> Self {
        Self {
            tx,
            repo,
            id,
            size,
            next: 0,
            chunk: Cursor::default(),
        }
    }
}

impl Read for UploadReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.chunk.position() == self.chunk.get_ref().len() as u64 && self.next < self.size {
            let data: Vec<u8> = self
                .tx
                .query_row(
                    "SELECT data FROM chunks WHERE repo=?1 AND id=?2 AND start=?3",
                    params![self.repo, self.id, self.next as i64],
                    |row| row.get(0),
                )
                .map_err(io::Error::other)?;
            self.next += data.len() as u64;
            self.chunk = Cursor::new(data);
        }
        self.chunk.read(buf)
    }
}
