//! The journal: SQLite tables and the queries over them.
//!
//! Every function takes a connection, so the live workspace and a snapshot
//! build (on its own connection) share them.

use std::path::Path;

use covalence_cas_vfs::{InodeTimes, Profile};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::{Connection, StepResult, Transaction};

use crate::{
    Basis, Cut, CutState, Durability, Error, Ino, Overlay, Receipt, RequestId, SnapshotRequest,
    WorkspaceId, WriterCutoff, receipt,
    timestamps::{Times, from_legacy, legacy_ns},
};

/// The schema's version tag, recorded in `ws_meta`.
pub(crate) const FORMAT: &str = "vc.cov.ws.x1";

const SCHEMA: &str = "
CREATE TEMP TABLE IF NOT EXISTS ws_listing (
    dir INTEGER PRIMARY KEY,
    revision INTEGER NOT NULL,
    subdirectories INTEGER CHECK (subdirectories >= 0)
);
CREATE TABLE IF NOT EXISTS ws_meta (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ws_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    fence INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    active INTEGER NOT NULL,
    previous BLOB NOT NULL,
    version INTEGER NOT NULL,
    next_ino INTEGER NOT NULL,
    synced INTEGER NOT NULL,
    clean INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ws_writer_cutoff (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    request BLOB NOT NULL CHECK (length(request) = 16),
    fence INTEGER NOT NULL CHECK (fence > 0),
    revision INTEGER NOT NULL CHECK (revision >= 0),
    replay INTEGER NOT NULL DEFAULT 0 CHECK (replay IN (0, 1))
);
CREATE TABLE IF NOT EXISTS ws_inode (
    ino INTEGER PRIMARY KEY,
    kind INTEGER NOT NULL,
    link BLOB,
    base_size INTEGER NOT NULL,
    target BLOB
);
CREATE TABLE IF NOT EXISTS ws_node (
    ino INTEGER NOT NULL,
    layer INTEGER NOT NULL,
    parent INTEGER,
    name BLOB,
    exec INTEGER NOT NULL,
    mode_v3 INTEGER CHECK (mode_v3 BETWEEN 0 AND 511),
    size INTEGER NOT NULL,
    floor INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL DEFAULT 0 CHECK (mtime_ns >= 0),
    ctime_ns INTEGER NOT NULL DEFAULT 0 CHECK (ctime_ns >= 0),
    times_v2 BLOB CHECK (times_v2 IS NULL OR length(times_v2) = 36),
    mtime_write INTEGER NOT NULL DEFAULT 0,
    ctime_write INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (ino, layer)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS ws_node_layer ON ws_node (layer, parent);
CREATE TABLE IF NOT EXISTS ws_dirent (
    dir INTEGER NOT NULL,
    name BLOB NOT NULL,
    layer INTEGER NOT NULL,
    ino INTEGER,
    seq INTEGER NOT NULL,
    PRIMARY KEY (dir, name, layer)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS ws_dirent_layer ON ws_dirent (layer, dir);
CREATE TABLE IF NOT EXISTS ws_bind (
    dir INTEGER NOT NULL,
    name BLOB NOT NULL,
    ino INTEGER NOT NULL,
    PRIMARY KEY (dir, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ws_extent (
    ino INTEGER NOT NULL,
    layer INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    len INTEGER NOT NULL,
    spool INTEGER NOT NULL,
    hash BLOB NOT NULL,
    PRIMARY KEY (ino, layer, seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS ws_extent_layer ON ws_extent (layer);
CREATE TABLE IF NOT EXISTS ws_time_undo (
    seq INTEGER PRIMARY KEY,
    ino INTEGER NOT NULL,
    prior_times BLOB NOT NULL CHECK (length(prior_times) = 36),
    prior_mtime_write INTEGER NOT NULL,
    prior_ctime_write INTEGER NOT NULL,
    lost INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS ws_time_undo_ino ON ws_time_undo (ino);
CREATE TABLE IF NOT EXISTS ws_op (
    id INTEGER PRIMARY KEY,
    seq INTEGER NOT NULL,
    layer INTEGER NOT NULL,
    op TEXT NOT NULL,
    ino INTEGER,
    offset INTEGER,
    len INTEGER,
    dir INTEGER,
    name BLOB,
    dir2 INTEGER,
    name2 BLOB
);
CREATE TABLE IF NOT EXISTS ws_cut (
    request BLOB PRIMARY KEY,
    basis INTEGER NOT NULL,
    durability INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    frozen INTEGER NOT NULL,
    next INTEGER NOT NULL,
    origin BLOB NOT NULL,
    previous BLOB NOT NULL,
    previous_version INTEGER NOT NULL,
    state INTEGER NOT NULL,
    tree BLOB,
    origin_delta BLOB,
    previous_delta BLOB,
    receipt BLOB
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ws_fold (
    ino INTEGER PRIMARY KEY,
    link BLOB NOT NULL,
    size INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ws_request (
    request BLOB PRIMARY KEY,
    kind TEXT NOT NULL,
    body BLOB NOT NULL,
    result INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ws_pin (
    name TEXT PRIMARY KEY,
    tree BLOB NOT NULL,
    origin_delta BLOB,
    previous_delta BLOB,
    version INTEGER NOT NULL
) WITHOUT ROWID;
";

/// Open the journal at `path` for writing, in WAL mode with
/// `synchronous = NORMAL`. New journals use 1 KiB pages because each edit
/// touches only a few small rows on several pages. Existing journals keep
/// their page size and format.
pub(crate) fn open(path: &Path) -> Result<Connection, Error> {
    let db = Connection::open(path)?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    let pages: u32 = db.query_one_with("PRAGMA page_count", (), |row| row.column(0))?;
    if pages == 0 {
        db.execute_batch("PRAGMA page_size = 1024")?;
    }
    db.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = OFF;",
    )?;
    db.execute_batch(SCHEMA)?;
    let has_closure: bool = db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('ws_cut') WHERE name = 'closure')",
        (),
        |row| row.column(0),
    )?;
    if !has_closure {
        db.execute_batch("ALTER TABLE ws_cut ADD COLUMN closure BLOB")?;
    }
    let has_timestamps: bool = db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('ws_node') WHERE name = 'mtime_ns')",
        (),
        |row| row.column(0),
    )?;
    if !has_timestamps {
        db.execute_batch(
            "BEGIN IMMEDIATE;
             ALTER TABLE ws_node ADD COLUMN mtime_ns INTEGER NOT NULL DEFAULT 0 CHECK (mtime_ns >= 0);
             ALTER TABLE ws_node ADD COLUMN ctime_ns INTEGER NOT NULL DEFAULT 0 CHECK (ctime_ns >= 0);
             COMMIT;",
        )?;
    }
    let has_v2: bool = db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('ws_node') WHERE name = 'times_v2')",
        (),
        |row| row.column(0),
    )?;
    if !has_v2 {
        db.execute_batch("ALTER TABLE ws_node ADD COLUMN times_v2 BLOB CHECK (times_v2 IS NULL OR length(times_v2) = 36)")?;
    }
    let has_mode: bool = db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('ws_node') WHERE name = 'mode_v3')",
        (),
        |row| row.column(0),
    )?;
    if !has_mode {
        db.execute_batch(
            "ALTER TABLE ws_node ADD COLUMN mode_v3 INTEGER CHECK (mode_v3 BETWEEN 0 AND 511)",
        )?;
    }
    let has_provenance: bool = db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('ws_node') WHERE name = 'mtime_write')",
        (),
        |row| row.column(0),
    )?;
    if !has_provenance {
        db.execute_batch(
            "BEGIN IMMEDIATE;
             ALTER TABLE ws_node ADD COLUMN mtime_write INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE ws_node ADD COLUMN ctime_write INTEGER NOT NULL DEFAULT 0;
             COMMIT;",
        )?;
    }
    Ok(db)
}

