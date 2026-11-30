use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use covalence_lib_cid::{Bdasl, Cid, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_sqlite::rusqlite::Transaction;
use covalence_lib_sqlite::rusqlite::{OpenFlags, params};
use covalence_lib_sqlite::{Connection, OptionalExtension};

use crate::disk::sqlite;
use crate::{Error, Evidence, ExportReceipt, Operation, Provider, Query, View, WalkLimits};

// "CVO1" identifies this experimental private physical format.
const APPLICATION_ID: i32 = 0x43564f31;

/// Counts from building one verified copy and its source omission report.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CopyReport {
    /// Distinct blocks in the supplied closure.
    pub blocks: usize,
    /// Total original payload bytes.
    pub original_bytes: usize,
    /// Total encoded payload bytes, excluding the index.
    pub encoded_bytes: usize,
    /// Number of blocks for which compression reduced payload bytes.
    pub compressed_blocks: usize,
    /// File length of the complete, indexed copy.
    pub file_bytes: u64,
    /// Source objects not copied because they were outside the supplied roots' closure.
    /// `None` means the inventory was unavailable, not that nothing was omitted.
    pub unreachable: Option<Unreachable>,
}

/// Inventory entries outside the supplied closure, which were not copied.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Unreachable {
    /// Total uncopied payload bytes, from source inventory metadata.
    pub bytes: usize,
    /// Uncopied source identities in CID order; the length is the object count.
    pub cids: Vec<Cid>,
}

/// A caller-owned inventory of the same source scope and stable snapshot as the copy.
///
/// The caller must be authorized to enumerate and report these identities and
/// sizes, and must supply every object in that scope. This is not a provider
/// listing operation. The copy checks entries it reaches against verified
/// lengths but cannot certify inventory completeness or verify omitted payloads.
pub struct SourceInventory<'a> {
    /// One entry per inventoried object, mapping its identity to its payload length.
    pub entries: &'a BTreeMap<Cid, usize>,
    /// Map a walked CID to its inventory identity, or `None` for an unsupported CID.
    ///
    /// Use `Some` for an inventory of exact CIDs. A store that indexes several
    /// names for the same physical block can use its canonical block identity.
    /// This mapping never changes the CIDs written to the archive.
    pub key_for: fn(Cid) -> Option<Cid>,
}

/// A read-only provider for a previously built offline copy.
///
/// Keep the file private and immutable. This is not a grant database. The
/// issuer still supplies a live authority, and reads verify every answer.
pub struct Archive(Mutex<Connection>);

impl Archive {
    /// Open an immutable, private copy produced by [`copy`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sqlite)?;
        db.execute_batch("PRAGMA trusted_schema=OFF;")
            .map_err(sqlite)?;
        let id: i32 = db
            .query_row("PRAGMA application_id", [], |r| r.get(0))
            .map_err(sqlite)?;
        if id != APPLICATION_ID {
            return Err(Error::Corrupt);
        }
        Ok(Self(Mutex::new(db)))
    }
    /// Load the embedded checked-export receipt and verify its trusted CID.
    pub fn receipt(&self, expected: Cid<Bdasl>) -> Result<ExportReceipt, Error> {
        let receipt = ExportReceipt::decode(&self.export_metadata("receipt")?)?;
        receipt.verify(expected)?;
        Ok(receipt)
    }

    /// Read the embedded extraction report as a DRISL value.
    ///
    /// Treat this as local metadata. The receipt CID authenticates the receipt bytes.
    pub fn extraction_report(&self) -> Result<Value, Error> {
        Value::decode(&self.export_metadata("report")?).map_err(|_| Error::Corrupt)
    }

    fn export_metadata(&self, column: &str) -> Result<Vec<u8>, Error> {
        let db = self.0.lock().map_err(|_| Error::Overloaded)?;
        let has_export: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='checked_export')",
            [], |row| row.get(0),
        ).map_err(sqlite)?;
        if !has_export {
            return Err(Error::Incomplete);
        }
        let sql = match column {
            "receipt" => "SELECT receipt FROM checked_export WHERE id=1",
            _ => "SELECT report FROM checked_export WHERE id=1",
        };
        db.query_row(sql, [], |row| row.get(0))
            .optional()
            .map_err(sqlite)?
            .ok_or(Error::Incomplete)
    }
}

impl Provider for Archive {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        let db = self.0.lock().map_err(|_| Error::Overloaded)?;
        let fact = read(&db, query.key(), query.max_bytes())?;
        Ok(fact.map(Evidence::Fact))
    }
}

fn read(db: &Connection, key: Cid, limit: usize) -> Result<Option<Fact>, Error> {
    let row = db.query_row(
        "SELECT raw_len, codec, length(payload), CASE WHEN raw_len <= ?1 AND length(payload) <= raw_len
         THEN payload END FROM blocks WHERE cid=?2",
        params![i64::try_from(limit).unwrap_or(i64::MAX), key.to_string()],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<Vec<u8>>>(3)?)),
    ).optional().map_err(sqlite)?;
    let Some((raw_len, codec, stored_len, payload)) = row else {
        return Ok(None);
    };
    let raw_len = usize::try_from(raw_len).map_err(|_| Error::Corrupt)?;
    if raw_len > limit {
        return Err(Error::Budget);
    }
    let payload = payload.ok_or(Error::Corrupt)?;
    let decoded = match codec {
        0 if stored_len as usize == raw_len => payload,
        1 if (stored_len as usize) < raw_len => {
            zstd::bulk::decompress(&payload, raw_len).map_err(|_| Error::Corrupt)?
        }
        _ => return Err(Error::Corrupt),
    };
    if decoded.len() != raw_len {
        return Err(Error::Corrupt);
    }
    Ok(Some(Fact::new(key, decoded.into())?))
}

