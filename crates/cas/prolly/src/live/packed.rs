use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    path::Path,
    sync::Mutex,
};

use covalence_lib_cid::{Bdasl, Blake3, Cid, Format};
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::{Connection, ResultCode, Transaction};

use crate::{
    LexiconLayout,
    node::{Node, decode},
};

use super::Error;

const MAX_DEPTH: u8 = 16;
// Delta records contain the depth, base digest, prefix length, suffix length,
// and the literal bytes between them. Full records are zero followed by bytes.
const HEADER: usize = 1 + 32 + 8 + 8;
const APP_ID: i64 = 0x4356504c;
const ROW_SCHEMA: &str = "(slot INTEGER PRIMARY KEY, cid BLOB NOT NULL UNIQUE,
                          anchor BLOB, record BLOB NOT NULL)";

/// Stored block sizes and read counters for a SQLite pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackStats {
    /// The number of unique stored blocks, including raw values.
    pub blocks: u64,
    /// The bytes in records, their CID digests and their similarity anchors.
    ///
    /// SQLite pages, indexes, metadata tables and journal files are extra.
    pub record_bytes: u64,
    /// The same byte count summed over new blocks inserted since open.
    ///
    /// Collection, repacking and duplicate puts are excluded.
    pub inserted_record_bytes: u64,
    /// Successful Prolly node reads indexed by the number of deltas traversed.
    ///
    /// Full nodes count at depth zero.
    pub reads_by_depth: [u64; MAX_DEPTH as usize + 1],
}

/// Physical movement in a completed SQLite repack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compaction {
    /// The number of blocks written at new SQLite row slots.
    pub moved_blocks: u64,
    /// The number of distinct delta bases written at new row slots.
    pub moved_bases: u64,
    /// The SQLite root page of the old blocks table.
    pub old_root_page: u64,
    /// The SQLite root page allocated for the replacement blocks table.
    pub new_root_page: u64,
}

pub(super) struct PendingBlock {
    pub(super) cid: Blake3,
    pub(super) bytes: Bytes,
    pub(super) node: bool,
}

pub(super) struct Pack {
    reader: Mutex<Reader>,
    writer: Mutex<Writer>,
    max_depth: u8,
    _lock: File,
}

struct Reader {
    db: Connection,
    reads_by_depth: [u64; MAX_DEPTH as usize + 1],
}

struct Writer {
    db: Connection,
    inserted_record_bytes: u64,
}