/// Open the journal at `path` read-only, for a snapshot build.
pub(crate) fn open_read(path: &Path) -> Result<Connection, Error> {
    let db = Connection::open_read_only(path)?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    Ok(db)
}

/// Run `body` in an immediate transaction with `synchronous = FULL`, so the
/// commit syncs the write-ahead log, and every earlier commit with it.
pub(crate) fn durably<T>(
    db: &mut Connection,
    body: impl FnOnce(&Transaction<'_>) -> Result<T, Error>,
) -> Result<T, Error> {
    db.execute_batch("PRAGMA synchronous = FULL")?;
    let result = (|| {
        let tx = Transaction::immediate(db)?;
        let value = body(&tx)?;
        tx.commit()?;
        Ok(value)
    })();
    db.execute_batch("PRAGMA synchronous = NORMAL")?;
    result
}

/// Run `body` in an immediate transaction with the default
/// `synchronous = NORMAL`.
pub(crate) fn transact<T>(
    db: &mut Connection,
    body: impl FnOnce(&Transaction<'_>) -> Result<T, Error>,
) -> Result<T, Error> {
    let tx = Transaction::immediate(db)?;
    let value = body(&tx)?;
    tx.commit()?;
    Ok(value)
}

/// A CID column.
pub(crate) fn cid(bytes: Vec<u8>) -> Result<Cid<Bdasl>, Error> {
    Cid::from_bytes(&bytes).map_err(|_| Error::Corrupt {
        reason: "a CID column does not hold a DASL CID".into(),
    })
}

/// An optional CID column.
pub(crate) fn cid_opt(bytes: Option<Vec<u8>>) -> Result<Option<Cid<Bdasl>>, Error> {
    bytes.map(cid).transpose()
}

/// The metadata recorded at creation.
#[derive(Clone, Debug)]
pub(crate) struct Meta {
    pub id: WorkspaceId,
    pub profile: Profile,
    pub origin: Cid<Bdasl>,
    pub writable: bool,
    /// The upstream retention claim on the origin's closure, if any.
    pub origin_retention: Option<String>,
}

pub(crate) fn write_meta(tx: &Transaction<'_>, meta: &Meta) -> Result<(), Error> {
    let mut insert = tx.prepare("INSERT INTO ws_meta (key, value) VALUES (?1, ?2)")?;
    insert.execute((&("format"), &(FORMAT.as_bytes())))?;
    insert.execute((&("id"), &(meta.id.0.as_slice())))?;
    insert.execute((&("profile"), &(meta.profile.to_string().as_bytes())))?;
    insert.execute((&("origin"), &(meta.origin.to_bytes())))?;
    insert.execute((&("writable"), &([u8::from(meta.writable)].as_slice())))?;
    if let Some(claim) = &meta.origin_retention {
        insert.execute((&("origin_retention"), &(claim.as_bytes())))?;
    }
    Ok(())
}

/// Whether the origin's closure was checked into the local block store.
pub(crate) fn closure_verified(db: &Connection) -> Result<bool, Error> {
    Ok(db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM ws_meta WHERE key = 'closure_verified')",
        (),
        |row| row.column::<bool>(0),
    )?)
}

/// Record that the origin's closure is in the local block store.
pub(crate) fn set_closure_verified(tx: &Connection) -> Result<(), Error> {
    tx.execute(
        "INSERT OR IGNORE INTO ws_meta (key, value) VALUES ('closure_verified', x'01')",
        (),
    )?;
    Ok(())
}

/// Fail with [`Error::Fenced`] unless the persisted writer fence is still
/// `fence`.
pub(crate) fn check_fence(db: &Connection, fence: u64) -> Result<(), Error> {
    let persisted: i64 = db
        .prepare("SELECT fence FROM ws_state WHERE id = 1")?
        .query_one_with((), |row| row.column(0))?;
    if persisted as u64 == fence {
        Ok(())
    } else {
        Err(Error::Fenced { fence })
    }
}

