//! The default engine. No type of the `tantivy` crate may appear outside this module.
//!
//! Tantivy schema, from a [`Schema`] with `n` text fields:
//!
//! | Field | Type | Holds |
//! | --- | --- | --- |
//! | `id` | bytes, indexed and fast | [`DocId`](crate::DocId) |
//! | `t0` … | text, tokenizer `raw`, frequencies and positions, field norms | the text fields, by place |
//! | `terms` | text, tokenizer `raw`, basic, no field norms | `name`, NUL, `value` |
//! | `ints` | JSON object, fast only | integers by encoded name |
//! | `payload` | bytes, stored | the payload |
//!
//! - Encode names under `ints` with `%` → `%25`, `.` → `%2E`, `\` → `%5C`.
//!   Tantivy's `RangeQuery` loses the escape of a dot in a JSON path.
//! - Files in a bundle are named by extension: `fast`, `fieldnorm`, `idx`, `pos`,
//!   `store`, `term`. Leave out `meta.json` and the random segment ID.
//! - Compress the document store with Zstandard, on the calling thread
//!   (`docstore_compress_dedicated_thread = false`).
//! - Tantivy fixes BM25's `k1` and `b`. [`Query::Boost`] weighs one query against another.

use crate::{
    DocId, Document, Engine, Error, Hit, Key, Live, Position, Query, Schema, Sort, bundle::Files,
    error::input,
};
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
    io,
    ops::Bound::{Excluded, Included, Unbounded},
    path::Path,
    sync::Arc,
};
use tantivy::{
    BitSet, Index, IndexSettings, Segment, SegmentReader, TantivyDocument, Term,
    columnar::{BytesColumn, Column, TermOrdHit},
    directory::{
        Directory, FileHandle, OwnedBytes, RamDirectory, WatchCallback, WatchHandle, WritePtr,
        error::{DeleteError, OpenReadError, OpenWriteError},
    },
    fastfield::{AliveBitSet, write_alive_bitset},
    indexer::merge_filtered_segments,
    query::{
        AllQuery, Bm25StatisticsProvider, BooleanQuery, BoostQuery, ConstScoreQuery, EmptyQuery,
        EnableScoring, Occur, PhraseQuery, Query as Expression, RangeQuery, TermQuery,
        TermSetQuery, Weight,
    },
    schema::{
        FAST, Field, INDEXED, IndexRecordOption, OwnedValue, STORED, Schema as Layout,
        TextFieldIndexing, TextOptions, Value,
    },
    store::{Compressor, StoreReader, ZstdCompressor},
    tokenizer::{PreTokenizedString, Token},
};

/// The longest list of IDs in [`Query::Any`] to look up one by one.
const MAX_SINGLE_IDS: usize = 16;

/// The default segment format, and how to write and read it.
///
/// - Settings never change answers. Any settings read and merge segments that
///   others wrote, so an index can change them at any time.
/// - `compression_level` and `block_bytes` change the bytes of new segments. Writers
///   that must make equal roots need equal values.
///
/// ```
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_search::{DefaultEngine, SegmentStore};
/// use covalence_cas_trait::Cas;
///
/// let engine = DefaultEngine { compression_level: 9, ..DefaultEngine::default() };
/// engine.check()?;
/// let store = SegmentStore::with_engine(MemoryCas::default().into_dyn(), 64 << 20, engine);
/// # Ok::<(), covalence_cas_search::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefaultEngine {
    /// Memory to size the table of distinct words by when writing a segment. The
    /// table grows if it must, so this is not a limit. At least [`Self::MIN_WRITER_BYTES`].
    pub writer_bytes: usize,
    /// The Zstandard level for payloads, from 1 to 22.
    pub compression_level: i32,
    /// Compress payloads together until they pass this many bytes. Larger blocks
    /// are smaller in all, but each hit decompresses a whole one.
    pub block_bytes: usize,
    /// How many decompressed blocks each open segment keeps. They do not count
    /// towards the store's `cache_bytes`.
    pub cached_blocks: usize,
}

