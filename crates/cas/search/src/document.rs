use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use covalence_lib_data::Bytes;
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{Error, Query, error::input};

/// The longest field name or document ID, in bytes.
pub const MAX_NAME_BYTES: usize = 256;

/// The longest word or term value, in bytes.
pub const MAX_TERM_BYTES: usize = 32 * 1024;

/// The text fields of an index, fixed when it is created.
///
/// Only text is declared, because each text field keeps lengths and positions
/// for ranking. Terms and integers can use any name at any time.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub struct Schema {
    text: Vec<String>,
}

impl Schema {
    /// Declare text fields. Their order is part of the schema.
    ///
    /// Fails if a name is repeated or is not 1 to [`MAX_NAME_BYTES`] bytes
    /// without NUL.
    pub fn new<S: Into<String>>(text: impl IntoIterator<Item = S>) -> Result<Self, Error> {
        let schema = Self {
            text: text.into_iter().map(Into::into).collect(),
        };
        schema.check()?;
        Ok(schema)
    }

    /// The names of the text fields, in order.
    pub fn text(&self) -> &[String] {
        &self.text
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        let mut seen = BTreeSet::new();
        self.text.iter().try_for_each(|name| {
            check_name(name)?;
            seen.insert(name)
                .then_some(())
                .ok_or(input("a text field is declared twice"))
        })
    }

    pub(crate) fn check_field(&self, name: &str) -> Result<(), Error> {
        self.text
            .iter()
            .any(|field| field == name)
            .then_some(())
            .ok_or(input("unknown text field"))
    }
}

pub(crate) fn check_name(name: &str) -> Result<(), Error> {
    ((1..=MAX_NAME_BYTES).contains(&name.len()) && !name.contains('\0'))
        .then_some(())
        .ok_or(input("a field name has 1 to 256 bytes and no NUL"))
}

pub(crate) fn check_term(value: &str) -> Result<(), Error> {
    (value.len() <= MAX_TERM_BYTES)
        .then_some(())
        .ok_or(input("a word or term has at most 32768 bytes"))
}

/// The caller's name for a document: 1 to [`MAX_NAME_BYTES`] bytes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocId(Bytes);

impl DocId {
    /// Use these bytes as an ID.
    pub fn new(bytes: impl Into<Bytes>) -> Result<Self, Error> {
        let bytes = bytes.into();
        if (1..=MAX_NAME_BYTES).contains(&bytes.len()) {
            Ok(Self(bytes))
        } else {
            Err(input("a document ID has 1 to 256 bytes"))
        }
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for DocId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DocId({})", self.0.escape_ascii())
    }
}

/// A word and its place in a text field.
///
/// The caller splits and normalizes text. Words that can stand for each other,
/// such as `readFile` and `read`, can share a position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    /// The word, matched exactly.
    pub text: String,
    /// Its place. Phrases match words at consecutive positions.
    pub position: u32,
}

/// Number words from zero.
pub fn words<S: Into<String>>(words: impl IntoIterator<Item = S>) -> Vec<Token> {
    (0..)
        .zip(words)
        .map(|(position, text)| Token {
            text: text.into(),
            position,
        })
        .collect()
}

/// What can be found, and what a hit returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    /// Its name. An index has at most one document with each ID.
    pub id: DocId,
    /// Words to rank by, under declared text fields. Positions must not decrease.
    pub text: BTreeMap<String, Vec<Token>>,
    /// Exact `(name, value)` pairs to filter by. A name can have many values.
    pub terms: BTreeSet<(String, String)>,
    /// `(name, value)` pairs to filter by range and sort by. A name can have many values.
    pub ints: BTreeSet<(String, i64)>,
    /// Bytes that a hit returns. The index does not read them, or follow links in them.
    pub payload: Bytes,
}

impl Document {
    /// A document with an ID and nothing to find it by.
    pub fn new(id: DocId) -> Self {
        Self {
            id,
            text: BTreeMap::new(),
            terms: BTreeSet::new(),
            ints: BTreeSet::new(),
            payload: Bytes::new(),
        }
    }

    fn check(&self, schema: &Schema) -> Result<(), Error> {
        for (field, tokens) in &self.text {
            schema.check_field(field)?;
            if !tokens.is_sorted_by_key(|token| token.position) {
                return Err(input("token positions decrease"));
            }
            tokens
                .iter()
                .try_for_each(|token| check_term(&token.text))?;
        }
        for (name, value) in &self.terms {
            check_name(name)?;
            check_term(value)?;
        }
        self.ints.iter().try_for_each(|(name, _)| check_name(name))
    }
}

/// One atomic change to an index: deletes, then adds.
#[derive(Clone, Debug, Default)]
pub struct Batch {
    /// Remove every document that matches any of these.
    pub delete: Vec<Query>,
    /// Add these, each replacing any document with its ID. Deletes do not apply to them.
    pub add: Vec<Document>,
}

impl Batch {
    /// Check the batch and return the query for every document that it removes.
    pub(crate) fn doomed(&self, schema: &Schema) -> Result<Query, Error> {
        let mut ids = BTreeSet::new();
        for document in &self.add {
            document.check(schema)?;
            if !ids.insert(&document.id) {
                return Err(input("a batch adds one ID twice"));
            }
        }
        self.delete
            .iter()
            .try_for_each(|query| query.check(schema))?;
        let ids = ids.into_iter().cloned().map(Query::Id);
        Ok(Query::Any(self.delete.iter().cloned().chain(ids).collect()))
    }
}
