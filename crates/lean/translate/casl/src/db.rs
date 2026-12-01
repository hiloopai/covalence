//! SQLite intermediate representation. Schema: `tools/casl-lean/schema.sql`.
//!
//! The emitter reads only from this database, following the knowledge-pipeline convention
//! (raw → JSON → SQLite → Lean; docs/KnowledgePipeline.md).

use covalence_lib_error::miette;
use std::path::Path;

use miette::{IntoDiagnostic, Result, WrapErr};
use rusqlite::Connection;

use crate::analysis::DevGraph;

/// The schema, applied to a fresh database.
pub const SCHEMA: &str = include_str!("../schema.sql");

/// Open (or create) a database and apply the schema if it is empty.
pub fn open(path: Option<&Path>) -> Result<Connection> {
    let conn = match path {
        Some(p) => Connection::open(p)
            .into_diagnostic()
            .wrap_err_with(|| format!("open {}", p.display()))?,
        None => Connection::open_in_memory().into_diagnostic()?,
    };
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .into_diagnostic()?;
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .into_diagnostic()?;
    if tables == 0 {
        conn.execute_batch(SCHEMA)
            .into_diagnostic()
            .wrap_err("apply schema")?;
    }
    Ok(conn)
}

/// Fill a fresh database from `vendor/hets-lib/` and its `manifest.json`: files, parses,
/// items (with coverage), and the development graph of the supported specifications.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn build(_conn: &Connection, _vendor: &Path) -> Result<()> {
    todo!("database build (docs/HetsImport.md)")
}

/// Store the development graph of one file.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn insert_dev_graph(_conn: &Connection, _path: &str, _graph: &DevGraph) -> Result<()> {
    todo!("insert development graph rows (docs/HetsImport.md)")
}

/// Read back the development graph of one file.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn load_dev_graph(_conn: &Connection, _path: &str) -> Result<DevGraph> {
    todo!("load development graph rows (docs/HetsImport.md)")
}