impl Default for DefaultEngine {
    /// 3 MB to write, level 3, blocks of 16 KiB, and 8 of them kept.
    fn default() -> Self {
        Self {
            writer_bytes: 3_000_000,
            compression_level: 3,
            block_bytes: 16 << 10,
            cached_blocks: 8,
        }
    }
}

impl DefaultEngine {
    /// The least [`Self::writer_bytes`].
    pub const MIN_WRITER_BYTES: usize = 100_000;

    /// Fail if a setting is out of range. Writing a segment checks this too.
    pub fn check(&self) -> Result<(), Error> {
        if self.writer_bytes < Self::MIN_WRITER_BYTES {
            return Err(input("an engine needs at least 100000 writer bytes"));
        }
        if !(1..=22).contains(&self.compression_level) {
            return Err(input("a compression level is from 1 to 22"));
        }
        Ok(())
    }

    fn settings(&self) -> IndexSettings {
        IndexSettings {
            docstore_compression: Compressor::Zstd(ZstdCompressor {
                compression_level: Some(self.compression_level),
            }),
            docstore_blocksize: self.block_bytes,
            docstore_compress_dedicated_thread: false,
            ..Default::default()
        }
    }
}

/// A segment with its search columns open, independent of any root's deletes.
pub struct Reader {
    fields: Fields,
    segment: Segment,
    index: SegmentReader,
    ids: BytesColumn,
    store: StoreReader,
}

fn engine(source: impl Into<BoxError>) -> Error {
    Error::Engine {
        source: source.into(),
    }
}

struct Fields {
    layout: Layout,
    id: Field,
    text: BTreeMap<String, Field>,
    terms: Field,
    ints: Field,
    payload: Field,
}

fn encoded(name: &str) -> String {
    // JSON paths also reserve byte 1 as their component separator.
    name.replace('%', "%25")
        .replace('.', "%2E")
        .replace('\\', "%5C")
        .replace('\x01', "%01")
}

