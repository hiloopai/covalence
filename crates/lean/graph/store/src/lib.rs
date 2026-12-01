#![deny(missing_docs)]
//! Storage for lean-graph: where facts come from ([`source`]: `.olean`
//! files found by [`scan`], or JSON facts files), content IDs ([`keys`]),
//! the facts cache ([`cache`]), the SQLite database ([`db`]: schema,
//! incremental update, graph loading, analysis results) and projects at a
//! commit ([`project`]).
//!
//! The pipeline is discover (content CIDs) → cache lookup → extract the
//! missing modules (in parallel) → measure sources → `db::update`, which
//! rewrites only the modules whose facts key changed.

pub mod cache;
pub mod db;
pub mod keys;
pub mod pipeline;
pub mod project;
pub mod scan;
pub mod source;

pub use db::Db;

/// Failures from semantic extraction, caching and graph persistence.
#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// SQLite rejected an operation.
    #[snafu(context(false), display("{source}"))]
    Sqlite {
        #[doc = "The underlying error."]
        source: rusqlite::Error,
    },
    /// The semantic object-file reader rejected a module.
    #[snafu(context(false), display("{source}"))]
    Olean {
        #[doc = "The underlying error."]
        source: olean::schema::Error,
    },
    /// Reading or writing a project file failed.
    #[snafu(display("{path:?}: {source}"))]
    Io {
        #[doc = "The path of the input or output file."]
        path: std::path::PathBuf,
        #[doc = "The underlying error."]
        source: std::io::Error,
    },
    /// A cached entry could not be decoded.
    #[snafu(display("cache entry {key}: {why}"))]
    Cache {
        #[doc = "The key recorded for this value."]
        key: String,
        #[doc = "The reason this value was rejected."]
        why: String,
    },
    /// A project or analysis operation could not be completed.
    #[snafu(display("{message}"))]
    Other {
        #[doc = "The message recorded for this value."]
        message: String,
    },
}
impl Error {
    /// Describe a project operation that could not be completed.
    pub fn other(message: String) -> Self {
        Self::Other { message }
    }
}

#[doc = "The result representation."]
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Lowercase hex of bytes.
pub fn hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}