pub(crate) fn writer_cutoff(
    db: &Connection,
    workspace: WorkspaceId,
) -> Result<Option<WriterCutoff>, Error> {
    let row = db.query_row_with(
        "SELECT c.request, c.fence, c.revision,
                    s.fence = c.fence + 1 AND s.revision = c.revision AND s.synced = c.revision
             FROM ws_writer_cutoff c JOIN ws_state s USING (id)",
        (),
        |row| {
            Ok((
                row.column(0)?,
                row.column::<i64>(1)?,
                row.column::<i64>(2)?,
                row.column(3)?,
            ))
        },
    )?;
    match row {
        None => Ok(None),
        Some((request, fence, revision, true)) => Ok(Some(WriterCutoff {
            workspace,
            request,
            fence: fence as u64,
            revision: revision as u64,
        })),
        Some(_) => Err(Error::Corrupt {
            reason: "retired writer does not match the journal state".into(),
        }),
    }
}

pub(crate) fn record_writer_cutoff(tx: &Connection, cutoff: WriterCutoff) -> Result<(), Error> {
    let updated = tx.execute_changed(
        "UPDATE ws_state SET fence = fence + 1, synced = revision
         WHERE id = 1 AND fence = ?1 AND revision = ?2 AND fence < 9223372036854775807",
        (&(cutoff.fence as i64), &(cutoff.revision as i64)),
    )?;
    if updated != 1 {
        return Err(Error::Fenced {
            fence: cutoff.fence,
        });
    }
    tx.execute(
        "INSERT INTO ws_writer_cutoff (id, request, fence, revision) VALUES (1, ?1, ?2, ?3)",
        (
            &(cutoff.request),
            &(cutoff.fence as i64),
            &(cutoff.revision as i64),
        ),
    )?;
    // Even an older opener must fail when it tries to advance this fence.
    tx.execute_batch(
        "CREATE TRIGGER ws_retired_writer BEFORE UPDATE OF fence, revision ON ws_state
         BEGIN SELECT RAISE(ABORT, 'writer journal retired'); END;",
    )?;
    Ok(())
}

pub(crate) fn replay_writer_cutoff(
    tx: &Connection,
    cutoff: WriterCutoff,
    request: RequestId,
) -> Result<WriterCutoff, Error> {
    if cutoff.request != request {
        return Err(Error::RequestMismatch { request });
    }
    // Force a WAL write under FULL. An earlier commit might have become
    // readable before its caller observed completion.
    tx.execute(
        "UPDATE ws_writer_cutoff SET replay = 1 - replay WHERE id = 1",
        (),
    )?;
    Ok(cutoff)
}

/// Whether the workspace's creation committed: its metadata is recorded.
pub(crate) fn initialized(db: &Connection) -> Result<bool, Error> {
    Ok(db.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM ws_meta WHERE key = 'format')",
        (),
        |row| row.column::<bool>(0),
    )?)
}

pub(crate) fn read_meta(db: &Connection) -> Result<Meta, Error> {
    let get = |key: &str| -> Result<Vec<u8>, Error> {
        db.query_row_with("SELECT value FROM ws_meta WHERE key = ?1", (key,), |row| {
            row.column(0)
        })?
        .ok_or_else(|| Error::Corrupt {
            reason: format!("ws_meta has no {key}"),
        })
    };
    let format = get("format")?;
    if format != FORMAT.as_bytes() {
        return Err(Error::Corrupt {
            reason: format!(
                "journal format {:?} is not {FORMAT}",
                String::from_utf8_lossy(&format)
            ),
        });
    }
    let id = get("id")?.try_into().map_err(|_| Error::Corrupt {
        reason: "workspace ID is not 16 bytes".into(),
    })?;
    let profile = String::from_utf8(get("profile")?)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| Error::Corrupt {
            reason: "unknown profile".into(),
        })?;
    let origin_retention: Option<Vec<u8>> = db.query_row_with(
        "SELECT value FROM ws_meta WHERE key = 'origin_retention'",
        (),
        |row| row.column(0),
    )?;
    Ok(Meta {
        id: WorkspaceId(id),
        profile,
        origin: cid(get("origin")?)?,
        writable: get("writable")? == [1],
        origin_retention: origin_retention
            .map(|claim| {
                String::from_utf8(claim).map_err(|_| Error::Corrupt {
                    reason: "the origin retention claim is not UTF-8".into(),
                })
            })
            .transpose()?,
    })
}

/// The single `ws_state` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub fence: u64,
    pub revision: u64,
    pub active: u64,
    pub previous: Cid<Bdasl>,
    pub version: u64,
    pub next_ino: u64,
    pub synced: u64,
    pub clean: bool,
}

pub(crate) fn read_state(db: &Connection) -> Result<State, Error> {
    let row = db.query_one_with(
        "SELECT fence, revision, active, previous, version, next_ino, synced, clean FROM ws_state WHERE id = 1",
        (),
        |row| {
            Ok((
                row.column::<i64>(0)?,
                row.column::<i64>(1)?,
                row.column::<i64>(2)?,
                row.column::<Vec<u8>>(3)?,
                row.column::<i64>(4)?,
                row.column::<i64>(5)?,
                row.column::<i64>(6)?,
                row.column::<i64>(7)?,
            ))
        },
    )?;
    Ok(State {
        fence: row.0 as u64,
        revision: row.1 as u64,
        active: row.2 as u64,
        previous: cid(row.3)?,
        version: row.4 as u64,
        next_ino: row.5 as u64,
        synced: row.6 as u64,
        clean: row.7 != 0,
    })
}

pub(crate) fn insert_state(tx: &Transaction<'_>, state: &State) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO ws_state (id, fence, revision, active, previous, version, next_ino, synced, clean)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        &[covalence_lib_sqlite::ToSql::to_sql(&(state.fence as i64)), covalence_lib_sqlite::ToSql::to_sql(&(state.revision as i64)), covalence_lib_sqlite::ToSql::to_sql(&(state.active as i64)), covalence_lib_sqlite::ToSql::to_sql(&(state.previous.to_bytes())), covalence_lib_sqlite::ToSql::to_sql(&(state.version as i64)), covalence_lib_sqlite::ToSql::to_sql(&(state.next_ino as i64)), covalence_lib_sqlite::ToSql::to_sql(&(state.synced as i64)), covalence_lib_sqlite::ToSql::to_sql(&(state.clean))],
    )?;
    Ok(())
}