impl Pack {
    pub(super) fn open(path: &Path, max_depth: u8) -> Result<(Self, Option<Cid<Bdasl>>), Error> {
        if max_depth > MAX_DEPTH {
            return Err(Error::DeltaDepth {
                depth: max_depth,
                stored: None,
            });
        }
        OpenOptions::new().append(true).create(true).open(path)?;
        let path = fs::canonicalize(path)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".writer");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)?;
        lock.try_lock().map_err(std::io::Error::from)?;

        let db = Connection::open(&path)?;
        let app: i64 = db.query_one_with("PRAGMA application_id", (), |row| row.column(0))?;
        if app != APP_ID {
            let tables: i64 =
                db.query_one_with("SELECT count(*) FROM sqlite_schema", (), |r| r.column(0))?;
            if app != 0 || tables != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "file is not a Prolly byte map pack",
                )
                .into());
            }
        }
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL")?;
        if app == 0 {
            let tx = Transaction::deferred(&db)?;
            tx.execute_batch(&format!("PRAGMA application_id = {APP_ID}"))?;
            tx.execute_batch(&format!(
                "CREATE TABLE blocks {ROW_SCHEMA};
                 CREATE INDEX by_anchor ON blocks(anchor, slot);
                 CREATE TABLE settings (id INTEGER PRIMARY KEY CHECK(id = 1),
                                        max_depth INTEGER NOT NULL, head BLOB);"
            ))?;
            tx.execute(
                "INSERT INTO settings VALUES (1, ?1, NULL)",
                (i64::from(max_depth),),
            )?;
            tx.commit()?;
        }
        let (stored, root): (u8, Option<Vec<u8>>) = db.query_one_with(
            "SELECT max_depth, head FROM settings WHERE id = 1",
            (),
            |r| {
                let depth = u8::try_from(r.column::<i64>(0)?)
                    .map_err(|_| covalence_lib_sqlite::Error::new(ResultCode::MISMATCH))?;
                Ok((depth, r.column(1)?))
            },
        )?;
        if stored != max_depth {
            return Err(Error::DeltaDepth {
                depth: max_depth,
                stored: Some(stored),
            });
        }
        let root = root
            .map(|bytes| Cid::<Bdasl>::new(Format::DRISL_BLAKE3, &bytes))
            .transpose()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let reader = Connection::open_read_only(path)?;
        Ok((
            Self {
                reader: Mutex::new(Reader {
                    db: reader,
                    reads_by_depth: [0; MAX_DEPTH as usize + 1],
                }),
                writer: Mutex::new(Writer {
                    db,
                    inserted_record_bytes: 0,
                }),
                max_depth,
                _lock: lock,
            },
            root,
        ))
    }

    pub(super) fn get(&self, cid: &Cid) -> Result<Option<Bytes>, Error> {
        let node = cid.format() == Format::DRISL_BLAKE3;
        let Some(cid) = cid.raw_blake3() else {
            return Ok(None);
        };
        let mut reader = self.reader.lock().unwrap();
        // Every base comes from the same view, even if GC or a repack commits
        // between reading the target row and reading its base.
        let tx = Transaction::deferred(&reader.db)?;
        let block = resolve(&tx, cid, self.max_depth, None)?;
        tx.commit()?;
        Ok(block.map(|(bytes, depth)| {
            if node {
                reader.reads_by_depth[usize::from(depth)] += 1;
            }
            bytes
        }))
    }

    pub(super) fn commit(
        &self,
        blocks: Vec<PendingBlock>,
        head: Option<Cid<Bdasl>>,
    ) -> Result<(), Error> {
        let mut writer = self.writer.lock().unwrap();
        let tx = Transaction::deferred(&writer.db)?;
        let mut inserted_bytes = 0;
        for PendingBlock { cid, bytes, node } in blocks {
            if tx
                .query_row_with(
                    "SELECT 1 FROM blocks WHERE cid = ?1",
                    (cid.digest(),),
                    |_| Ok(()),
                )?
                .is_some()
            {
                continue;
            }
            let anchor = (node && self.max_depth > 0)
                .then(|| node_anchor(&bytes))
                .flatten();
            let delta = match anchor {
                Some(anchor) => choose_delta(&tx, cid, anchor, &bytes, self.max_depth)?,
                _ => None,
            };
            let record = delta.unwrap_or_else(|| full(&bytes));
            tx.execute(
                "INSERT INTO blocks(cid, anchor, record) VALUES (?1, ?2, ?3)",
                (cid.digest(), anchor.as_ref().map(Blake3::digest), &record),
            )?;
            inserted_bytes +=
                (cid.digest().len() + anchor.map_or(0, |a| a.digest().len()) + record.len()) as u64;
        }
        if let Some(head) = head {
            tx.execute(
                "UPDATE settings SET head = ?1 WHERE id = 1",
                (head.digest(),),
            )?;
        }
        tx.commit()?;
        writer.inserted_record_bytes += inserted_bytes;
        Ok(())
    }

    pub(super) fn retain(&self, keep: &HashSet<Blake3>) -> Result<usize, Error> {
        let writer = self.writer.lock().unwrap();
        let tx = Transaction::deferred(&writer.db)?;
        let mut bases = HashMap::new();
        tx.execute(
            "CREATE TEMP TABLE retained (cid BLOB PRIMARY KEY) WITHOUT ROWID",
            (),
        )?;
        {
            let mut get = tx.prepare("SELECT substr(record, 1, ?2) FROM blocks WHERE cid = ?1")?;
            let mut mark = tx.prepare("INSERT INTO retained VALUES (?1)")?;
            for &cid in keep {
                let record: Vec<u8> =
                    get.query_one_with((cid.digest(), HEADER as i64), |row| row.column(0))?;
                if let Record::Delta { base, .. } = parse(cid, &record, self.max_depth)? {
                    bases.insert(cid, base);
                }
                mark.execute((cid.digest(),))?;
            }
        }
        // Materialize every surviving descendant of a dead base. This also
        // keeps the remaining depth metadata exact, including after a fork.
        let mut materialized = Vec::new();
        for (&cid, &base) in &bases {
            let mut current = base;
            for _ in 0..self.max_depth {
                if !keep.contains(&current) {
                    let (bytes, _) = resolve(&tx, cid, self.max_depth, None)?
                        .ok_or_else(|| damaged(cid, "missing retained block"))?;
                    materialized.push((cid, full(&bytes)));
                    break;
                }
                let Some(&next) = bases.get(&current) else {
                    break;
                };
                current = next;
            }
        }
        for (cid, record) in materialized {
            tx.execute(
                "UPDATE blocks SET record = ?1 WHERE cid = ?2",
                (record, cid.digest()),
            )?;
        }
        tx.execute(
            "DELETE FROM blocks WHERE cid NOT IN (SELECT cid FROM retained)",
            (),
        )?;
        let removed = tx.changes() as usize;
        tx.execute("DROP TABLE retained", ())?;
        tx.commit()?;
        Ok(removed)
    }

    pub(super) fn stats(&self) -> Result<PackStats, Error> {
        let writer = self.writer.lock().unwrap();
        let (blocks, record_bytes): (i64, i64) = writer.db.query_one_with(
            "SELECT count(*), coalesce(sum(length(cid) + coalesce(length(anchor),0)
                                     + length(record)), 0) FROM blocks",
            (),
            |row| Ok((row.column(0)?, row.column(1)?)),
        )?;
        Ok(PackStats {
            blocks: blocks as u64,
            record_bytes: record_bytes as u64,
            inserted_record_bytes: writer.inserted_record_bytes,
            reads_by_depth: self.reader.lock().unwrap().reads_by_depth,
        })
    }

    pub(super) fn compact(&self) -> Result<Compaction, Error> {
        let writer = self.writer.lock().unwrap();
        let tx = Transaction::deferred(&writer.db)?;
        let old_root_page = table_page(&tx, "blocks")?;
        let moved_bases: i64 = tx.query_one_with(
            "SELECT count(DISTINCT substr(record, 2, 32)) FROM blocks
             WHERE substr(record, 1, 1) != x'00'",
            (),
            |row| row.column(0),
        )?;
        tx.execute(&format!("CREATE TABLE repacked {ROW_SCHEMA}"), ())?;
        let new_root_page = table_page(&tx, "repacked")?;
        tx.execute(
            "INSERT INTO repacked
             SELECT row_number() OVER (ORDER BY slot) + (SELECT max(slot) FROM blocks),
                    cid, anchor, record FROM blocks",
            (),
        )?;
        let moved_blocks = tx.changes();
        tx.execute_batch(
            "DROP TABLE blocks;
             ALTER TABLE repacked RENAME TO blocks;
             CREATE INDEX by_anchor ON blocks(anchor, slot);",
        )?;
        tx.commit()?;
        // The repack decision is atomic. Vacuum releases the old pages to disk.
        writer.db.execute_batch("VACUUM")?;
        // Report the new B-tree at the repack boundary, before vacuuming.
        Ok(Compaction {
            moved_blocks,
            moved_bases: moved_bases as u64,
            old_root_page,
            new_root_page,
        })
    }
}