impl Fields {
    fn new(schema: &Schema) -> Self {
        let mut builder = Layout::builder();
        let id = builder.add_bytes_field("id", INDEXED | FAST);
        let raw = |positions| {
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer("raw")
                    .set_fieldnorms(positions)
                    .set_index_option(if positions {
                        IndexRecordOption::WithFreqsAndPositions
                    } else {
                        IndexRecordOption::Basic
                    }),
            )
        };
        let text = schema
            .text()
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    name.clone(),
                    builder.add_text_field(&format!("t{i}"), raw(true)),
                )
            })
            .collect();
        let terms = builder.add_text_field("terms", raw(false));
        let ints = builder.add_json_field("ints", FAST);
        let payload = builder.add_bytes_field("payload", STORED);
        Self {
            layout: builder.build(),
            id,
            text,
            terms,
            ints,
            payload,
        }
    }

    fn document(&self, d: &Document) -> TantivyDocument {
        let mut doc = TantivyDocument::new();
        doc.add_bytes(self.id, d.id.as_bytes());
        for (field, words) in &d.text {
            // Phrase queries only distinguish equal, adjacent and separated
            // positions. Leave room for the writer's end marker even at u32::MAX.
            let mut previous = 0;
            let mut position = 0;
            let tokens = words
                .iter()
                .map(|word| {
                    position += (word.position - previous).min(2) as usize;
                    previous = word.position;
                    Token {
                        text: word.text.clone(),
                        position,
                        ..Default::default()
                    }
                })
                .collect();
            doc.add_pre_tokenized_text(
                self.text[field],
                PreTokenizedString {
                    text: String::new(),
                    tokens,
                },
            );
        }
        for (name, value) in &d.terms {
            doc.add_text(self.terms, format!("{name}\0{value}"));
        }
        let mut values = BTreeMap::<_, Vec<_>>::new();
        for (name, value) in &d.ints {
            values
                .entry(encoded(name))
                .or_default()
                .push(OwnedValue::I64(*value));
        }
        if !values.is_empty() {
            doc.add_object(
                self.ints,
                values
                    .into_iter()
                    .map(|(k, v)| (k, OwnedValue::Array(v)))
                    .collect(),
            );
        }
        doc.add_bytes(self.payload, &d.payload);
        doc
    }

    fn query(&self, q: &Query) -> Box<dyn Expression> {
        let filter = |q: Box<dyn Expression>| Box::new(ConstScoreQuery::new(q, 0.0));
        let exact = |t| Box::new(TermQuery::new(t, IndexRecordOption::Basic));
        match q {
            Query::Id(id) => filter(exact(Term::from_field_bytes(self.id, id.as_bytes()))),
            Query::Term { name, value } => filter(exact(Term::from_field_text(
                self.terms,
                &format!("{name}\0{value}"),
            ))),
            Query::TermPrefix { name, prefix } => {
                filter(starts_with(self.terms, &format!("{name}\0{prefix}")))
            }
            Query::WordPrefix { field, prefix } => starts_with(self.text[field], prefix),
            Query::Word { field, word } => Box::new(TermQuery::new(
                Term::from_field_text(self.text[field], word),
                IndexRecordOption::WithFreqs,
            )),
            Query::Phrase { field, words } => {
                let mut terms: Vec<_> = words
                    .iter()
                    .map(|word| Term::from_field_text(self.text[field], word))
                    .collect();
                if terms.len() == 1 {
                    Box::new(TermQuery::new(
                        terms.remove(0),
                        IndexRecordOption::WithFreqs,
                    ))
                } else {
                    Box::new(PhraseQuery::new(terms))
                }
            }
            Query::Int {
                name,
                range: (lo, hi),
            } => {
                // Even a fully open range must name its column and exclude missing values.
                let low = match *lo {
                    Included(n) => Some(n),
                    Excluded(n) => n.checked_add(1),
                    Unbounded => Some(i64::MIN),
                };
                let high = match *hi {
                    Included(n) => Some(n),
                    Excluded(n) => n.checked_sub(1),
                    Unbounded => Some(i64::MAX),
                };
                let Some((a, b)) = low.zip(high).filter(|(a, b)| a <= b) else {
                    return Box::new(EmptyQuery);
                };
                let term = |n: i64| {
                    let mut t = Term::from_field_json_path(self.ints, &encoded(name), false);
                    t.append_type_and_fast_value(n);
                    t
                };
                filter(Box::new(RangeQuery::new(
                    Included(term(a)),
                    Included(term(b)),
                )))
            }
            Query::Not(inner) => filter(Box::new(BooleanQuery::new(vec![
                (Occur::Must, Box::new(AllQuery)),
                (Occur::MustNot, self.query(inner)),
            ]))),
            Query::Boost(inner, factor) => Box::new(BoostQuery::new(self.query(inner), *factor)),
            Query::All(qs) if qs.is_empty() => filter(Box::new(AllQuery)),
            Query::Any(qs) if qs.is_empty() => Box::new(EmptyQuery),
            Query::All(qs) | Query::Any(qs) => {
                let occur = if matches!(q, Query::All(_)) {
                    Occur::Must
                } else {
                    Occur::Should
                };
                // A replacement batch may name thousands of IDs. Use one dictionary walk.
                let mut ids = Vec::new();
                let mut clauses = Vec::new();
                for child in qs {
                    if occur == Occur::Should
                        && qs.len() > MAX_SINGLE_IDS
                        && let Query::Id(id) = child
                    {
                        ids.push(Term::from_field_bytes(self.id, id.as_bytes()));
                    } else {
                        clauses.push((occur, self.query(child)));
                    }
                }
                if !ids.is_empty() {
                    clauses.push((occur, filter(Box::new(TermSetQuery::new(ids)))));
                }
                boolean(occur, clauses)
            }
        }
    }
}

// A flat boolean scorer can add scores in local posting-frequency order.
// Fix the grouping so f32 rounding and ties survive a merge. A balanced
// tree keeps the stack bounded even for a wide disjunction.
fn boolean(occur: Occur, mut clauses: Vec<(Occur, Box<dyn Expression>)>) -> Box<dyn Expression> {
    if clauses.len() > 2 {
        let right = clauses.split_off(clauses.len().div_ceil(2));
        clauses = vec![
            (occur, boolean(occur, clauses)),
            (occur, boolean(occur, right)),
        ];
    }
    Box::new(BooleanQuery::new(clauses))
}