/// What an inode is. Fixed for the inode's life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InodeKind {
    File,
    Directory,
    Symlink,
}

impl InodeKind {
    fn code(self) -> i64 {
        match self {
            InodeKind::File => 0,
            InodeKind::Directory => 1,
            InodeKind::Symlink => 2,
        }
    }

    fn from_code(code: i64) -> Result<Self, Error> {
        match code {
            0 => Ok(InodeKind::File),
            1 => Ok(InodeKind::Directory),
            2 => Ok(InodeKind::Symlink),
            _ => Err(Error::Corrupt {
                reason: format!("unknown inode kind {code}"),
            }),
        }
    }
}

/// An inode and its base: the content link of a file, the map root of a
/// directory, or a symlink's target, as of the last fold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Inode {
    pub ino: Ino,
    pub kind: InodeKind,
    /// A file's base content link (`None` for a file created empty), or a
    /// directory's base map root.
    pub link: Option<Cid<Bdasl>>,
    /// A file's base length; a symlink's target length.
    pub base_size: u64,
    pub target: Option<Bytes>,
}

pub(crate) fn inode(db: &Connection, ino: Ino) -> Result<Option<Inode>, Error> {
    let row = db
        .prepare("SELECT kind, link, base_size, target FROM ws_inode WHERE ino = ?1")?
        .query_row_with((ino as i64,), |row| {
            Ok((
                row.column::<i64>(0)?,
                row.column::<Option<Vec<u8>>>(1)?,
                row.column::<i64>(2)?,
                row.column::<Option<Vec<u8>>>(3)?,
            ))
        })?;
    let Some((kind, link, base_size, target)) = row else {
        return Ok(None);
    };
    Ok(Some(Inode {
        ino,
        kind: InodeKind::from_code(kind)?,
        link: cid_opt(link)?,
        base_size: base_size as u64,
        target: target.map(Bytes::from),
    }))
}

pub(crate) fn insert_inode(tx: &Connection, inode: &Inode) -> Result<(), Error> {
    tx.prepare(
        "INSERT INTO ws_inode (ino, kind, link, base_size, target) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(&[
        covalence_lib_sqlite::ToSql::to_sql(&(inode.ino as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(inode.kind.code())),
        covalence_lib_sqlite::ToSql::to_sql(&(inode.link.map(|link| link.to_bytes()))),
        covalence_lib_sqlite::ToSql::to_sql(&(inode.base_size as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(inode.target.as_deref())),
    ])?;
    Ok(())
}

/// An inode's state in one layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    pub ino: Ino,
    pub layer: u64,
    /// The directory the inode is bound in; `None` once unlinked, and for
    /// the root.
    pub parent: Option<Ino>,
    pub name: Option<Bytes>,
    pub exec: bool,
    pub mode: Option<u16>,
    /// A file's length at this layer.
    pub size: u64,
    /// Offsets below this read the layer underneath; offsets at or above it
    /// read as zero unless a write of this layer covers them.
    pub floor: u64,
    /// The revision that last changed the row.
    pub seq: u64,
    /// Inode timestamps at this layer.
    pub times: Times,
    /// Write revisions that last set mtime and ctime, or zero for other edits.
    pub time_writes: [u64; 2],
}

fn node_from(row: &mut StepResult<'_>) -> covalence_lib_sqlite::Result<Node> {
    let blob: Option<Vec<u8>> = row.column(10)?;
    let times = match blob {
        Some(bytes) => Times::from_journal(&bytes).ok_or_else(|| {
            covalence_lib_sqlite::Error::with_message(
                covalence_lib_sqlite::ResultCode::MISMATCH,
                "invalid inode times_v2",
            )
        })?,
        None => Times(InodeTimes {
            mtime: from_legacy(row.column(8)?),
            ctime: from_legacy(row.column(9)?),
            ..Default::default()
        }),
    };
    Ok(Node {
        ino: row.column::<i64>(0)? as u64,
        layer: row.column::<i64>(1)? as u64,
        parent: row.column::<Option<i64>>(2)?.map(|p| p as u64),
        name: row.column::<Option<Vec<u8>>>(3)?.map(Bytes::from),
        exec: row.column(4)?,
        mode: row.column(13)?,
        size: row.column::<i64>(5)? as u64,
        floor: row.column::<i64>(6)? as u64,
        seq: row.column::<i64>(7)? as u64,
        times,
        time_writes: [row.column::<i64>(11)? as u64, row.column::<i64>(12)? as u64],
    })
}

const NODE_COLUMNS: &str = "ino, layer, parent, name, exec, size, floor, seq, mtime_ns, \
    ctime_ns, times_v2, mtime_write, ctime_write, mode_v3";

/// The newest row of `ino` at or below `layer`.
pub(crate) fn node_at(db: &Connection, ino: Ino, layer: u64) -> Result<Option<Node>, Error> {
    Ok(db
        .prepare(&format!(
            "SELECT {NODE_COLUMNS} FROM ws_node WHERE ino = ?1 AND layer <= ?2 ORDER BY layer DESC LIMIT 1"
        ))?
        .query_row_with((&(ino as i64), &(layer as i64)), node_from)?)
}