/// Build and publish a checked standalone copy of the roots and their closure.
///
/// Pass the format's link decoder and use `is_cold` to select blocks for
/// bounded per-block zstd compression. Keep the raw encoding when smaller
/// or equal. Read each stored block back and compare bytes before publishing.
/// The walker bounds verified input bytes, distinct blocks, depth and links.
/// The caller must know that the decoder enumerates the complete closure.
/// Pass `None` for `inventory` if no complete authorized inventory is available.
/// A supplied inventory missing a walked identity or disagreeing with its
/// verified length prevents publication. Reporting scans the supplied inventory
/// once and does not read unreachable payloads or imply that they can be reclaimed.
///
/// Use a private destination on a filesystem that supports hard links. The
/// output path appears only once the checked file is complete and flushed,
/// and is never replaced. A killed process can leave a scratch file in the
/// same directory. The source is never updated or removed; this is not an
/// active-generation swap, pin protocol, or crash-durable pointer update.
pub fn copy<F>(
    source: &View,
    roots: &[Cid],
    limits: WalkLimits,
    inventory: Option<SourceInventory<'_>>,
    links: F,
    is_cold: impl FnMut(&Cid) -> bool,
    destination: impl AsRef<Path>,
) -> Result<CopyReport, Error>
where
    F: FnMut(&Fact, &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error>,
{
    write_copy(
        source.walk(roots, limits, links)?,
        inventory,
        is_cold,
        destination.as_ref(),
        None,
        |_, _| Ok(()),
    )
    .map(|(report, ())| report)
}

pub(crate) fn write_copy<I, T>(
    mut facts: I,
    inventory: Option<SourceInventory<'_>>,
    mut is_cold: impl FnMut(&Cid) -> bool,
    destination: &Path,
    work: Option<&crate::walk::Work>,
    finish: impl FnOnce(I, &Transaction<'_>) -> Result<T, Error>,
) -> Result<(CopyReport, T), Error>
where
    I: Iterator<Item = Result<Fact, Error>>,
{
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let working = tempfile::Builder::new()
        .prefix(".covalence-copy-")
        .tempfile_in(parent)?;
    let mut db = Connection::open(working.path()).map_err(sqlite)?;
    // The scratch file has no concurrent readers; only the checked commit is published.
    db.execute_batch("PRAGMA journal_mode=MEMORY; PRAGMA temp_store=MEMORY;")
        .map_err(sqlite)?;
    db.pragma_update(None, "application_id", APPLICATION_ID)
        .map_err(sqlite)?;
    db.execute_batch(
        "CREATE TABLE blocks(cid TEXT PRIMARY KEY, raw_len INTEGER NOT NULL,
        codec INTEGER NOT NULL, payload BLOB NOT NULL) WITHOUT ROWID;",
    )
    .map_err(sqlite)?;
    let tx = db.transaction().map_err(sqlite)?;
    let mut report = CopyReport::default();
    let mut covered = BTreeSet::new();
    let mut compressor = zstd::bulk::Compressor::new(3)?;
    for fact in facts.by_ref() {
        let fact = fact?;
        let key = fact.claim();
        let raw = fact.bytes().as_ref();
        if let Some(inventory) = &inventory {
            let identity = (inventory.key_for)(*key).ok_or(Error::Unsupported)?;
            let len = inventory.entries.get(&identity).ok_or(Error::Incomplete)?;
            if *len != raw.len() {
                return Err(Error::Corrupt);
            }
            covered.insert(identity);
        }
        let mut packed = Vec::new();
        if is_cold(key) && !raw.is_empty() {
            packed = compressor.compress(raw)?;
        }
        let (codec, payload) = if !packed.is_empty() && packed.len() < raw.len() {
            report.compressed_blocks += 1;
            (1, packed.as_slice())
        } else {
            (0, raw)
        };
        tx.execute(
            "INSERT INTO blocks VALUES (?, ?, ?, ?)",
            params![
                key.to_string(),
                i64::try_from(raw.len()).map_err(|_| Error::Budget)?,
                codec,
                payload
            ],
        )
        .map_err(sqlite)?;
        // The physical reader is also the verifier used before publication.
        if let Some(work) = work {
            work.charge()?;
        }
        let retained = read(&tx, *key, raw.len())?.ok_or(Error::Incomplete)?;
        if retained.bytes().as_ref() != raw {
            return Err(Error::Corrupt);
        }
        report.blocks += 1;
        report.original_bytes += raw.len();
        report.encoded_bytes += payload.len();
    }
    if let Some(inventory) = inventory {
        let mut omitted = Unreachable::default();
        for (&key, &len) in inventory.entries {
            if !covered.contains(&key) {
                omitted.cids.push(key);
                omitted.bytes = omitted.bytes.checked_add(len).ok_or(Error::Budget)?;
            }
        }
        report.unreachable = Some(omitted);
    }
    let metadata = finish(facts, &tx)?;
    tx.commit().map_err(sqlite)?;
    db.close().map_err(|(_, err)| sqlite(err))?;
    working.as_file().sync_all()?;
    report.file_bytes = working.as_file().metadata()?.len();
    fs::hard_link(working.path(), destination)?;
    Ok((report, metadata))
}
