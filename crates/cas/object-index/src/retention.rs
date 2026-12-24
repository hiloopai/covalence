use std::collections::HashSet;

use covalence_lib_cid::Fact;
use covalence_lib_sqlite::{Connection, Transaction};

use super::*;

/// A failure in the local domain's retention authority.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum RetainError {
    /// The local database operation failed.
    #[snafu(context(false), display("{source}"))]
    Sqlite {
        /// The database error.
        source: covalence_lib_sqlite::Error,
    },
    /// The closure has an invalid record, missing block, or exceeded budget.
    #[snafu(context(false), display("{source}"))]
    Index {
        /// The closure walk error.
        source: Error,
    },
    /// The operating system could not generate a domain identity.
    #[snafu(display("unable to generate domain identity"))]
    Entropy,
    /// SQLite could not enable its write-ahead log for the authority.
    #[snafu(display("domain database requires write-ahead logging"))]
    WalUnavailable,
    /// The authority could not find a snapshot claim with the given name.
    #[snafu(display("unknown snapshot claim"))]
    UnknownSnapshot,
    /// The authority has exhausted its number or generation space.
    #[snafu(display("domain number or publication generation space exhausted"))]
    Exhausted,
    /// The claim name is assigned to a different root or was released.
    #[snafu(display("claim name is already assigned or was released"))]
    ClaimConflict,
    /// The request identifier is already assigned to another publication.
    #[snafu(display("publication request identifier was reused with different inputs"))]
    RequestConflict,
    /// The heads table failed, or the head's name is empty or over 256 bytes.
    #[snafu(display("{source}"))]
    Refs {
        /// The error of the refs in the domain database.
        source: covalence_cas_refs::Error,
    },
    /// The expected generation does not match the current generation.
    #[snafu(display("publication generation changed"))]
    StaleGeneration,
    /// The database has no complete retained closure for that root.
    #[snafu(display("no complete retained closure for {root}"))]
    Incomplete {
        /// The requested root.
        root: Cid<Bdasl>,
    },
    /// There were candidate copies of a block, but none matched its CID.
    #[snafu(display("no candidate copy matches {cid}"))]
    Corrupt {
        /// The block being verified.
        cid: Cid,
    },
}

impl From<covalence_cas_refs::Error> for RetainError {
    fn from(source: covalence_cas_refs::Error) -> Self {
        match source {
            covalence_cas_refs::Error::Conflict { .. } => Self::StaleGeneration,
            covalence_cas_refs::Error::Exhausted => Self::Exhausted,
            source => Self::Refs { source },
        }
    }
}

