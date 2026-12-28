//! Slow reference implementation. Short fields keep BM25 lengths exact.
use covalence_cas_search::{bundle::Files, *};
use covalence_lib_serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    ops::RangeBounds,
};

#[derive(Default)]
pub struct Scan;
#[derive(Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Row {
    id: Vec<u8>,
    text: BTreeMap<String, Vec<(String, u32)>>,
    terms: BTreeSet<(String, String)>,
    ints: BTreeSet<(String, i64)>,
    payload: Vec<u8>,
}

fn tokens<'a>(doc: &'a Document, field: &str) -> &'a [Token] {
    doc.text.get(field).map_or(&[], Vec::as_slice)
}
fn phrase(d: &Document, field: &str, words: &[String], all: &[&Document]) -> Option<f32> {
    let text = tokens(d, field);
    let tf = text
        .iter()
        .filter(|t| {
            t.text == words[0]
                && words.iter().enumerate().skip(1).all(|(i, w)| {
                    text.iter()
                        .any(|u| u.position == t.position + i as u32 && &u.text == w)
                })
        })
        .count() as f32;
    if tf == 0.0 {
        return None;
    }
    let n = all.len() as f32;
    let avg = all
        .iter()
        .map(|doc| tokens(doc, field).len())
        .sum::<usize>() as f32
        / n;
    let idf = words
        .iter()
        .map(|w| {
            let df = all
                .iter()
                .filter(|doc| tokens(doc, field).iter().any(|t| &t.text == w))
                .count() as f32;
            (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
        })
        .sum::<f32>();
    Some(idf * 2.2 * (tf / (tf + 1.2 * (0.25 + 0.75 * text.len() as f32 / avg))))
}
fn score(d: &Document, q: &Query, all: &[&Document]) -> Option<f32> {
    let eval = |q| score(d, q, all);
    let yes = match q {
        Query::Id(id) => id == &d.id,
        Query::Term { name, value } => d.terms.contains(&(name.clone(), value.clone())),
        Query::TermPrefix { name, prefix } => d
            .terms
            .iter()
            .any(|(n, v)| n == name && v.starts_with(prefix)),
        Query::Int { name, range } => d.ints.iter().any(|(n, v)| n == name && range.contains(v)),
        Query::Word { field, word } => return phrase(d, field, std::slice::from_ref(word), all),
        Query::Phrase { field, words } => return phrase(d, field, words, all),
        Query::WordPrefix { field, prefix } => {
            return tokens(d, field)
                .iter()
                .any(|t| t.text.starts_with(prefix))
                .then_some(1.0);
        }
        Query::Not(q) => eval(q).is_none(),
        Query::Boost(q, factor) => return Some(eval(q)? * factor),
        Query::All(qs) => return qs.iter().map(eval).try_fold(0.0, |a, b| Some(a + b?)),
        Query::Any(qs) => return qs.iter().filter_map(eval).reduce(|a, b| a + b),
        _ => unreachable!(),
    };
    yes.then_some(0.0)
}
fn compare(a: &Position, b: &Position, order: &[Sort]) -> Ordering {
    for ((x, y), s) in a.keys.iter().zip(&b.keys).zip(order) {
        let c = match (x, y) {
            (Key::Score(x), Key::Score(y)) => y.total_cmp(x),
            (Key::Int(Some(x)), Key::Int(Some(y))) if matches!(s, Sort::Desc(_)) => y.cmp(x),
            (Key::Int(x), Key::Int(y)) => x.is_none().cmp(&y.is_none()).then(x.cmp(y)),
            _ => unreachable!(),
        };
        if c != Ordering::Equal {
            return c;
        }
    }
    a.id.cmp(&b.id)
}
fn live<'a>(segments: &'a [Live<'a, Vec<Document>>]) -> impl Iterator<Item = &'a Document> {
    segments.iter().flat_map(|(docs, deleted)| {
        (0..)
            .zip(docs.iter())
            .filter_map(move |(i, d)| (!deleted.contains(i)).then_some(d))
    })
}
impl Engine for Scan {
    const FORMAT: &'static str = "scan";
    type Reader = Vec<Document>;
    fn build(&self, _: &Schema, docs: &[Document]) -> Result<Files, Error> {
        let rows: Vec<_> = docs
            .iter()
            .map(|d| Row {
                id: d.id.as_bytes().to_vec(),
                payload: d.payload.to_vec(),
                terms: d.terms.clone(),
                ints: d.ints.clone(),
                text: d
                    .text
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            v.iter().map(|t| (t.text.clone(), t.position)).collect(),
                        )
                    })
                    .collect(),
            })
            .collect();
        Ok(Files::from([(
            "docs".into(),
            serde_json::to_vec(&rows).unwrap().into(),
        )]))
    }
    fn open(&self, _: &Schema, files: Files, docs: u32) -> Result<Self::Reader, Error> {
        let rows: Vec<Row> = serde_json::from_slice(&files["docs"]).unwrap();
        assert_eq!(rows.len(), docs as usize);
        Ok(rows
            .into_iter()
            .map(|r| Document {
                id: DocId::new(r.id).unwrap(),
                payload: r.payload.into(),
                terms: r.terms,
                ints: r.ints,
                text: r
                    .text
                    .into_iter()
                    .map(|(k, v)| {
                        (
                            k,
                            v.into_iter()
                                .map(|(text, position)| Token { text, position })
                                .collect(),
                        )
                    })
                    .collect(),
            })
            .collect())
    }
    fn find(&self, docs: &Self::Reader, q: &Query) -> Result<Vec<u32>, Error> {
        Ok((0..)
            .zip(docs)
            .filter_map(|(n, d)| score(d, q, &[d]).map(|_| n))
            .collect())
    }
    fn merge(&self, schema: &Schema, segments: &[Live<'_, Self::Reader>]) -> Result<Files, Error> {
        self.build(schema, &live(segments).cloned().collect::<Vec<_>>())
    }
    fn search(
        &self,
        segments: &[Live<'_, Self::Reader>],
        q: &Query,
        order: &[Sort],
        limit: usize,
        after: Option<&Position>,
    ) -> Result<Vec<Hit>, Error> {
        let all: Vec<_> = segments.iter().flat_map(|(docs, _)| docs.iter()).collect();
        let mut hits: Vec<_> = live(segments)
            .filter_map(|d| {
                let s = score(d, q, &all)?;
                let keys = order
                    .iter()
                    .map(|sort| match sort {
                        Sort::Score => Key::Score(s),
                        Sort::Asc(name) => {
                            Key::Int(d.ints.iter().find(|(n, _)| n == name).map(|(_, v)| *v))
                        }
                        Sort::Desc(name) => {
                            Key::Int(d.ints.iter().rfind(|(n, _)| n == name).map(|(_, v)| *v))
                        }
                        _ => unreachable!(),
                    })
                    .collect();
                let position = Position {
                    keys,
                    id: d.id.clone(),
                };
                after
                    .is_none_or(|p| compare(&position, p, order).is_gt())
                    .then(|| Hit {
                        position,
                        payload: d.payload.clone(),
                    })
            })
            .collect();
        hits.sort_by(|a, b| compare(&a.position, &b.position, order));
        hits.truncate(limit);
        Ok(hits)
    }
}