/// Every row of `ino` at or below `layer`, oldest layer first.
pub(crate) fn nodes_upto(db: &Connection, ino: Ino, layer: u64) -> Result<Vec<Node>, Error> {
    let mut statement = db.prepare(&format!(
        "SELECT {NODE_COLUMNS} FROM ws_node WHERE ino = ?1 AND layer <= ?2 ORDER BY layer"
    ))?;
    let rows = statement
        .rows((&(ino as i64), &(layer as i64)))?
        .map(node_from);
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

/// Every row of `layer`.
pub(crate) fn nodes_in(db: &Connection, layer: u64) -> Result<Vec<Node>, Error> {
    let mut statement = db.prepare(&format!(
        "SELECT {NODE_COLUMNS} FROM ws_node WHERE layer = ?1 ORDER BY ino"
    ))?;
    let rows = statement.rows((layer as i64,))?.map(node_from);
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

/// Insert or replace a row.
pub(crate) fn put_node(tx: &Connection, node: &Node) -> Result<(), Error> {
    tx.prepare(&format!(
        "INSERT OR REPLACE INTO ws_node ({NODE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
    ))?
    .execute(&[covalence_lib_sqlite::ToSql::to_sql(&(node.ino as i64)), covalence_lib_sqlite::ToSql::to_sql(&(node.layer as i64)), covalence_lib_sqlite::ToSql::to_sql(&(node.parent.map(|p| p as i64))), covalence_lib_sqlite::ToSql::to_sql(&(node.name.as_deref())), covalence_lib_sqlite::ToSql::to_sql(&(node.exec)), covalence_lib_sqlite::ToSql::to_sql(&(node.size as i64)), covalence_lib_sqlite::ToSql::to_sql(&(node.floor as i64)), covalence_lib_sqlite::ToSql::to_sql(&(node.seq as i64)), covalence_lib_sqlite::ToSql::to_sql(&(legacy_ns(node.times.0.mtime).unwrap_or_default())), covalence_lib_sqlite::ToSql::to_sql(&(legacy_ns(node.times.0.ctime).unwrap_or_default())), covalence_lib_sqlite::ToSql::to_sql(&(node.times.journal_bytes().as_ref().map(|b| b.as_slice()))), covalence_lib_sqlite::ToSql::to_sql(&(node.time_writes[0] as i64)), covalence_lib_sqlite::ToSql::to_sql(&(node.time_writes[1] as i64)), covalence_lib_sqlite::ToSql::to_sql(&(node.mode))])?;
    Ok(())
}

/// Record the prior times and their authors in the write's own transaction.
pub(crate) fn put_time_undo(tx: &Connection, seq: u64, node: &Node) -> Result<(), Error> {
    tx.prepare(
        "INSERT INTO ws_time_undo (seq, ino, prior_times, prior_mtime_write, prior_ctime_write)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(&[
        covalence_lib_sqlite::ToSql::to_sql(&(seq as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(node.ino as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(node.times.exact_bytes().as_slice())),
        covalence_lib_sqlite::ToSql::to_sql(&(node.time_writes[0] as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(node.time_writes[1] as i64)),
    ])?;
    Ok(())
}

/// Remember a lost write until the next sync, in case recovery itself is interrupted.
pub(crate) fn mark_lost_times(tx: &Connection, extent: &Extent) -> Result<(), Error> {
    tx.prepare("UPDATE ws_time_undo SET lost = 1 WHERE seq = ?1 AND ino = ?2")?
        .execute((&(extent.seq as i64), &(extent.ino as i64)))?;
    if tx.changes() != 1 {
        return Err(Error::Corrupt {
            reason: "missing timestamp undo for a lost write".into(),
        });
    }
    Ok(())
}

/// For each field, undo only lost writes, preserving assignments by other edits.
pub(crate) fn undo_lost_times(db: &Connection, node: &mut Node) -> Result<(), Error> {
    let mut stmt = db.prepare(
        "SELECT prior_times, prior_mtime_write, prior_ctime_write FROM ws_time_undo
         WHERE seq = ?1 AND ino = ?2 AND lost = 1",
    )?;
    for (index, time) in [&mut node.times.0.mtime, &mut node.times.0.ctime]
        .into_iter()
        .enumerate()
    {
        let seq = &mut node.time_writes[index];
        while *seq != 0 {
            let Some((blob, prev)) =
                stmt.query_row_with((&(*seq as i64), &(node.ino as i64)), |row| {
                    Ok((
                        row.column::<Vec<u8>>(0)?,
                        row.column::<i64>(index + 1)? as u64,
                    ))
                })?
            else {
                break;
            };
            if prev >= *seq {
                return Err(Error::Corrupt {
                    reason: "invalid timestamp undo order".into(),
                });
            }
            let times = Times::from_journal(&blob).ok_or_else(|| Error::Corrupt {
                reason: "invalid timestamp undo value".into(),
            })?;
            *time = if index == 0 {
                times.0.mtime
            } else {
                times.0.ctime
            };
            *seq = prev;
        }
    }
    Ok(())
}

/// The binding of `name` in `dir` recorded at or below `layer`: `Some(Some(ino))`
/// if bound, `Some(None)` if removed, `None` if the layers leave the base's.
pub(crate) fn dirent_at(
    db: &Connection,
    dir: Ino,
    name: &[u8],
    layer: u64,
) -> Result<Option<Option<Ino>>, Error> {
    Ok(db
        .prepare(
            "SELECT ino FROM ws_dirent WHERE dir = ?1 AND name = ?2 AND layer <= ?3 ORDER BY layer DESC LIMIT 1",
        )?
        .query_row_with((&(dir as i64), &(name), &(layer as i64)), |row| {
            Ok(row.column::<Option<i64>>(0)?.map(|ino| ino as u64))
        })?)
}

/// The newest binding at or below `layer` of each name in `dir` after
/// `after`, in name order.
pub(crate) fn dirents_after(
    db: &Connection,
    dir: Ino,
    after: Option<&[u8]>,
    layer: u64,
    limit: usize,
) -> Result<Vec<(Bytes, Option<Ino>)>, Error> {
    let mut statement = db.prepare(
        // SQLite takes bare `ino` from the row with the single MAX. The
        // primary key rules out ties; its name order also serves GROUP BY.
        "SELECT name, ino, MAX(layer) FROM ws_dirent WHERE dir = ?1 AND layer <= ?2 AND name > ?3 GROUP BY name ORDER BY name LIMIT ?4",
    )?;
    let after: &[u8] = after.unwrap_or(b"");
    let rows = statement
        .rows((&(dir as i64), &(layer as i64), &(after), &(limit as i64)))?
        .map(|row| {
            Ok((
                Bytes::from(row.column::<Vec<u8>>(0)?),
                row.column::<Option<i64>>(1)?.map(|ino| ino as u64),
            ))
        });
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

/// Every binding recorded in `layer`.
pub(crate) fn dirents_in(
    db: &Connection,
    layer: u64,
) -> Result<Vec<(Ino, Bytes, Option<Ino>)>, Error> {
    let mut statement =
        db.prepare("SELECT dir, name, ino FROM ws_dirent WHERE layer = ?1 ORDER BY dir, name")?;
    let rows = statement.rows((layer as i64,))?.map(|row| {
        Ok((
            row.column::<i64>(0)? as u64,
            Bytes::from(row.column::<Vec<u8>>(1)?),
            row.column::<Option<i64>>(2)?.map(|ino| ino as u64),
        ))
    });
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

/// The `ws_meta` key recording the writer fence of the last open whose
/// recovery checked the journal's links (see [`links_checked`]).
const LINKS_CHECKED: &str = "links_checked_fence";

/// Whether the journal's links were checked at the last open, which had
/// writer fence `fence`. Every open, by any version, advances the fence
/// before it writes, so a match means no other writer opened the journal
/// since; a version that does not record the check never matches.
pub(crate) fn links_checked(db: &Connection, fence: u64) -> Result<bool, Error> {
    let value: Option<Vec<u8>> = db.query_row_with(
        "SELECT value FROM ws_meta WHERE key = ?1",
        (LINKS_CHECKED,),
        |row| row.column(0),
    )?;
    Ok(value.as_deref() == Some(&fence.to_be_bytes()[..]))
}

/// Record that recovery checked the links of the journal opened at writer
/// fence `fence`.
pub(crate) fn set_links_checked(db: &Connection, fence: u64) -> Result<(), Error> {
    db.execute(
        "INSERT OR REPLACE INTO ws_meta (key, value) VALUES (?1, ?2)",
        (&(LINKS_CHECKED), &(&fence.to_be_bytes()[..])),
    )?;
    Ok(())
}

pub(crate) fn put_dirent(
    tx: &Connection,
    dir: Ino,
    name: &[u8],
    layer: u64,
    ino: Option<Ino>,
    seq: u64,
    directory_delta: i64,
) -> Result<(), Error> {
    // Handle-local cookies cannot outlive this connection: the version
    // counts binding edits on this connection. A fold keeps every listing,
    // including a removed directory's it cannot fold, so it bumps none.
    // Adjust the cached subdirectory count in the binding transaction. An
    // uncached count stays NULL.
    tx.prepare(
        "UPDATE ws_listing SET revision = revision + 1, subdirectories = subdirectories + ?2 WHERE dir = ?1",
    )?
    .execute((&(dir as i64), &(directory_delta)))?;
    tx.prepare(
        "INSERT OR REPLACE INTO ws_dirent (dir, name, layer, ino, seq) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(&[
        covalence_lib_sqlite::ToSql::to_sql(&(dir as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(name)),
        covalence_lib_sqlite::ToSql::to_sql(&(layer as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(ino.map(|ino| ino as i64))),
        covalence_lib_sqlite::ToSql::to_sql(&(seq as i64)),
    ])?;
    Ok(())
}

pub(crate) fn bound(db: &Connection, dir: Ino, name: &[u8]) -> Result<Option<Ino>, Error> {
    Ok(db
        .prepare("SELECT ino FROM ws_bind WHERE dir = ?1 AND name = ?2")?
        .query_row_with((&(dir as i64), &(name)), |row| {
            Ok(row.column::<i64>(0)? as u64)
        })?)
}

/// One write: `len` bytes at file offset `offset`, stored in the layer's
/// spool at `spool`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub ino: Ino,
    pub layer: u64,
    pub seq: u64,
    pub offset: u64,
    pub len: u64,
    pub spool: u64,
    pub hash: [u8; 32],
}

fn extent_from(row: &mut StepResult<'_>) -> covalence_lib_sqlite::Result<Extent> {
    let hash: Vec<u8> = row.column(6)?;
    Ok(Extent {
        ino: row.column::<i64>(0)? as u64,
        layer: row.column::<i64>(1)? as u64,
        seq: row.column::<i64>(2)? as u64,
        offset: row.column::<i64>(3)? as u64,
        len: row.column::<i64>(4)? as u64,
        spool: row.column::<i64>(5)? as u64,
        hash: hash.try_into().unwrap_or([0; 32]),
    })
}

const EXTENT_COLUMNS: &str = "ino, layer, seq, offset, len, spool, hash";

/// The writes of `ino` in `layer`, in revision order.
pub(crate) fn extents(db: &Connection, ino: Ino, layer: u64) -> Result<Vec<Extent>, Error> {
    let mut statement = db.prepare(&format!(
        "SELECT {EXTENT_COLUMNS} FROM ws_extent WHERE ino = ?1 AND layer = ?2 ORDER BY seq"
    ))?;
    let rows = statement
        .rows((&(ino as i64), &(layer as i64)))?
        .map(extent_from);
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

/// Every write newer than revision `seq`, for checking after a crash.
pub(crate) fn extents_after(db: &Connection, seq: u64) -> Result<Vec<Extent>, Error> {
    let mut statement = db.prepare(&format!(
        "SELECT {EXTENT_COLUMNS} FROM ws_extent WHERE seq > ?1 ORDER BY seq"
    ))?;
    let rows = statement.rows((seq as i64,))?.map(extent_from);
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

pub(crate) fn put_extent(tx: &Connection, extent: &Extent) -> Result<(), Error> {
    tx.prepare(&format!(
        "INSERT OR REPLACE INTO ws_extent ({EXTENT_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
    ))?
    .execute(&[
        covalence_lib_sqlite::ToSql::to_sql(&(extent.ino as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(extent.layer as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(extent.seq as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(extent.offset as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(extent.len as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(extent.spool as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(extent.hash.as_slice())),
    ])?;
    Ok(())
}

pub(crate) fn delete_extent(tx: &Connection, extent: &Extent) -> Result<(), Error> {
    tx.prepare("DELETE FROM ws_extent WHERE ino = ?1 AND layer = ?2 AND seq = ?3")?
        .execute((
            &(extent.ino as i64),
            &(extent.layer as i64),
            &(extent.seq as i64),
        ))?;
    Ok(())
}

/// Append to the operation log.
#[allow(clippy::too_many_arguments)]
pub(crate) fn log(
    tx: &Connection,
    seq: u64,
    layer: u64,
    op: &str,
    ino: Option<Ino>,
    offset: Option<u64>,
    len: Option<u64>,
    names: [Option<(Ino, &[u8])>; 2],
) -> Result<(), Error> {
    let [first, second] = names;
    tx.prepare(
        "INSERT INTO ws_op (seq, layer, op, ino, offset, len, dir, name, dir2, name2)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?
    .execute(&[
        covalence_lib_sqlite::ToSql::to_sql(&(seq as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(layer as i64)),
        covalence_lib_sqlite::ToSql::to_sql(&(op)),
        covalence_lib_sqlite::ToSql::to_sql(&(ino.map(|ino| ino as i64))),
        covalence_lib_sqlite::ToSql::to_sql(&(offset.map(|offset| offset as i64))),
        covalence_lib_sqlite::ToSql::to_sql(&(len.map(|len| len as i64))),
        covalence_lib_sqlite::ToSql::to_sql(&(first.map(|(dir, _)| dir as i64))),
        covalence_lib_sqlite::ToSql::to_sql(&(first.map(|(_, name)| name))),
        covalence_lib_sqlite::ToSql::to_sql(&(second.map(|(dir, _)| dir as i64))),
        covalence_lib_sqlite::ToSql::to_sql(&(second.map(|(_, name)| name))),
    ])?;
    Ok(())
}

/// The operation log from revision `after` on.
pub(crate) fn ops_after(db: &Connection, after: u64) -> Result<Vec<crate::Op>, Error> {
    let mut statement = db
        .prepare("SELECT seq, layer, op, ino, offset, len FROM ws_op WHERE seq > ?1 ORDER BY id")?;
    let rows = statement.rows((after as i64,))?.map(|row| {
        Ok(crate::Op {
            revision: row.column::<i64>(0)? as u64,
            layer: row.column::<i64>(1)? as u64,
            op: row.column(2)?,
            ino: row.column::<Option<i64>>(3)?.map(|v| v as u64),
            offset: row.column::<Option<i64>>(4)?.map(|v| v as u64),
            len: row.column::<Option<i64>>(5)?.map(|v| v as u64),
        })
    });
    Ok(rows.collect::<covalence_lib_sqlite::Result<_>>()?)
}

/// The snapshot request recorded under `request`, if any.
pub(crate) fn cut(db: &Connection, request: &[u8; 16]) -> Result<Option<Cut>, Error> {
    let row = db
        .prepare(
            "SELECT basis, durability, revision, frozen, next, origin, previous, previous_version,
                    state, tree, origin_delta, previous_delta, receipt, closure
             FROM ws_cut WHERE request = ?1",
        )?
        .query_row_with((request.as_slice(),), |row| {
            Ok((
                row.column::<i64>(0)?,
                row.column::<i64>(1)?,
                row.column::<i64>(2)?,
                row.column::<i64>(3)?,
                row.column::<i64>(4)?,
                row.column::<Vec<u8>>(5)?,
                row.column::<Vec<u8>>(6)?,
                row.column::<i64>(7)?,
                row.column::<i64>(8)?,
                row.column::<Option<Vec<u8>>>(9)?,
                row.column::<Option<Vec<u8>>>(10)?,
                row.column::<Option<Vec<u8>>>(11)?,
                row.column::<Option<Vec<u8>>>(12)?,
                row.column::<Option<Vec<u8>>>(13)?,
            ))
        })?;
    let Some(row) = row else {
        return Ok(None);
    };
    let corrupt = |what: &str| Error::Corrupt {
        reason: format!("ws_cut has an unknown {what}"),
    };
    let basis = Basis::from_code(row.0).ok_or_else(|| corrupt("basis"))?;
    let durability = Durability::from_code(row.1).ok_or_else(|| corrupt("durability"))?;
    let origin = cid(row.5)?;
    let previous = cid(row.6)?;
    let origin_overlay = cid_opt(row.10)?.map(|delta| Overlay {
        basis: origin,
        delta,
    });
    let previous_overlay = cid_opt(row.11)?.map(|delta| Overlay {
        basis: previous,
        delta,
    });
    Ok(Some(Cut {
        request: SnapshotRequest {
            request_id: *request,
            basis,
            durability,
        },
        revision: row.2 as u64,
        frozen_layer: row.3 as u64,
        next_layer: row.4 as u64,
        origin,
        previous,
        previous_version: row.7 as u64,
        state: CutState::from_code(row.8).ok_or_else(|| corrupt("state"))?,
        tree: cid_opt(row.9)?,
        origin_overlay,
        previous_overlay,
        closure: row
            .13
            .map(|bytes| {
                let value =
                    covalence_lib_dasl::Value::decode(&bytes).map_err(|_| Error::Corrupt {
                        reason: "ws_cut has an undecodable closure".into(),
                    })?;
                receipt::closure_from(value)
            })
            .transpose()?,
        receipt: row.12.map(|bytes| receipt::decode(&bytes)).transpose()?,
    }))
}

/// The snapshot request that is not committed, if any.
pub(crate) fn unfinished(db: &Connection) -> Result<Option<[u8; 16]>, Error> {
    let request: Option<Vec<u8>> = db.query_row_with(
        "SELECT request FROM ws_cut WHERE state < 2 ORDER BY frozen LIMIT 1",
        (),
        |row| row.column(0),
    )?;
    request
        .map(|request| {
            request.try_into().map_err(|_| Error::Corrupt {
                reason: "a request ID is not 16 bytes".into(),
            })
        })
        .transpose()
}

pub(crate) fn insert_cut(tx: &Connection, cut: &Cut) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO ws_cut (request, basis, durability, revision, frozen, next, origin, previous,
                             previous_version, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        &[
            covalence_lib_sqlite::ToSql::to_sql(&(cut.request.request_id.as_slice())),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.request.basis.code())),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.request.durability.code())),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.revision as i64)),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.frozen_layer as i64)),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.next_layer as i64)),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.origin.to_bytes())),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.previous.to_bytes())),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.previous_version as i64)),
            covalence_lib_sqlite::ToSql::to_sql(&(cut.state.code())),
        ],
    )?;
    Ok(())
}

