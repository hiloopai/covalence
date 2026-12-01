//! Which fields are indexed, how they are tokenized, and projecting sources
//! onto them.

use std::{collections::BTreeMap, sync::Arc};

use covalence_lib_dasl::Value;

use crate::Error;

/// The most fields a schema can have.
pub const MAX_FIELDS: usize = 32;

/// FTS5's hidden columns, SQLite's rowid aliases, and the document ID column.
const RESERVED: [&str; 6] = ["rank", "rowid", "oid", "_rowid_", "search_text", "id"];

/// One of SQLite's built-in FTS5 tokenizers.
///
/// Both fold case and remove diacritics as SQLite's `unicode61` tokenizer
/// does with `remove_diacritics 2`. The tests check this, and Porter
/// stemming, only for the SQLite that `covalence-lib-sqlite` bundles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tokenizer {
    /// Words split at Unicode separators and punctuation: `Café` matches
    /// `cafe`.
    #[default]
    Unicode61,
    /// `Unicode61`, then English Porter stemming: `running` matches `run`.
    Porter,
}

impl Tokenizer {
    /// The FTS5 `tokenize` option, also stored in the index to check it.
    pub(crate) fn spec(self) -> &'static str {
        match self {
            Self::Unicode61 => "unicode61 remove_diacritics 2",
            Self::Porter => "porter unicode61 remove_diacritics 2",
        }
    }
}

/// The allowlist of text fields an index keeps, in column order, and its
/// tokenizer.
///
/// Only these fields are ever tokenized; everything else in a source is
/// dropped by [`Schema::project`]. A field name is 1 to 64 bytes of ASCII
/// lower-case letters, digits and `_`, starting with a letter, and is not
/// `rank`, `rowid`, `oid`, `_rowid_`, `search_text` or `id`. SQLite keywords
/// such as `from` are allowed.
///
/// ```
/// use covalence_sqlite_search::{Schema, Tokenizer};
///
/// let schema = Schema::new(["title", "body"])?.with_tokenizer(Tokenizer::Porter);
/// assert_eq!(schema.fields().collect::<Vec<_>>(), ["title", "body"]);
/// assert!(Schema::new(["Title"]).is_err());
/// assert!(Schema::new(["rank"]).is_err());
/// # Ok::<(), covalence_sqlite_search::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    fields: Arc<[String]>,
    tokenizer: Tokenizer,
}

impl Schema {
    /// A schema of these fields, in this order, with the default tokenizer.
    ///
    /// # Errors
    ///
    /// [`Error::Schema`] if there are no fields or more than [`MAX_FIELDS`],
    /// a name is repeated, or a name breaks the rules above.
    pub fn new<S: AsRef<str>>(fields: impl IntoIterator<Item = S>) -> Result<Self, Error> {
        let fields: Vec<String> = fields.into_iter().map(|f| f.as_ref().to_owned()).collect();
        if fields.is_empty() || fields.len() > MAX_FIELDS {
            return Err(Error::Schema {
                reason: format!("a schema has 1 to {MAX_FIELDS} fields"),
            });
        }
        for (i, field) in fields.iter().enumerate() {
            if !valid_name(field) {
                return Err(Error::Schema {
                    reason: format!("{field:?} is not a valid field name"),
                });
            }
            if fields[..i].contains(field) {
                return Err(Error::Schema {
                    reason: format!("{field:?} is repeated"),
                });
            }
        }
        Ok(Self {
            fields: fields.into(),
            tokenizer: Tokenizer::default(),
        })
    }

    /// This schema with another tokenizer.
    pub fn with_tokenizer(mut self, tokenizer: Tokenizer) -> Self {
        self.tokenizer = tokenizer;
        self
    }

    /// The field names, in column order.
    pub fn fields(&self) -> impl ExactSizeIterator<Item = &str> {
        self.fields.iter().map(String::as_str)
    }

    /// The tokenizer.
    pub fn tokenizer(&self) -> Tokenizer {
        self.tokenizer
    }

    pub(crate) fn position(&self, field: &str) -> Option<usize> {
        self.fields.iter().position(|f| f == field)
    }

    /// The text of the allowlisted fields of a DASL map.
    ///
    /// - Other keys are dropped unread, whatever they hold.
    /// - An allowlisted field that is absent or null is empty.
    /// - Text is used exactly as it is: no normalization before the
    ///   tokenizer.
    ///
    /// # Errors
    ///
    /// [`Error::Projection`] if `source` is not a map, or an allowlisted
    /// field holds anything other than a string or null.
    ///
    /// ```
    /// use std::collections::BTreeMap;
    ///
    /// use covalence_lib_dasl::Value;
    /// use covalence_sqlite_search::Schema;
    ///
    /// let schema = Schema::new(["title"])?;
    /// let source = Value::Map(BTreeMap::from([
    ///     ("title".into(), Value::String("Notes".into())),
    ///     ("secret".into(), Value::String("never indexed".into())),
    /// ]));
    /// let document = schema.project(&source)?;
    /// assert_eq!(document.text("title"), Some("Notes"));
    /// assert_eq!(document.text("secret"), None);
    ///
    /// let typed = Value::Map(BTreeMap::from([("title".into(), Value::Integer(1))]));
    /// assert!(schema.project(&typed).is_err());
    /// # Ok::<(), covalence_sqlite_search::Error>(())
    /// ```
    pub fn project(&self, source: &Value) -> Result<Document, Error> {
        let Value::Map(map) = source else {
            return Err(Error::Projection {
                reason: "the source is not a map".into(),
            });
        };
        self.collect(|field| match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(Error::Projection {
                reason: format!("field {field:?} is not a string or null"),
            }),
        })
    }

    /// A document from field names and text, for sources that are not DASL.
    ///
    /// Fields not given are empty. A field given twice keeps its last text.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownField`] for a name not in the schema.
    pub fn document<'a>(
        &self,
        fields: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Document, Error> {
        let mut given = BTreeMap::new();
        for (field, text) in fields {
            if self.position(field).is_none() {
                return Err(Error::UnknownField {
                    field: field.into(),
                });
            }
            given.insert(field, text);
        }
        self.collect(|field| Ok(given.get(field).map(|text| (*text).to_owned())))
    }

    fn collect(
        &self,
        mut text: impl FnMut(&str) -> Result<Option<String>, Error>,
    ) -> Result<Document, Error> {
        let texts = self
            .fields
            .iter()
            .map(|f| text(f))
            .collect::<Result<_, _>>()?;
        Ok(Document {
            fields: self.fields.clone(),
            texts,
        })
    }
}

fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        && !RESERVED.contains(&name)
}

/// Join validated field names as double-quoted SQL identifiers or FTS5 strings.
pub(crate) fn quoted_fields<'a>(fields: impl Iterator<Item = &'a str>, separator: &str) -> String {
    // Schema validation rules out embedded quotes.
    fields
        .map(|field| format!("\"{field}\""))
        .collect::<Vec<_>>()
        .join(separator)
}

/// The projected text of one source: one optional string for each field of
/// the schema that made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    fields: Arc<[String]>,
    texts: Vec<Option<String>>,
}

impl Document {
    /// The text of a field, or `None` if it is empty or not in the schema.
    pub fn text(&self, field: &str) -> Option<&str> {
        let i = self.fields.iter().position(|f| f == field)?;
        self.texts[i].as_deref()
    }

    pub(crate) fn fields(&self) -> &[String] {
        &self.fields
    }

    pub(crate) fn texts(&self) -> &[Option<String>] {
        &self.texts
    }
}