fn table_page(db: &Connection, table: &str) -> Result<u64, Error> {
    Ok(db.query_one_with(
        "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
        (table,),
        |row| row.column::<i64>(0),
    )? as u64)
}

fn digest(bytes: &[u8]) -> Blake3 {
    Blake3::new(Format::BLAKE3, bytes).expect("record contains a 32-byte digest")
}

fn damaged(cid: Blake3, reason: &'static str) -> Error {
    Error::PackBlock { cid, reason }
}

enum Record<'a> {
    Full(&'a [u8]),
    Delta {
        depth: u8,
        base: Blake3,
        prefix: usize,
        suffix: usize,
        middle: &'a [u8],
    },
}

fn parse(cid: Blake3, bytes: &[u8], max_depth: u8) -> Result<Record<'_>, Error> {
    match bytes.split_first() {
        Some((&0, payload)) => Ok(Record::Full(payload)),
        Some((&depth, _)) if depth <= max_depth && bytes.len() >= HEADER => {
            let offset = |part: &[u8]| {
                usize::try_from(u64::from_le_bytes(part.try_into().unwrap()))
                    .map_err(|_| damaged(cid, "delta offset does not fit"))
            };
            Ok(Record::Delta {
                depth,
                base: digest(&bytes[1..33]),
                prefix: offset(&bytes[33..41])?,
                suffix: offset(&bytes[41..49])?,
                middle: &bytes[HEADER..],
            })
        }
        _ => Err(damaged(cid, "invalid record header or delta depth")),
    }
}

