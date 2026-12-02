use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_sqlite_search::{
    Change, Checkpoint, DocId, Hit, Index, Query, Schema, Snapshot, SnapshotOptions, Update,
};

use super::{Arena, Entity, Rows, take_link};
use crate::{Error, ObjectId, Operation, artifact::body_text, invalid, wire};

const SEARCH_TAG: &str = "vc.cov.lit.sqlite-index.v1";

impl Arena {
    /// Query the stored FTS5 snapshot using a literal word search.
    pub fn search(&self, words: &str, limit: usize) -> Result<Vec<Hit>, Error> {
        self.search_snapshot()?
            .search(&Query::words(words), limit)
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

    fn search_snapshot_cid(&self) -> Result<Cid<Bdasl>, Error> {
        let mut fields = wire::untag(&wire::load(&*self.cas, self.meta.search)?, SEARCH_TAG)?;
        let source = take_link(&mut fields, "objects")?;
        let snapshot = take_link(&mut fields, "snapshot")?;
        if !fields.is_empty() || source != self.state.objects_root() {
            return Err(invalid("search snapshot source"));
        }
        Ok(snapshot)
    }

    fn search_snapshot(&self) -> Result<Snapshot, Error> {
        let snapshot = Snapshot::open(
            self.cas.clone(),
            &self.search_snapshot_cid()?.into(),
            SnapshotOptions::default(),
            search_schema()?,
        )
        .context("open search snapshot")?;
        if snapshot.checkpoint().context("read search checkpoint")?
            != Some(Checkpoint {
                seq: 1,
                source: self.state.objects_root().into(),
            })
        {
            return Err(invalid("search checkpoint does not match object map"));
        }
        Ok(snapshot)
    }

    pub(super) fn verify_search(&self, rows: &Rows) -> Result<(), Error> {
        let supplied = self.search_snapshot_cid()?;
        let mut replay = project_search(self.cas.clone(), self.state.objects_root(), rows)?;
        // Build into isolated storage. The supplied database must match the
        // trusted projection before we ever open it as SQLite.
        let expected = replay
            .snapshot(&MemoryCas::default())
            .context("snapshot replayed FTS5 index")?;
        if Cid::from(supplied) != expected {
            return Err(invalid("search snapshot differs from replay"));
        }
        Ok(())
    }
}

fn search_id(number: NonZeroU64) -> Result<DocId, Error> {
    DocId::new(number.get().to_be_bytes()).context("encode search document number")
}

fn search_schema() -> Result<Schema, Error> {
    Schema::new(["title", "summary", "body", "tags", "author"]).context("create search schema")
}

fn project_search(cas: Arc<dyn Cas>, source: Cid<Bdasl>, rows: &Rows) -> Result<Index, Error> {
    let schema = search_schema()?;
    let mut index = Index::open_in_memory(schema.clone()).context("create FTS5 index")?;
    let mut updates = Vec::new();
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
        let document = schema
            .document([
                ("title", title.as_str()),
                ("summary", summary),
                ("body", &body),
                ("tags", &tags),
                ("author", &author),
            ])
            .context("project search fields")?;
        updates.push(Update {
            id: search_id(row.number)?,
            seq: 1,
            change: Change::Put {
                source: row.cid.into(),
                document,
            },
        });
    }
    index
        .apply(
            Checkpoint {
                seq: 1,
                source: source.into(),
            },
            updates,
        )
        .context("populate FTS5 index")?;
    Ok(index)
}

pub(super) fn build_search(
    cas: Arc<dyn Cas>,
    source: Cid<Bdasl>,
    rows: &Rows,
) -> Result<Cid<Bdasl>, Error> {
    let mut index = project_search(cas.clone(), source, rows)?;
    let snapshot = Cid::try_from(index.snapshot(&*cas).context("store SQLite snapshot")?)
        .context("type SQLite snapshot CID")?;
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
    use covalence_sqlite_search::Entry;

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
        let original = arena.search_snapshot().unwrap();
        let checkpoint = original.checkpoint().unwrap().unwrap();
        let id = search_id(NonZeroU64::MIN).unwrap();
        let Some(Entry::Live { seq, source }) = original.entry(&id).unwrap() else {
            panic!("missing original document");
        };
        let schema = search_schema().unwrap();
        let mut index = Index::open_in_memory(schema.clone()).unwrap();
        let mut updates = vec![Update {
            id: id.clone(),
            seq,
            change: Change::Put {
                source,
                document: schema
                    .document([
                        ("title", "Note"),
                        ("summary", ""),
                        ("body", body),
                        ("tags", ""),
                        ("author", "reader"),
                    ])
                    .unwrap(),
            },
        }];
        if extra {
            updates.push(Update {
                id: search_id(NonZeroU64::new(99).unwrap()).unwrap(),
                seq,
                change: Change::Put {
                    source,
                    document: schema.document([("body", "phantom")]).unwrap(),
                },
            });
        }
        index.apply(checkpoint, updates).unwrap();
        let snapshot = Cid::try_from(index.snapshot(&*arena.cas).unwrap()).unwrap();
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
        fields.insert("sqlite_index".into(), Value::Link(search));
        let head = commit.store(&*arena.cas).unwrap();
        let forged = Arena::open(arena.cas.clone(), head).unwrap();
        let altered = forged.search_snapshot().unwrap();
        assert_eq!(
            altered.checkpoint().unwrap(),
            original.checkpoint().unwrap()
        );
        assert_eq!(altered.entry(&id).unwrap(), original.entry(&id).unwrap());
        forged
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
    fn rejects_changed_tokens_with_matching_entry_metadata() {
        let arena = arena();
        arena.verify(LIMITS).unwrap();
        let forged = forge(&arena, "substitute", false);
        assert!(forged.search("original", 10).unwrap().is_empty());
        assert_eq!(forged.search("substitute", 10).unwrap().len(), 1);
        assert_rejected(&forged);
    }

    #[test]
    fn rejects_extra_document_with_an_existing_source_cid() {
        let arena = arena();
        assert_eq!(forge(&arena, "original", false).head(), arena.head());
        let forged = forge(&arena, "original", true);
        assert_eq!(
            forged.search("original", 10).unwrap(),
            arena.search("original", 10).unwrap()
        );
        let hits = forged.search("phantom", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id.as_bytes(), 99u64.to_be_bytes());
        assert_rejected(&forged);
    }
}