fn starts_with(field: Field, prefix: &str) -> Box<dyn Expression> {
    // The dictionary compares bytes. No UTF-8 suffix can begin with 0xff.
    let start = Term::from_field_text(field, prefix);
    let mut end = start.clone();
    end.append_bytes(&[0xff]);
    Box::new(RangeQuery::new(Included(start), Excluded(end)))
}

// Read through the original directory, not the managed view which strips footers.
fn files(dir: RamDirectory, index: Index) -> Result<Files, Error> {
    let id = index.searchable_segment_ids().map_err(engine)?[0].uuid_string();
    ["fast", "fieldnorm", "idx", "pos", "store", "term"]
        .into_iter()
        .map(|ext| {
            let data = dir
                .atomic_read(Path::new(&format!("{id}.{ext}")))
                .map_err(engine)?;
            Ok((ext.into(), Bytes::from(data)))
        })
        .collect()
}

#[derive(Clone, Debug)]
struct Bundle(Arc<BTreeMap<String, OwnedBytes>>);

impl Directory for Bundle {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.0
            .get(path.to_str().unwrap_or_default())
            .map(|b| Arc::new(b.clone()) as Arc<dyn FileHandle>)
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.open_read(path)?
            .read_bytes()
            .map(|b| b.to_vec())
            .map_err(|e| OpenReadError::wrap_io_error(e, path.into()))
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(self.0.contains_key(path.to_str().unwrap_or_default()))
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        Err(DeleteError::IoError {
            filepath: path.into(),
            io_error: Arc::new(io::ErrorKind::ReadOnlyFilesystem.into()),
        })
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        Err(OpenWriteError::wrap_io_error(
            io::ErrorKind::ReadOnlyFilesystem.into(),
            path.into(),
        ))
    }
    fn atomic_write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::ReadOnlyFilesystem.into())
    }
    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }
    fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(WatchHandle::empty())
    }
}

