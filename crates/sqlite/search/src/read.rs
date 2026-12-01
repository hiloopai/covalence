//! Reading an index's tables, shared by live indexes and snapshots.

use covalence_lib_cid::Cid;
use covalence_lib_sqlite::{Connection, ValueRef};

use crate::{Checkpoint, DocId, Entry, Error, Hit, Schema, schema::quoted_fields};

/// The layout of the tables, stored in each index and checked on open.
pub(crate) const FORMAT: &str = "vc.cov.sqlite-search.v1";

/// A full-text query.
///
/// ```
/// use covalence_sqlite_search::Query;
///
/// // Each word must match; FTS5 operators in it are only text.
/// let query = Query::words("care OR feeding");
/// // FTS5 query syntax, for callers that trust its source.
/// let raw = Query::raw("care NEAR feeding");
/// // Either, matched only in some fields.
/// let titled = Query::words("care").in_fields(["title"]);
/// # let _ = (query, raw, titled);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    expression: String,
    fields: Vec<String>,
}

impl Query {
    /// Documents that contain every whitespace-separated word of `text`.
    ///
    /// Each word is quoted as an FTS5 string, so `OR`, `*`, `:` or `"` in it
    /// are not operators. A word that the tokenizer splits, such as
    /// `well-known`, matches as a phrase. SQLite's FTS5 ignores a word with
    /// no tokens, such as `!!!`; text with no tokens at all matches nothing.
    pub fn words(text: &str) -> Self {
        let words: Vec<String> = text
            .split_whitespace()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect();
        Self::raw(words.join(" "))
    }

    /// Documents that match an expression in
    /// [FTS5 query syntax](https://www.sqlite.org/fts5.html#full_text_query_syntax).
    ///
    /// Use raw syntax only from a trusted source, even with [`Self::in_fields`].
    /// A malformed expression fails the search with [`Error::Sqlite`].
    pub fn raw(expression: impl Into<String>) -> Self {
        Self {
            expression: expression.into(),
            fields: Vec::new(),
        }
    }

    /// Add an FTS5 column filter to this query.
    ///
    /// An empty field list leaves the query unrestricted. For a nonempty
    /// query, searching checks the field names against the schema. Use
    /// [`Self::words`] with untrusted text so it cannot change the filter.
    pub fn in_fields<S: AsRef<str>>(mut self, fields: impl IntoIterator<Item = S>) -> Self {
        self.fields = fields.into_iter().map(|f| f.as_ref().to_owned()).collect();
        self
    }

    fn to_match(&self, schema: &Schema) -> Result<Option<String>, Error> {
        if self.expression.trim().is_empty() {
            return Ok(None);
        }
        if self.fields.is_empty() {
            return Ok(Some(self.expression.clone()));
        }
        for field in &self.fields {
            if schema.position(field).is_none() {
                return Err(Error::UnknownField {
                    field: field.clone(),
                });
            }
        }
        Ok(Some(format!(
            "{{{}}} : ({})",
            quoted_fields(self.fields.iter().map(String::as_str), " "),
            self.expression
        )))
    }
}

/// Check the search object names and stored format, fields and tokenizer.
pub(crate) fn check_layout(connection: &Connection, schema: &Schema) -> Result<(), Error> {
    let tables = connection.query_one_with(
        "SELECT count(*) FROM sqlite_schema
         WHERE name IN ('search_meta', 'search_documents', 'search_text')",
        (),
        |row| row.column::<i64>(0),
    )?;
    if tables != 3 {
        return Err(Error::Layout {
            reason: "it lacks the search tables".into(),
        });
    }
    let row = connection.query_row_with(
        "SELECT format, fields, tokenizer FROM search_meta WHERE one = 1",
        (),
        |row| {
            Ok((
                row.column::<String>(0)?,
                row.column::<String>(1)?,
                row.column::<String>(2)?,
            ))
        },
    );
    let Some((format, fields, tokenizer)) = row? else {
        return Err(Error::Layout {
            reason: "it has no search_meta row".into(),
        });
    };
    if format != FORMAT {
        return Err(Error::Layout {
            reason: format!("its format is {format:?}, not {FORMAT:?}"),
        });
    }
    let expected = field_list(schema);
    if fields != expected {
        return Err(Error::Layout {
            reason: format!("its fields are {fields:?}, not {expected:?}"),
        });
    }
    if tokenizer != schema.tokenizer().spec() {
        return Err(Error::Layout {
            reason: format!("its tokenizer is {tokenizer:?}"),
        });
    }
    Ok(())
}

pub(crate) fn field_list(schema: &Schema) -> String {
    schema.fields().collect::<Vec<_>>().join(" ")
}

pub(crate) fn checkpoint(connection: &Connection) -> Result<Option<Checkpoint>, Error> {
    let row = connection.query_one_with(
        "SELECT checkpoint_seq, checkpoint_source FROM search_meta WHERE one = 1",
        (),
        |row| {
            Ok((
                row.column::<Option<u64>>(0)?,
                row.column::<Option<Vec<u8>>>(1)?,
            ))
        },
    )?;
    match row {
        (None, None) => Ok(None),
        (Some(seq), Some(source)) => Ok(Some(Checkpoint {
            seq,
            source: cid(&source)?,
        })),
        _ => Err(Error::Layout {
            reason: "its checkpoint is half set".into(),
        }),
    }
}

/// A document's row: its rowid and entry.
pub(crate) fn entry(connection: &Connection, id: &DocId) -> Result<Option<(i64, Entry)>, Error> {
    let row = connection.query_row_with(
        "SELECT rowid, seq, source FROM search_documents WHERE id = ?1",
        (id.as_bytes(),),
        |row| {
            Ok((
                row.column::<i64>(0)?,
                row.column::<u64>(1)?,
                row.column::<Option<Vec<u8>>>(2)?,
            ))
        },
    )?;
    let Some((rowid, seq, source)) = row else {
        return Ok(None);
    };
    let entry = match source {
        Some(source) => Entry::Live {
            seq,
            source: cid(&source)?,
        },
        None => Entry::Deleted { seq },
    };
    Ok(Some((rowid, entry)))
}

pub(crate) fn search(
    connection: &Connection,
    schema: &Schema,
    query: &Query,
    limit: usize,
) -> Result<Vec<Hit>, Error> {
    let Some(expression) = query.to_match(schema)? else {
        return Ok(Vec::new());
    };
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    // bm25 ranks smaller first; ties fall back to ID bytes, so the order
    // does not depend on rowids.
    let mut statement = connection.prepare(
        "SELECT d.id, d.seq, d.source FROM search_text
         JOIN search_documents AS d ON d.rowid = search_text.rowid
         WHERE search_text MATCH ?1 AND d.source IS NOT NULL
         ORDER BY bm25(search_text), d.id LIMIT ?2",
    )?;
    let params = [ValueRef::Text(&expression), ValueRef::Integer(limit)];
    let rows = statement
        .rows(&params)?
        .map(|row| {
            Ok((
                row.column::<Vec<u8>>(0)?,
                row.column::<u64>(1)?,
                row.column::<Vec<u8>>(2)?,
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(id, seq, source)| {
            Ok(Hit {
                id: DocId::new(id).map_err(|_| Error::Layout {
                    reason: "a document ID is out of range".into(),
                })?,
                seq,
                source: cid(&source)?,
            })
        })
        .collect()
}

fn cid(bytes: &[u8]) -> Result<Cid, Error> {
    Cid::from_bytes(bytes).map_err(|_| Error::Layout {
        reason: "a stored CID is malformed".into(),
    })
}