fn resolve(
    db: &Connection,
    cid: Blake3,
    max_depth: u8,
    expected_depth: Option<u8>,
) -> Result<Option<(Bytes, u8)>, Error> {
    let record: Option<Vec<u8>> = db
        .prepare("SELECT record FROM blocks WHERE cid = ?1")?
        .query_row_with((cid.digest(),), |row| row.column(0))?;
    let Some(record) = record else {
        return Ok(None);
    };
    let (bytes, depth): (Bytes, u8) = match parse(cid, &record, max_depth)? {
        Record::Full(bytes) if expected_depth.is_none_or(|n| n == 0) => {
            (Bytes::copy_from_slice(bytes), 0)
        }
        Record::Delta {
            depth,
            base,
            prefix,
            suffix,
            middle,
        } if expected_depth.is_none_or(|n| n == depth) => {
            let (base, _) = resolve(db, base, max_depth, Some(depth - 1))?
                .ok_or_else(|| damaged(cid, "delta base is missing"))?;
            if prefix > base.len() || suffix > base.len() - prefix {
                return Err(damaged(cid, "delta copy spans run outside its base"));
            }
            (
                [&base[..prefix], middle, &base[base.len() - suffix..]]
                    .concat()
                    .into(),
                depth,
            )
        }
        _ => return Err(damaged(cid, "delta base depth does not match")),
    };
    if Blake3::of(&bytes) != cid {
        return Err(damaged(cid, "reconstructed bytes fail BLAKE3 check"));
    }
    Ok(Some((bytes, depth)))
}

fn node_anchor(bytes: &[u8]) -> Option<Blake3> {
    // A stable leading key identifies likely predecessors. Branches use the
    // first two child keys to distinguish levels sharing the same first key.
    let node = decode::<LexiconLayout>(bytes)?;
    let anchor = match node {
        Node::Leaf(entries) => [&[0], &entries.first()?.0[..]].concat(),
        Node::Branch(children) => {
            let first = &children.first()?.key;
            let second = children.get(1).map_or(&[][..], |child| &child.key[..]);
            [
                &[1],
                &(first.len() as u64).to_le_bytes()[..],
                &first[..],
                second,
            ]
            .concat()
        }
    };
    Some(Blake3::of(&anchor))
}

fn choose_delta(
    db: &Connection,
    cid: Blake3,
    anchor: Blake3,
    bytes: &[u8],
    max_depth: u8,
) -> Result<Option<Vec<u8>>, Error> {
    if bytes.len() < HEADER {
        return Ok(None);
    }
    let candidate: Option<Vec<u8>> = db
        .prepare("SELECT cid FROM blocks WHERE anchor = ?1 ORDER BY slot DESC LIMIT 1")?
        .query_row_with((anchor.digest(),), |row| row.column(0))?;
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    let base = Blake3::new(Format::BLAKE3, &candidate)
        .map_err(|_| damaged(cid, "candidate base has an invalid digest"))?;
    let (previous, depth) = resolve(db, base, max_depth, None)?
        .ok_or_else(|| damaged(base, "candidate base is missing"))?;
    if depth == max_depth {
        return Ok(None);
    }
    let prefix = bytes
        .iter()
        .zip(&previous)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = bytes[prefix..]
        .iter()
        .rev()
        .zip(previous[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let middle = &bytes[prefix..bytes.len() - suffix];
    if HEADER + middle.len() > bytes.len() {
        return Ok(None);
    }
    let record = [
        &[depth + 1],
        &base.digest()[..],
        &(prefix as u64).to_le_bytes(),
        &(suffix as u64).to_le_bytes(),
        middle,
    ]
    .concat();
    Ok(Some(record))
}

fn full(bytes: &[u8]) -> Vec<u8> {
    [&[0], bytes].concat()
}