pub(super) fn init(db: &Connection) -> Result<(), RetainError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS arena_copy (
            block BLOB NOT NULL,
            location TEXT NOT NULL,
            data BLOB NOT NULL,
            PRIMARY KEY (block, location)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS arena_closure (
            root BLOB NOT NULL,
            block BLOB NOT NULL,
            PRIMARY KEY (root, block)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS arena_closure_by_block ON arena_closure (block, root);
         CREATE TABLE IF NOT EXISTS arena_claim (
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            root BLOB NOT NULL,
            PRIMARY KEY (kind, name)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS arena_claim_by_root ON arena_claim (root);",
    )?;
    Ok(())
}

pub(super) fn copy(
    tx: &Transaction<'_>,
    source: &dyn Cas,
    root: Cid<Bdasl>,
    limits: Limits,
    location: &str,
    mut checkpoint: impl FnMut(),
) -> Result<(), RetainError> {
    let root_key = root.to_bytes();
    let mut seen = HashSet::from([root]);
    let mut pending = vec![root];
    let mut remaining = limits.bytes;
    let mut store = tx.prepare(
        "INSERT INTO arena_copy (block, location, data) VALUES (?1, ?2, ?3)
         ON CONFLICT (block, location) DO UPDATE SET data = excluded.data",
    )?;
    let mut record = tx.prepare("INSERT OR IGNORE INTO arena_closure VALUES (?1, ?2)")?;

    while let Some(cid) = pending.pop() {
        if seen.len() as u64 > limits.blocks {
            return Err(Error::AdmissionBudget.into());
        }
        if !crate::is_content_format(cid.format()) {
            return Err(Error::InvalidRecord.into());
        }
        let key = cid.into();
        let size = source
            .size(&key)
            .map_err(Error::from)?
            .ok_or(Error::MissingBlock { cid })?;
        remaining = remaining.checked_sub(size).ok_or(Error::AdmissionBudget)?;
        let fact = source
            .get_fact(&key)
            .map_err(Error::from)?
            .ok_or(Error::MissingBlock { cid })?;
        if fact.bytes().len() as u64 != size {
            return Err(Error::InvalidRecord.into());
        }
        if cid.codec() == covalence_lib_cid::Codec::Drisl.code() {
            for edge in Value::from_fact(&fact).map_err(Error::from)?.links() {
                if seen.insert(edge) {
                    if seen.len() as u64 > limits.blocks {
                        return Err(Error::AdmissionBudget.into());
                    }
                    pending.push(edge);
                }
            }
        }
        let block = cid.to_bytes();
        checkpoint();
        store.execute((&(block), &(location), &(fact.bytes().as_ref())))?;
        checkpoint();
        record.execute((&(root_key), &(block)))?;
        checkpoint();
    }
    Ok(())
}

pub(super) fn claim_root(
    db: &Connection,
    kind: &str,
    name: &str,
) -> Result<Option<Cid<Bdasl>>, RetainError> {
    let root = db
        .prepare("SELECT root FROM arena_claim WHERE kind = ?1 AND name = ?2")?
        .query_row_with((&(kind), &(name)), |row| row.column::<Vec<u8>>(0))?;
    root.map(|bytes| Cid::from_bytes(&bytes).map_err(|_| Error::InvalidRecord.into()))
        .transpose()
}

pub(super) fn add_claim(
    tx: &Transaction<'_>,
    kind: &str,
    name: &str,
    root: Cid<Bdasl>,
) -> Result<(), RetainError> {
    if claim_root(tx, kind, name)?.is_some_and(|existing| existing != root) {
        return Err(RetainError::ClaimConflict);
    }
    let root_key = root.to_bytes();
    let mut blocks = tx.prepare("SELECT block FROM arena_closure WHERE root = ?1")?;
    let mut blocks = blocks.rows((&root_key,))?;
    let mut has_root = false;
    while let Some(mut row) = blocks.next()? {
        let key = row.column::<Vec<u8>>(0)?;
        let cid = Cid::from_bytes(&key).map_err(|_| Error::InvalidRecord)?;
        if read(tx, &cid)?.is_none() {
            return Err(RetainError::Incomplete { root });
        }
        has_root |= key == root_key;
    }
    if !has_root {
        return Err(RetainError::Incomplete { root });
    }
    tx.prepare("INSERT OR IGNORE INTO arena_claim VALUES (?1, ?2, ?3)")?
        .execute((&(kind), &(name), &(root_key)))?;
    Ok(())
}

pub(super) fn release(tx: &Transaction<'_>, kind: &str, name: &str) -> Result<bool, RetainError> {
    Ok(tx.execute_changed(
        "DELETE FROM arena_claim WHERE kind = ?1 AND name = ?2",
        (kind, name),
    )? != 0)
}

pub(super) fn collect(
    tx: &Transaction<'_>,
    cid: Cid<Bdasl>,
    location: &str,
    mut checkpoint: impl FnMut(),
) -> Result<bool, RetainError> {
    let block = cid.to_bytes();
    let present: bool = tx.query_one_with(
        "SELECT EXISTS (SELECT 1 FROM arena_copy WHERE block = ?1 AND location = ?2)",
        (&(block), &(location)),
        |row| row.column(0),
    )?;
    if !present {
        return Ok(false);
    }
    let guarded: bool = tx.query_one_with(
        "SELECT EXISTS (
            SELECT 1 FROM arena_closure JOIN arena_claim USING (root) WHERE block = ?1
         )",
        (&block,),
        |row| row.column(0),
    )?;
    let has_verified_alternative = match verified_copy(tx, &cid.into(), Some(location)) {
        Ok(copy) => copy.is_some(),
        Err(RetainError::Corrupt { .. }) => false,
        Err(error) => return Err(error),
    };
    if guarded && !has_verified_alternative {
        return Ok(false);
    }
    checkpoint();
    if !has_verified_alternative {
        // A missing member invalidates the whole manifest. Otherwise later
        // callers could claim the shortened closure after reclamation.
        tx.execute(
            "DELETE FROM arena_closure WHERE root IN (
                SELECT root FROM arena_closure WHERE block = ?1
             )",
            (&block,),
        )?;
        checkpoint();
    }
    tx.execute(
        "DELETE FROM arena_copy WHERE block = ?1 AND location = ?2",
        (&(block), &(location)),
    )?;
    checkpoint();
    Ok(true)
}

