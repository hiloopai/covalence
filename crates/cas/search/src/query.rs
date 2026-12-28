use std::ops::Bound;

use covalence_lib_data::Bytes;

use crate::{
    DocId, Error, Schema,
    document::{check_name, check_term},
    error::input,
};

/// Which documents match, and how well.
///
/// A query is a set of documents. [`Query::Word`] and [`Query::Phrase`] score
/// by [BM25](https://en.wikipedia.org/wiki/Okapi_BM25) with `k1` 1.2 and `b` 0.75,
/// counting over the whole index. [`Query::WordPrefix`] scores 1. Everything
/// else scores 0. Use [`Query::Boost`] to weigh fields or words.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Query {
    /// The document with this ID.
    Id(DocId),
    /// Documents with this exact term.
    Term {
        /// The term's name.
        name: String,
        /// The whole value.
        value: String,
    },
    /// Documents with a term that starts this way.
    TermPrefix {
        /// The term's name.
        name: String,
        /// The start of the value.
        prefix: String,
    },
    /// Documents with this word.
    Word {
        /// A declared text field.
        field: String,
        /// The word, normalized as the documents' words were.
        word: String,
    },
    /// Documents with a word that starts this way.
    WordPrefix {
        /// A declared text field.
        field: String,
        /// The start of the word.
        prefix: String,
    },
    /// Documents with these words at consecutive positions.
    Phrase {
        /// A declared text field.
        field: String,
        /// At least one word.
        words: Vec<String>,
    },
    /// Documents with an integer in this range.
    Int {
        /// The integer's name.
        name: String,
        /// The lowest and highest values.
        range: (Bound<i64>, Bound<i64>),
    },
    /// Documents that match every query. An empty list matches every document. Scores add.
    All(Vec<Query>),
    /// Documents that match some query. An empty list matches nothing. Scores add.
    Any(Vec<Query>),
    /// Documents that do not match.
    Not(Box<Query>),
    /// The same documents, with their scores multiplied by a positive number.
    Boost(Box<Query>, f32),
}

impl Query {
    pub(crate) fn check(&self, schema: &Schema) -> Result<(), Error> {
        match self {
            Self::Id(_) => Ok(()),
            Self::Term { name, value }
            | Self::TermPrefix {
                name,
                prefix: value,
            } => {
                check_name(name)?;
                check_term(value)
            }
            Self::Word { field, word }
            | Self::WordPrefix {
                field,
                prefix: word,
            } => {
                schema.check_field(field)?;
                check_term(word)
            }
            Self::Phrase { field, words } => {
                schema.check_field(field)?;
                if words.is_empty() {
                    return Err(input("a phrase needs a word"));
                }
                words.iter().try_for_each(|word| check_term(word))
            }
            Self::Int { name, .. } => check_name(name),
            Self::All(queries) | Self::Any(queries) => {
                queries.iter().try_for_each(|query| query.check(schema))
            }
            Self::Not(query) => query.check(schema),
            Self::Boost(query, factor) => {
                if !(factor.is_finite() && *factor > 0.0) {
                    return Err(input("a boost is a positive number"));
                }
                query.check(schema)
            }
        }
    }
}

/// One key to sort hits by. Hits that are still equal sort by ascending ID.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Sort {
    /// The best score first.
    Score,
    /// The document's smallest integer of this name, smallest first. Documents without one are last.
    Asc(String),
    /// The document's largest integer of this name, largest first. Documents without one are last.
    Desc(String),
}

/// The value of one [`Sort`] for a hit.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Key {
    /// For [`Sort::Score`].
    Score(f32),
    /// For [`Sort::Asc`] and [`Sort::Desc`], or `None` if the document has no such integer.
    Int(Option<i64>),
}

/// Where a hit stands in an order. Pass it back to continue after that hit.
///
/// A position by integers means the same at every root. Scores change as
/// documents are added and segments merge, so continue by score at the same root.
#[derive(Clone, Debug, PartialEq)]
pub struct Position {
    /// One key for each [`Sort`].
    pub keys: Vec<Key>,
    /// The hit's document.
    pub id: DocId,
}

/// A document that matched.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// Where it stands.
    pub position: Position,
    /// Its [`payload`](crate::Document::payload).
    pub payload: Bytes,
}

pub(crate) fn check_order(order: &[Sort], after: Option<&Position>) -> Result<(), Error> {
    for sort in order {
        if let Sort::Asc(name) | Sort::Desc(name) = sort {
            check_name(name)?;
        }
    }
    let Some(after) = after else { return Ok(()) };
    let fits = |(sort, key): (&Sort, &Key)| match key {
        Key::Score(score) => *sort == Sort::Score && !score.is_nan(),
        Key::Int(_) => *sort != Sort::Score,
    };
    if after.keys.len() == order.len() && order.iter().zip(&after.keys).all(fits) {
        Ok(())
    } else {
        Err(input("the position belongs to another order"))
    }
}