impl Engine for DefaultEngine {
    const FORMAT: &'static str = "tantivy-0.27.0";
    type Reader = Reader;
    // The budget only sizes the term table; this writer never splits.
    fn build(&self, schema: &Schema, documents: &[Document]) -> Result<Files, Error> {
        self.check()?;
        let fields = Fields::new(schema);
        let dir = RamDirectory::create();
        let mut writer = Index::builder()
            .schema(fields.layout.clone())
            .settings(self.settings())
            .single_segment_index_writer(dir.clone(), self.writer_bytes)
            .map_err(engine)?;
        for d in documents {
            writer.add_document(fields.document(d)).map_err(engine)?;
        }
        files(dir, writer.finalize().map_err(engine)?)
    }
    fn open(&self, schema: &Schema, files: Files, docs: u32) -> Result<Reader, Error> {
        const ID: &str = "00000000000000000000000000000000";
        let fields = Fields::new(schema);
        let meta = serde_json::json!({
            "index_settings": self.settings(),
            "segments": [{"segment_id": ID, "max_doc": docs, "deletes": null}],
            "schema": fields.layout,
            "opstamp": 0,
        });
        // OwnedBytes requires stable dereferencing. Copy once per file,
        // then directory handles share the same read-only buffer.
        let mut data: BTreeMap<_, _> = files
            .into_iter()
            .map(|(ext, b)| (format!("{ID}.{ext}"), OwnedBytes::new(b.to_vec())))
            .collect();
        data.insert(
            "meta.json".into(),
            OwnedBytes::new(serde_json::to_vec(&meta).map_err(engine)?),
        );
        let index = Index::open(Bundle(Arc::new(data))).map_err(engine)?;
        let segment = index.searchable_segments().map_err(engine)?.remove(0);
        let index = SegmentReader::open(&segment).map_err(engine)?;
        let ids = index
            .fast_fields()
            .bytes("id")
            .map_err(engine)?
            .ok_or(Error::Bundle {
                reason: "missing IDs",
            })?;
        let store = index.get_store_reader(self.cached_blocks).map_err(engine)?;
        Ok(Reader {
            fields,
            segment,
            index,
            ids,
            store,
        })
    }
    fn find(&self, reader: &Reader, query: &Query) -> Result<Vec<u32>, Error> {
        let weight = reader
            .fields
            .query(query)
            .weight(EnableScoring::disabled_from_schema(reader.index.schema()))
            .map_err(engine)?;
        let mut found = Vec::new();
        weight
            .for_each_no_score(&reader.index, &mut |docs| found.extend_from_slice(docs))
            .map_err(engine)?;
        Ok(found)
    }
    fn merge(&self, _: &Schema, segments: &[Live<'_, Reader>]) -> Result<Files, Error> {
        self.check()?;
        let mut masks = Vec::new();
        let mut inputs = Vec::new();
        for (reader, deleted) in segments {
            inputs.push(reader.segment.clone());
            if deleted.is_empty() {
                masks.push(None);
                continue;
            }
            let mut live = BitSet::with_max_value_and_full(reader.index.max_doc());
            for n in deleted.iter() {
                live.remove(n);
            }
            let mut bytes = Vec::new();
            write_alive_bitset(&live, &mut bytes).map_err(engine)?;
            masks.push(Some(AliveBitSet::open(OwnedBytes::new(bytes))));
        }
        let dir = RamDirectory::create();
        let index = merge_filtered_segments(&inputs, self.settings(), masks, dir.clone())
            .map_err(engine)?;
        files(dir, index)
    }
    // One weight and global statistics, then the best local candidates.
    // Decode only their IDs and fetch only the final winners’ payloads.
    fn search(
        &self,
        segments: &[Live<'_, Reader>],
        query: &Query,
        order: &[Sort],
        limit: usize,
        after: Option<&Position>,
    ) -> Result<Vec<Hit>, Error> {
        if limit == 0 || segments.is_empty() {
            return Ok(vec![]);
        }
        let fields = &segments[0].0.fields;
        let stats = Stats(segments);
        let scored = order.contains(&Sort::Score);
        let searcher;
        let scoring = if scored {
            searcher = Index::create_in_ram(fields.layout.clone())
                .reader_builder()
                .reload_policy(tantivy::ReloadPolicy::Manual)
                .try_into()
                .map_err(engine)?
                .searcher();
            EnableScoring::enabled_from_statistics_provider(&stats, &searcher)
        } else {
            EnableScoring::disabled_from_schema(&fields.layout)
        };
        let weight = fields.query(query).weight(scoring).map_err(engine)?;
        let mut best = BinaryHeap::new();
        for (at, (reader, deleted)) in segments.iter().enumerate() {
            for (rank, ord, n) in reader.collect(deleted, &*weight, order, limit, after)? {
                let mut id = Vec::new();
                reader.ids.ord_to_bytes(ord, &mut id).map_err(engine)?;
                keep(&mut best, (rank, DocId::new(id)?, at, n), limit);
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|(rank, id, at, n)| {
                let reader = segments[at].0;
                let doc: TantivyDocument = reader.store.get(n).map_err(engine)?;
                let bytes = doc
                    .get_first(fields.payload)
                    .and_then(|v| v.as_bytes())
                    .ok_or(Error::Bundle {
                        reason: "missing payload",
                    })?;
                let keys = rank.into_iter().map(Rank::key).collect();
                Ok(Hit {
                    position: Position { keys, id },
                    payload: Bytes::copy_from_slice(bytes),
                })
            })
            .collect()
    }
}

struct Stats<'a>(&'a [Live<'a, Reader>]);
impl Bm25StatisticsProvider for Stats<'_> {
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(self
            .0
            .iter()
            .map(|(r, _)| u64::from(r.index.max_doc()))
            .sum())
    }
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.0
            .iter()
            .map(|(r, _)| Ok(r.index.inverted_index(field)?.total_num_tokens()))
            .sum()
    }
    fn doc_freq(&self, t: &Term) -> tantivy::Result<u64> {
        self.0
            .iter()
            .map(|(r, _)| Ok(u64::from(r.index.inverted_index(t.field())?.doc_freq(t)?)))
            .sum()
    }
}

// All comparisons are ascending, including IDs. Nonnegative scores sort by bits.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Rank {
    Score(Reverse<u32>),
    Asc(i64),
    Desc(Reverse<i64>),
    Missing,
}
impl Rank {
    fn new(sort: &Sort, key: Key) -> Self {
        match key {
            Key::Score(score) if score >= 0.0 => Self::Score(Reverse(score.abs().to_bits())),
            Key::Int(Some(n)) if matches!(sort, Sort::Asc(_)) => Self::Asc(n),
            Key::Int(Some(n)) => Self::Desc(Reverse(n)),
            // A negative cursor score follows every possible score.
            _ => Self::Missing,
        }
    }
    fn key(self) -> Key {
        match self {
            Self::Score(Reverse(s)) => Key::Score(f32::from_bits(s)),
            Self::Asc(n) | Self::Desc(Reverse(n)) => Key::Int(Some(n)),
            Self::Missing => Key::Int(None),
        }
    }
}
fn keep<T: Ord>(heap: &mut BinaryHeap<T>, item: T, limit: usize) {
    if heap.len() < limit {
        heap.push(item);
    } else if let Some(mut last) = heap.peek_mut()
        && item < *last
    {
        *last = item;
    }
}