pub(super) fn has_copy(
    db: &Connection,
    cid: Cid<Bdasl>,
    location: &str,
) -> Result<bool, RetainError> {
    let block = cid.to_bytes();
    let data = db
        .prepare("SELECT data FROM arena_copy WHERE block = ?1 AND location = ?2")?
        .query_row_with((&(block), &(location)), |row| row.column::<Vec<u8>>(0))?;
    let cid = cid.into();
    data.map(|data| {
        Fact::new(cid, data.into())
            .map(|_| true)
            .map_err(|_| RetainError::Corrupt { cid })
    })
    .transpose()
    .map(|present| present.unwrap_or_default())
}

pub(super) fn read(db: &Connection, cid: &Cid) -> Result<Option<Bytes>, RetainError> {
    verified_copy(db, cid, None)
}

pub(super) fn read_retained(
    db: &Connection,
    root: Cid<Bdasl>,
    cid: &Cid,
) -> Result<Option<Bytes>, RetainError> {
    let member: bool = db
        .prepare("SELECT EXISTS (SELECT 1 FROM arena_closure WHERE root = ?1 AND block = ?2)")?
        .query_one_with((&(root.to_bytes()), &(cid.to_bytes())), |row| row.column(0))?;
    if member {
        return read(db, cid);
    }
    Ok(None)
}

fn verified_copy(
    db: &Connection,
    cid: &Cid,
    exclude: Option<&str>,
) -> Result<Option<Bytes>, RetainError> {
    let mut select = db.prepare(
        "SELECT data FROM arena_copy WHERE block = ?1 AND (?2 IS NULL OR location <> ?2)",
    )?;
    let mut copies = select.rows((&(cid.to_bytes()), &(exclude)))?;
    let mut corrupt = false;
    while let Some(mut row) = copies.next()? {
        let data: Vec<u8> = row.column(0)?;
        if let Ok(fact) = Fact::new(*cid, data.into()) {
            return Ok(Some(fact.bytes().clone()));
        }
        corrupt = true;
    }
    if corrupt {
        return Err(RetainError::Corrupt { cid: *cid });
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use covalence_cas_memory::MemoryCas;

    use super::*;

    const LIMITS: Limits = Limits {
        blocks: 10,
        bytes: 1000,
        rows: 0,
    };

    #[test]
    fn corrupt_alternative_does_not_authorize_deletion() -> Result<(), covalence_lib_error::BoxError>
    {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        let source = MemoryCas::default();
        let root = store(&source, &Value::Null)?;
        let tx = Transaction::deferred(&db)?;
        copy(&tx, &source, root, LIMITS, "primary", || {})?;
        copy(&tx, &source, root, LIMITS, "alternate", || {})?;
        add_claim(&tx, "backup", "root", root)?;
        tx.execute(
            "UPDATE arena_copy SET data = x'00' WHERE block = ?1 AND location = 'alternate'",
            (root.to_bytes(),),
        )?;
        assert!(!collect(&tx, root, "primary", || {})?);
        assert!(has_copy(&tx, root, "primary")?);

        copy(&tx, &source, root, LIMITS, "alternate", || {})?;
        assert!(collect(&tx, root, "primary", || {})?);
        assert!(read_retained(&tx, root, &root.into())?.is_some());
        assert!(!collect(&tx, root, "alternate", || {})?);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn reclaiming_a_child_invalidates_every_unclaimed_manifest()
    -> Result<(), covalence_lib_error::BoxError> {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        let source = MemoryCas::default();
        let child = store(&source, &Value::Null)?;
        let left = store(&source, &Value::Link(child))?;
        let right = store(&source, &Value::List(vec![Value::Link(child)]))?;
        let tx = Transaction::deferred(&db)?;
        for root in [left, right] {
            copy(&tx, &source, root, LIMITS, "primary", || {})?;
        }
        assert!(collect(&tx, child, "primary", || {})?);
        for root in [left, right] {
            assert!(has_copy(&tx, root, "primary")?);
            assert!(matches!(
                add_claim(&tx, "snapshot", "root", root),
                Err(RetainError::Incomplete { root: missing }) if missing == root
            ));
        }

        copy(&tx, &source, left, LIMITS, "primary", || {})?;
        add_claim(&tx, "snapshot", "root", left)?;
        assert!(read_retained(&tx, left, &child.into())?.is_some());
        assert!(read_retained(&tx, left, &right.into())?.is_none());
        assert!(!collect(&tx, child, "primary", || {})?);
        tx.commit()?;
        Ok(())
    }
}