/// Record a cut's build: its tree, overlays and the new base of each inode
/// it rebuilt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_build(
    tx: &Connection,
    request: &[u8; 16],
    tree: Cid<Bdasl>,
    origin: Option<Overlay>,
    previous: Option<Overlay>,
    closure: Option<&crate::Closure>,
    folds: &[(Ino, Cid<Bdasl>, u64)],
) -> Result<(), Error> {
    let closure = closure
        .map(|closure| {
            receipt::closure_value(closure)?
                .encode()
                .map_err(|_| Error::Invalid {
                    reason: "a closure cannot be encoded",
                })
        })
        .transpose()?;
    tx.execute(
        "UPDATE ws_cut SET state = 1, tree = ?2, origin_delta = ?3, previous_delta = ?4, closure = ?5
         WHERE request = ?1",
        &[covalence_lib_sqlite::ToSql::to_sql(&(request.as_slice())), covalence_lib_sqlite::ToSql::to_sql(&(tree.to_bytes())), covalence_lib_sqlite::ToSql::to_sql(&(origin.map(|overlay| overlay.delta.to_bytes()))), covalence_lib_sqlite::ToSql::to_sql(&(previous.map(|overlay| overlay.delta.to_bytes()))), covalence_lib_sqlite::ToSql::to_sql(&(closure))],
    )?;
    tx.execute("DELETE FROM ws_fold", ())?;
    let mut insert = tx.prepare("INSERT INTO ws_fold (ino, link, size) VALUES (?1, ?2, ?3)")?;
    for (ino, link, size) in folds {
        insert.execute((&(*ino as i64), &(link.to_bytes()), &(*size as i64)))?;
    }
    Ok(())
}