type Candidate = (Vec<Rank>, u64, u32);
impl Reader {
    fn collect(
        &self,
        deleted: &crate::Deleted,
        weight: &dyn Weight,
        order: &[Sort],
        limit: usize,
        after: Option<&Position>,
    ) -> Result<BinaryHeap<Candidate>, Error> {
        let columns: Vec<Option<Column<i64>>> = order
            .iter()
            .map(|s| match s {
                Sort::Score => Ok(None),
                Sort::Asc(name) | Sort::Desc(name) => self
                    .index
                    .fast_fields()
                    .column_opt(&format!("ints.{}", encoded(name))),
            })
            .collect::<tantivy::Result<_>>()
            .map_err(engine)?;
        let cursor = if let Some(p) = after {
            let rank: Vec<_> = order
                .iter()
                .zip(&p.keys)
                .map(|(s, k)| Rank::new(s, *k))
                .collect();
            // Use the insertion point even if the cursor ID belongs to another segment.
            let first = match self
                .ids
                .dictionary()
                .term_ord_or_next(p.id.as_bytes())
                .map_err(engine)?
            {
                TermOrdHit::Exact(i) => i + 1,
                TermOrdHit::Next(i) => i,
            };
            Some((rank, first))
        } else {
            None
        };
        let mut heap = BinaryHeap::<Candidate>::new();
        let mut rank = Vec::with_capacity(order.len());
        let mut visit = |n, score: f32| {
            if !deleted.contains(n) {
                let ord = self.ids.ords().first(n).expect("every document has an ID");
                rank.clear();
                for (s, c) in order.iter().zip(&columns) {
                    let key = match s {
                        Sort::Score => Key::Score(score),
                        Sort::Asc(_) => {
                            Key::Int(c.as_ref().and_then(|c| c.values_for_doc(n).min()))
                        }
                        Sort::Desc(_) => {
                            Key::Int(c.as_ref().and_then(|c| c.values_for_doc(n).max()))
                        }
                    };
                    rank.push(Rank::new(s, key));
                }
                if cursor
                    .as_ref()
                    .is_none_or(|(keys, first)| (&rank, ord) >= (keys, *first))
                    && (heap.len() < limit
                        || heap
                            .peek()
                            .is_some_and(|(keys, last, _)| (&rank, ord) < (keys, *last)))
                {
                    keep(&mut heap, (rank.clone(), ord, n), limit);
                }
            }
            // The pruning API excludes ties. Keep them for secondary keys and ID.
            if heap.len() == limit
                && let Some(Rank::Score(Reverse(bits))) = heap.peek().and_then(|h| h.0.first())
            {
                f32::from_bits(*bits).next_down()
            } else {
                f32::NEG_INFINITY
            }
        };
        if order.contains(&Sort::Score) {
            weight.for_each_pruning(f32::NEG_INFINITY, &self.index, &mut visit)
        } else {
            weight.for_each_no_score(&self.index, &mut |docs| {
                for &n in docs {
                    visit(n, 0.0);
                }
            })
        }
        .map_err(engine)?;
        Ok(heap)
    }
}
