use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

use covalence_cas_client::record::Record;
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::{
    Batch, DefaultEngine, DocId, Document, Engine, Hit, Manifest, Query, Root, Schema,
    SegmentStore, Sort, words,
};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use super::{Arena, Entity, Rows, take_link};
use crate::{Error, ObjectId, Operation, artifact::body_text, invalid, wire};

const SEARCH_TAG: &str = "vc.cov.lit.search.v1";
const FIELDS: [&str; 5] = ["title", "summary", "body", "tags", "author"];

fn tokens(text: &str) -> Vec<String> {
    text.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Arena {
    /// Match each whitespace-separated piece in any field, as a literal phrase.
    pub fn search(&self, text: &str, limit: usize) -> Result<Vec<Hit>, Error> {
        let clauses: Vec<_> = text
            .split_whitespace()
            .map(tokens)
            .filter(|v| !v.is_empty())
            .map(|piece| {
                Query::Any(
                    FIELDS
                        .map(|field| Query::Phrase {
                            field: field.into(),
                            words: piece.clone(),
                        })
                        .into(),
                )
            })
            .collect();
        if clauses.is_empty() {
            return Ok(vec![]);
        }
        SegmentStore::new(self.cas.clone(), 0)
            .open(self.search_root()?)
            .context("open search snapshot")?
            .search(&Query::All(clauses), &[Sort::Score], limit, None)
            .context("search arena")
    }

    /// Search for words and return matching object IDs in search order.
    ///
    /// Use [`Self::get`] to fetch the matching entities.
    pub fn search_ids(&self, words: &str, limit: usize) -> Result<Vec<ObjectId>, Error> {
        self.search(words, limit)?
            .into_iter()
            .map(|hit| {
                let bytes = hit
                    .position
                    .id
                    .as_bytes()
                    .try_into()
                    .map_err(|_| invalid("search hit number"))?;
                let number = NonZeroU64::new(u64::from_be_bytes(bytes))
                    .ok_or_else(|| invalid("search hit number"))?;
                self.identify(number)?
                    .ok_or_else(|| invalid("search hit refers to unknown number"))
            })
            .collect()
    }

    fn search_root(&self) -> Result<Root, Error> {
        let mut fields = wire::untag(&wire::load(&*self.cas, self.meta.search)?, SEARCH_TAG)?;
        let source = take_link(&mut fields, "objects")?;
        let root =
            Root::new(take_link(&mut fields, "snapshot")?).context("search manifest link")?;
        if !fields.is_empty() || source != self.state.objects_root() {
            return Err(invalid("search snapshot source"));
        }
        Ok(root)
    }

    pub(super) fn verify_search(&self, rows: &Rows) -> Result<(), Error> {
        let supplied = self.search_root()?;
        // Parse only the manifest. Never give unverified index files to the engine.
        let manifest = Manifest::load(&self.cas, supplied).context("read search manifest")?;
        if manifest
            .segments
            .iter()
            .any(|s| s.format != DefaultEngine::FORMAT)
        {
            return Err(invalid(
                "unsupported search segment format; rebuild the index",
            ));
        }
        let expected = project_search(self.cas.clone(), MemoryCas::default().into_dyn(), rows)?;
        if supplied != expected {
            return Err(invalid("search snapshot differs from replay"));
        }
        for segment in manifest.segments {
            self.cas
                .get(&segment.cid())
                .context("verify search segment")?
                .ok_or_else(|| invalid("missing search segment"))?;
        }
        Ok(())
    }
}

fn search_id(number: NonZeroU64) -> Result<DocId, Error> {
    DocId::new(number.get().to_be_bytes().to_vec()).context("encode search document number")
}

fn index(cas: Arc<dyn Cas>, add: Vec<Document>) -> Result<Root, Error> {
    let store = SegmentStore::new(cas, 0);
    let empty = store
        .create(Schema::new(FIELDS).context("create search schema")?)
        .context("create search index")?;
    store
        .append(
            empty,
            &Batch {
                add,
                ..Batch::default()
            },
        )
        .context("populate search index")
}

fn project_search(cas: Arc<dyn Cas>, target: Arc<dyn Cas>, rows: &Rows) -> Result<Root, Error> {
    let mut documents = Vec::new();
    for row in rows.values() {
        let body = row
            .entity
            .body()
            .map(|(cid, encoding, inline)| body_text(cas.clone(), cid, encoding, inline))
            .transpose()?
            .unwrap_or_default();
        let (title, summary, author) = match &row.entity {
            Entity::Work(w) => (
                &w.title,
                w.abstract_text.as_deref().unwrap_or(""),
                w.authors
                    .iter()
                    .chain(&w.contributors)
                    .map(|a| a.name_key.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Entity::Note(n) => (
                &n.title,
                "",
                [Some(n.author.as_str()), n.author_display.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Entity::Distillation(d) => (
                &d.title,
                d.summary.as_str(),
                [
                    Some(d.authored_by.as_str()),
                    d.authored_by_display.as_deref(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" "),
            ),
            Entity::Collection(_) => continue,
        };
        let tags = row.entity.tags().join(" ");

        let mut doc = Document::new(search_id(row.number)?);
        for (name, value) in
            FIELDS
                .into_iter()
                .zip([title.as_str(), summary, &body, &tags, &author])
        {
            doc.text.insert(name.into(), words(tokens(value)));
        }
        documents.push(doc);
    }
    // A replay must not depend on ingestion history or object hash order.
    documents.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    index(target, documents)
}

pub(super) fn build_search(
    cas: Arc<dyn Cas>,
    source: Cid<Bdasl>,
    rows: &Rows,
) -> Result<Cid<Bdasl>, Error> {
    let snapshot = project_search(cas.clone(), cas.clone(), rows)?.link();
    wire::store(
        &*cas,
        &wire::tagged(
            SEARCH_TAG,
            BTreeMap::from([
                ("objects".into(), Value::Link(source)),
                ("snapshot".into(), Value::Link(snapshot)),
            ]),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BatchManifest, BodyFormat, EntityState, EntityStatus, GenerationMode, GenerationProvenance,
        Note, NoteKind, ReviewState, Rights, VerificationStatus, default_domain_id, ingest_body,
    };
    use covalence_cas_car::{CarLimits, CarV2WriteOptions};
    use covalence_cas_object_index::{Commit, Limits};

    #[test]
    fn car_rejects_an_inline_selector_ambiguous_at_the_cited_cut() {
        let cas: Arc<dyn Cas> = Arc::new(MemoryCas::default());
        let root = Arena::create(cas.clone(), default_domain_id()).unwrap();
        let manifest = crate::IngestManifest::parse(r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: shared, title: Shared work, work_kind: paper}
notes:
  - {slug: shared, title: Shared note, note_kind: reading_note, author: reader, body: Plain}
  - {slug: reference, title: Reference, note_kind: reading_note, author: reader, body: '[[work:shared]]'}
"#).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let valid = root
            .apply_manifest(manifest, dir.path(), false)
            .unwrap()
            .arena;
        valid.verify(LIMITS).unwrap();

        let (id, _) = valid.resolve_selector("reference").unwrap();
        let mut rows = super::super::read_rows(
            &valid,
            &super::super::bindings::Bindings::new(&valid).unwrap(),
        )
        .unwrap();
        let row = rows.get_mut(&id).unwrap();
        let Entity::Note(note) = &mut row.entity else {
            panic!()
        };
        let (body_link, body_inline) = ingest_body(&*cas, "[[shared]]").unwrap();
        note.body_link = body_link;
        note.body_inline = body_inline;
        note.outbound_refs[0].token = "shared".into();
        let value = row.entity.to_value().unwrap();
        row.cid = value.cid().unwrap();
        let cut = Arena::write(
            cas,
            valid.domain(),
            None,
            valid.state.put(id, &value).unwrap(),
            &rows,
            &valid.relations().unwrap(),
            None,
        )
        .unwrap();
        let archive = cut.export_car(&CarV2WriteOptions::default()).unwrap();
        let error = Arena::import_car(
            Arc::new(MemoryCas::default()),
            &archive[..],
            &CarLimits::default(),
            LIMITS,
        )
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .contains("inline reference differs from its cited selector")
        );
    }

    const LIMITS: Limits = Limits {
        blocks: 1000,
        bytes: 8 * 1024 * 1024,
        rows: 1000,
    };

    fn arena() -> Arena {
        let cas: Arc<dyn Cas> = Arc::new(MemoryCas::default());
        let (body_link, body_inline) = ingest_body(&*cas, "original").unwrap();
        Arena::create(cas, default_domain_id())
            .unwrap()
            .commit_batch(BatchManifest {
                notes: vec![Note {
                    slug: "note".into(),
                    title: "Note".into(),
                    note_kind: NoteKind::Evergreen,
                    targets: vec![],
                    moria_work: None,
                    body_format: BodyFormat::Plain,
                    body_inline,
                    body_link,
                    outbound_refs: vec![],
                    author: "reader".into(),
                    author_display: None,
                    tags: vec![],
                    rights: Rights {
                        status: "open-access".into(),
                        redistributable: true,
                        license_spdx: None,
                        note: None,
                    },
                    generation: GenerationProvenance {
                        mode: GenerationMode::Human,
                        model: None,
                        harness: None,
                        tool: None,
                        prompt_or_recipe_cid: None,
                        run_trace_cid: None,
                    },
                    verification: VerificationStatus {
                        status: ReviewState::Unreviewed,
                        reviewed_by: None,
                        reviewed_at: None,
                        note: None,
                    },
                    status: EntityStatus {
                        state: EntityState::Active,
                        merged_into: None,
                        reason: None,
                        updated_at: "2026-01-01".into(),
                    },
                    created_at: "2026-01-01".into(),
                    updated_at: "2026-01-01".into(),
                }],
                ..BatchManifest::default()
            })
            .unwrap()
    }

    fn forge(arena: &Arena, body: &str, extra: bool) -> Arena {
        let mut first = Document::new(search_id(NonZeroU64::MIN).unwrap());
        for (field, value) in FIELDS.into_iter().zip(["Note", "", body, "", "reader"]) {
            first.text.insert(field.into(), words(tokens(value)));
        }
        let mut docs = vec![first];
        if extra {
            let mut other = Document::new(search_id(NonZeroU64::new(99).unwrap()).unwrap());
            other.text.insert("body".into(), words(["phantom"]));
            docs.push(other);
        }
        let snapshot = index(arena.cas.clone(), docs).unwrap().link();
        with_snapshot(arena, snapshot)
    }

    fn with_snapshot(arena: &Arena, snapshot: Cid<Bdasl>) -> Arena {
        let search = wire::store(
            &*arena.cas,
            &wire::tagged(
                SEARCH_TAG,
                BTreeMap::from([
                    ("objects".into(), Value::Link(arena.state.objects_root())),
                    ("snapshot".into(), Value::Link(snapshot)),
                ]),
            ),
        )
        .unwrap();
        let mut commit = Commit::open(&*arena.cas, arena.head()).unwrap();
        let Value::Map(fields) = &mut commit.metadata else {
            panic!("missing commit metadata");
        };
        fields.insert("search".into(), Value::Link(search));
        let head = commit.store(&*arena.cas).unwrap();
        Arena::open(arena.cas.clone(), head).unwrap()
    }

    #[test]
    fn refuses_an_archive_with_another_segment_format() {
        let a = arena();
        let mut manifest = Manifest::load(&a.cas, a.search_root().unwrap()).unwrap();
        manifest.segments[0].format = "future".into();
        let link = wire::store(&*a.cas, &manifest.to_value().unwrap()).unwrap();
        let archive = with_snapshot(&a, link)
            .export_car(&CarV2WriteOptions::default())
            .unwrap();
        let result = Arena::import_car(
            MemoryCas::default().into_dyn(),
            archive.as_slice(),
            &CarLimits::default(),
            LIMITS,
        );
        assert!(matches!(
            result,
            Err(Error::Invalid {
                reason: "unsupported search segment format; rebuild the index"
            })
        ));
    }

    #[test]
    fn normalization_and_phrase_boundaries() {
        let a = forge(&arena(), "CAFÉ fête; bleu", false);
        assert_eq!(a.search("cafe-fete reader", 5).unwrap().len(), 1);
        for query in ["cafe-bleu", "bleu-reader", "---", ""] {
            assert!(a.search(query, 5).unwrap().is_empty());
        }
    }

    #[test]
    fn legacy_head_is_reindexed_without_reading_its_index() {
        let a = arena();
        let mut commit = Commit::open(&*a.cas, a.head()).unwrap();
        let Value::Map(fields) = &mut commit.metadata else {
            panic!()
        };
        fields.remove("search");
        fields.insert("sqlite_index".into(), Value::Link(a.state.objects_root()));
        let old = commit.store(&*a.cas).unwrap();
        assert!(Arena::open(a.cas.clone(), old).is_err());
        let new = Arena::migrate_search(a.cas.clone(), old).unwrap();
        new.verify(LIMITS).unwrap();
        assert_eq!(
            new.search_ids("original", 10).unwrap(),
            a.search_ids("original", 10).unwrap()
        );
        assert_eq!(
            Commit::open(&*a.cas, new.head()).unwrap().parents,
            vec![old]
        );
    }

    fn assert_rejected(forged: &Arena) {
        assert!(matches!(
            forged.verify(LIMITS),
            Err(Error::Invalid {
                reason: "search snapshot differs from replay"
            })
        ));
        let bytes = forged.export_car(&CarV2WriteOptions::default()).unwrap();
        let destination: Arc<dyn Cas> = Arc::new(MemoryCas::default());
        assert!(matches!(
            Arena::import_car(
                destination.clone(),
                bytes.as_slice(),
                &CarLimits::default(),
                LIMITS
            ),
            Err(Error::Invalid {
                reason: "search snapshot differs from replay"
            })
        ));
        assert!(Arena::open(destination, forged.head()).is_err());
    }

    #[test]
    fn rejects_changed_tokens_with_matching_object_map() {
        let arena = arena();
        arena.verify(LIMITS).unwrap();
        let forged = forge(&arena, "substitute", false);
        assert!(forged.search_ids("original", 10).unwrap().is_empty());
        assert_eq!(forged.search("substitute", 10).unwrap().len(), 1);
        assert_rejected(&forged);
    }

    #[test]
    fn rejects_extra_document() {
        let arena = arena();
        assert_eq!(forge(&arena, "original", false).head(), arena.head());
        let forged = forge(&arena, "original", true);
        assert_eq!(
            forged.search_ids("original", 10).unwrap(),
            arena.search_ids("original", 10).unwrap()
        );
        let hits = forged.search("phantom", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].position.id.as_bytes(), 99u64.to_be_bytes());
        assert_rejected(&forged);
    }
}