/// Record a commit: the receipt, the pin and the cursor advance.
pub(crate) fn record_commit(tx: &Connection, receipt: &Receipt) -> Result<(), Error> {
    let bytes = receipt::encode(receipt)?;
    tx.execute(
        "UPDATE ws_cut SET state = 2, receipt = ?2 WHERE request = ?1",
        (&(receipt.request_id.as_slice()), &(bytes)),
    )?;
    // Local and hosted pins live under their own prefixes, and a pin is
    // never replaced: a name already in use fails the commit.
    let key = match receipt.durability {
        crate::DurabilityClass::Hosted => format!("hosted/{}", receipt.pin),
        _ => receipt.pin.clone(),
    };
    let taken: bool = tx.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM ws_pin WHERE name = ?1)",
        (&key,),
        |row| row.column(0),
    )?;
    if taken {
        return Err(Error::Invalid {
            reason: "the pin name is already in use",
        });
    }
    tx.execute(
        "INSERT INTO ws_pin (name, tree, origin_delta, previous_delta, version)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        &[
            covalence_lib_sqlite::ToSql::to_sql(&(key)),
            covalence_lib_sqlite::ToSql::to_sql(&(receipt.tree.to_bytes())),
            covalence_lib_sqlite::ToSql::to_sql(
                &(receipt.origin.map(|overlay| overlay.delta.to_bytes())),
            ),
            covalence_lib_sqlite::ToSql::to_sql(
                &(receipt.previous.map(|overlay| overlay.delta.to_bytes())),
            ),
            covalence_lib_sqlite::ToSql::to_sql(&(receipt.version as i64)),
        ],
    )?;
    let updated = tx.execute_changed(
        "UPDATE ws_state SET previous = ?1, version = ?2 WHERE id = 1 AND version = ?3",
        (
            &(receipt.tree.to_bytes()),
            &(receipt.version as i64),
            &(receipt.previous_version as i64),
        ),
    )?;
    if updated != 1 {
        return Err(Error::Corrupt {
            reason: "the previous cursor moved while a cut was unfinished".into(),
        });
    }
    Ok(())
}

/// The result recorded for an edit-batch request: its body hash and the
/// revision it produced.
pub(crate) fn request(
    db: &Connection,
    request: &[u8; 16],
) -> Result<Option<(String, Vec<u8>, u64)>, Error> {
    Ok(db
        .prepare("SELECT kind, body, result FROM ws_request WHERE request = ?1")?
        .query_row_with((request.as_slice(),), |row| {
            Ok((
                row.column::<String>(0)?,
                row.column::<Vec<u8>>(1)?,
                row.column::<i64>(2)? as u64,
            ))
        })?)
}

pub(crate) fn insert_request(
    tx: &Connection,
    request: &[u8; 16],
    kind: &str,
    body: &[u8],
    result: u64,
) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO ws_request (request, kind, body, result) VALUES (?1, ?2, ?3, ?4)",
        (&(request.as_slice()), &(kind), &(body), &(result as i64)),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_journals_use_small_pages_and_existing_journals_keep_their_pages() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("new.sqlite");
        let old = dir.path().join("old.sqlite");
        {
            let db = Connection::open(&old).unwrap();
            db.execute_batch("PRAGMA page_size = 4096; CREATE TABLE marker (x INTEGER); INSERT INTO marker VALUES (7)").unwrap();
        }
        let page_size = |db: &Connection| {
            db.query_one_with("PRAGMA page_size", (), |row| row.column::<u32>(0))
                .unwrap()
        };
        assert_eq!(page_size(&open(&new).unwrap()), 1024);
        assert_eq!(page_size(&open(&new).unwrap()), 1024);
        let old = open(&old).unwrap();
        assert_eq!(page_size(&old), 4096);
        assert_eq!(
            old.query_one_with("SELECT x FROM marker", (), |row| row.column::<i32>(0))
                .unwrap(),
            7
        );
    }
}
