use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

use covalence_app_lit::*;
use covalence_cas_car::{CarLimits, CarV2WriteOptions};
use covalence_cas_fs::{Directory, Entry, EntryKind, LeafMode};
use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{Commit, Limits, ObjectIndex};
use covalence_cas_trait::{Cas, PutDrisl};
use covalence_cas_xorb::{BlobManifest, XorbPackOptions, put_large_blob_bytes};
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::{DecodeProfile, Value};

const NOW: &str = "2026-01-01T00:00:00Z";
const LIMITS: Limits = Limits {
    blocks: 10_000,
    bytes: 50_000_000,
    rows: 10_000,
};

fn cas() -> Arc<dyn Cas> {
    Arc::new(MemoryCas::default())
}

fn rights() -> Rights {
    Rights {
        status: "open-access".into(),
        redistributable: true,
        license_spdx: Some("CC-BY-4.0".into()),
        note: None,
    }
}

fn status() -> EntityStatus {
    EntityStatus {
        state: EntityState::Active,
        merged_into: None,
        reason: None,
        updated_at: NOW.into(),
    }
}

fn generation() -> GenerationProvenance {
    GenerationProvenance {
        mode: GenerationMode::Human,
        model: None,
        harness: None,
        tool: None,
        prompt_or_recipe_cid: None,
        run_trace_cid: None,
    }
}

fn verification() -> VerificationStatus {
    VerificationStatus {
        status: ReviewState::Unreviewed,
        reviewed_by: None,
        reviewed_at: None,
        note: None,
    }
}

fn work(slug: &str, title: &str, work_kind: WorkKind) -> Work {
    Work {
        work_kind,
        slug: slug.into(),
        title: title.into(),
        title_key: title.to_lowercase(),
        abstract_text: Some("bibliographic topology".into()),
        issued_year: Some(2026),
        issued_date: vec![2026, 1, 1],
        venue: None,
        tags: vec!["geometry".into()],
        external_ids: ExternalIds::default(),
        book_meta: None,
        authors: vec![Contributor {
            family: Some("Example".into()),
            given: Some("Lin".into()),
            literal: None,
            name_key: "lin example".into(),
            role: ContributorRole::Author,
            orcid: None,
            affiliations: vec![],
        }],
        contributors: vec![],
        toc: vec![],
        bibtex: Some(BibtexRecord {
            key: slug.into(),
            entry: format!("@book{{{slug}}}"),
        }),
        csl: BTreeMap::new(),
        extra: BTreeMap::new(),
        artifacts: vec![],
        moria_record: None,
        moria_notes: None,
        moria_artifacts: None,
        rights_default: rights(),
        status: status(),
    }
}

fn note(store: &dyn Cas, slug: &str, text: &str, targets: Vec<AnchoredRef>) -> Note {
    let (body_link, body_inline) = ingest_body(store, text).unwrap();
    Note {
        slug: slug.into(),
        title: slug.into(),
        note_kind: NoteKind::Evergreen,
        targets,
        moria_work: None,
        body_format: BodyFormat::Markdown,
        body_inline,
        body_link,
        outbound_refs: vec![],
        author: "reader".into(),
        author_display: None,
        tags: vec!["geometry".into()],
        rights: rights(),
        generation: generation(),
        verification: verification(),
        status: status(),
        created_at: NOW.into(),
        updated_at: NOW.into(),
    }
}

fn distillation(store: &dyn Cas, sources: Vec<DistillationSource>) -> Distillation {
    let (body_link, body_inline) = ingest_body(store, "distilled topology [[the-book]]").unwrap();
    Distillation {
        slug: "digest".into(),
        title: "Digest".into(),
        summary: "A synthesis of topology".into(),
        distillation_kind: DistillationKind::ChapterDigest,
        sources,
        key_claims: vec![],
        assumptions: vec![],
        proof_or_method_sketch: None,
        open_questions: vec![],
        body_format: BodyFormat::Markdown,
        body_encoding: BodyEncoding::Raw,
        body_link,
        body_inline,
        outbound_refs: vec![],
        authored_by: "reader".into(),
        authored_by_display: None,
        tags: vec!["geometry".into()],
        rights: rights(),
        generation: generation(),
        verification: verification(),
        status: status(),
        created_at: NOW.into(),
        updated_at: NOW.into(),
    }
}

fn target(kind: EntityKind, slug: &str) -> EntityRef {
    EntityRef {
        object: object_id_for_slug(kind, slug),
        expected_profile: None,
    }
}

fn anchored(target: EntityRef) -> AnchoredRef {
    AnchoredRef {
        target,
        at_cut: None,
        locator: None,
    }
}

fn artifact(id: &str, stored: StoredArtifact) -> Artifact {
    Artifact {
        artifact_id: id.into(),
        role: "supplement".into(),
        filename: id.into(),
        mime: "application/octet-stream".into(),
        encoding: stored.encoding,
        content: stored.content,
        size: stored.size,
        blake3: stored.blake3,
        sha256: stored.sha256,
        version_label: None,
        source_url: None,
        retrieved_at: None,
        provenance: generation(),
        rights: rights(),
    }
}

fn number(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

fn list(arena: &Arena, kind: IndexKind, key: &str) -> Vec<i64> {
    let Some(Value::List(rows)) = arena.lookup(kind, key).unwrap() else {
        panic!("missing index row {kind:?}/{key}");
    };
    rows.into_iter()
        .map(|value| match value {
            Value::Integer(n) => n,
            _ => panic!("expected number"),
        })
        .collect()
}

#[test]
fn identities_and_identifier_normalization() {
    assert_eq!(
        default_domain_id(),
        DomainId(O256::from_array(
            *blake3::hash(b"hiloop.lit-arena.domain.v1").as_bytes()
        ))
    );
    assert_eq!(
        object_id_for_slug(EntityKind::Note, "sample"),
        ObjectId(O256::from_array(
            *blake3::hash(b"hiloop.lit-arena.note.v1:sample").as_bytes()
        ))
    );
    assert_eq!(
        normalize_doi("HTTPS://DOI.ORG/10.1000/ABC").as_deref(),
        Some("10.1000/abc")
    );
    assert_eq!(
        normalize_arxiv("https://arxiv.org/pdf/2401.00123v02.pdf"),
        Some(("2401.00123".into(), Some("2401.00123v2".into())))
    );
    assert_eq!(
        normalize_arxiv("arXiv:math.GT/0309136").unwrap().0,
        "math.gt/0309136"
    );
    assert_eq!(
        normalize_isbn("978-1-4028-9462-6").as_deref(),
        Some("9781402894626")
    );
    assert_eq!(
        normalize_isbn("0-306-40615-2").as_deref(),
        Some("0306406152")
    );
    assert!(normalize_isbn("not an ISBN").is_none());
    assert!(normalize_isbn("0-8044-2957-X").is_none());
}

#[test]
fn wire_round_trip_and_strict_validation() {
    let mut w = work("a", "A", WorkKind::Book);
    w.extra
        .insert("data".into(), Value::Bytes(vec![0, 255].into()));
    let value = w.to_value().unwrap();
    assert_eq!(
        Work::from_value(
            &Value::decode_with_profile(&value.encode().unwrap(), DecodeProfile::Bdasl).unwrap()
        )
        .unwrap(),
        w
    );
    assert!(Work::from_value(&value).is_ok());
    assert!(Note::from_value(&value).is_err());
    let json = serde_json::to_string(&w).unwrap();
    assert_eq!(serde_json::from_str::<Work>(&json).unwrap(), w);
    let yaml = serde_yaml::to_string(&w).unwrap();
    assert_eq!(serde_yaml::from_str::<Work>(&yaml).unwrap(), w);
    assert!(serde_json::from_str::<Work>(&json.replace(r#"{"$bytes":"AP8"}"#, "1.25")).is_err());
    assert!(Value::decode_with_profile(&[0xf9, 0x3c, 0x00], DecodeProfile::Bdasl).is_err());
    assert!(BatchManifest::from_json(r#"{"works":[],"works":[]}"#).is_err());
    assert!(BatchManifest::from_yaml("works: 1.2").is_err());
    assert!(BatchManifest::from_yaml("works: .nan").is_err());
    assert_eq!(Work::from_json(&json).unwrap(), w);
    assert_eq!(Work::from_yaml(&yaml).unwrap(), w);
    assert!(Work::from_yaml(&yaml.replace("$bytes: AP8", "$bytes: .inf")).is_err());
    assert!(distillation(&*cas(), vec![]).to_value().is_err());
    let mut invalid_note = note(
        &*cas(),
        "note",
        "",
        vec![AnchoredRef {
            target: target(EntityKind::Work, "a"),
            at_cut: None,
            locator: Some(Locator {
                bbox: Some(BBox {
                    page: 1,
                    x0_bp: 0,
                    x1_bp: 10001,
                    y0_bp: 0,
                    y1_bp: 2,
                }),
                ..Locator::default()
            }),
        }],
    );
    assert!(invalid_note.to_value().is_err());
    invalid_note.targets.clear();
    assert!(invalid_note.to_value().is_ok());
}

#[test]
fn book_collection_search_staleness_and_car_round_trip() {
    let store = cas();
    let domain = DomainId(O256::from_bytes("another domain"));
    let empty = Arena::create(store.clone(), domain).unwrap();
    let book_ref = target(EntityKind::Work, "the-book");
    let chapter_ref = target(EntityKind::Work, "chapter");
    let edition = target(EntityKind::Work, "second-edition");
    let translation = target(EntityKind::Work, "translation");
    let leaf = ingest_blob(&*store, b"file").unwrap();
    let dir = Directory::new(
        LeafMode::Bytes,
        vec![Entry {
            name: b"main.tex".as_slice().into(),
            kind: EntryKind::Leaf,
            cid: leaf.content,
        }],
    )
    .unwrap();
    let directory = ingest_directory(store.clone(), &dir).unwrap();
    let large = ingest_blob(&*store, &vec![42; RAW_ARTIFACT_LIMIT + 1]).unwrap();
    assert_eq!(large.encoding, ArtifactEncoding::Xorb);

    let mut book = work("the-book", "Algebraic topology", WorkKind::Book);
    book.external_ids.doi = Some("https://doi.org/10.1000/BOOK".into());
    book.external_ids.arxiv_base = Some("arXiv:2601.00123v2".into());
    book.external_ids.isbn_13 = Some("978-1-4028-9462-6".into());
    book.external_ids.isbn_10 = Some("1-4028-9462-7".into());
    book.book_meta = Some(BookMeta {
        edition: Some("First".into()),
        series: None,
        volume: None,
        issue: None,
        part: None,
        chapter_number: None,
        page_range: None,
        page_count: Some(320),
        publisher: Some("Example Press".into()),
        publisher_place: None,
        language: Some("en".into()),
    });
    book.artifacts = vec![
        artifact("leaf", leaf),
        artifact("tree", directory),
        artifact("large", large),
    ];
    book.toc = vec![TocEntry {
        id: "chapter".into(),
        level: 1,
        number: Some("7".into()),
        title: "Chapter".into(),
        page_start: Some(120),
        page_end: Some(140),
        artifact_id: Some("leaf".into()),
        child_work: Some(chapter_ref.object),
    }];

    let first = BatchManifest {
        works: vec![
            book.clone(),
            work("chapter", "Homology", WorkKind::Chapter),
            work("second-edition", "New edition", WorkKind::Book),
            work("translation", "Translated edition", WorkKind::Book),
        ],
        notes: vec![
            note(&*store, "standalone", "standalone topology", vec![]),
            note(
                &*store,
                "single",
                "Reading [[#1@p132]]",
                vec![anchored(book_ref.clone())],
            ),
            note(
                &*store,
                "multi",
                "See [[#1@ch7.sec40:p132]] and [[chapter]]",
                vec![anchored(book_ref.clone()), anchored(chapter_ref.clone())],
            ),
        ],
        relations: vec![
            Relation {
                from: translation.object,
                to: book_ref.object,
                kind: RelationKind::TranslationOf,
            },
            Relation {
                from: edition.object,
                to: book_ref.object,
                kind: RelationKind::EditionOf,
            },
        ],
        ..BatchManifest::default()
    };
    let json = serde_json::to_string(&first).unwrap();
    let head = empty
        .commit_batch(BatchManifest::from_json(&json).unwrap())
        .unwrap();
    let repeated = head.commit_batch(first).unwrap();
    assert_eq!(head.head(), repeated.head());
    assert_eq!(head.domain(), domain);
    assert_eq!(head.identify(number(1)).unwrap(), Some(book_ref.object));
    assert_eq!(head.number(chapter_ref.object).unwrap(), Some(number(2)));
    assert_eq!(
        head.number(target(EntityKind::Note, "multi").object)
            .unwrap(),
        Some(number(7))
    );

    let Some(Entity::Note(multi)) = head.get(target(EntityKind::Note, "multi").object).unwrap()
    else {
        panic!("missing note");
    };
    let r = multi.outbound_refs[0].resolved.as_ref().unwrap();
    let locator = r.locator.as_ref().unwrap();
    assert_eq!(
        (
            locator.chapter.as_deref(),
            locator.section.as_deref(),
            locator.page_start
        ),
        (Some("7"), Some("40"), Some(132))
    );
    assert_eq!(r.target.object, book_ref.object);
    assert_eq!(multi.targets.len(), 2);
    assert_eq!(
        parse_inline_refs("[[#0]] [[#1@bad]] [[#9]] [[slug]]")
            .iter()
            .map(|r| r.token.as_str())
            .collect::<Vec<_>>(),
        ["#9", "slug"]
    );

    let cut = head.cite(book_ref.object).unwrap().unwrap();
    let source = DistillationSource {
        target: book_ref.clone(),
        at_cut: cut,
        locator: None,
        role: SourceRole::PrimarySource,
        artifact_blake3: Some(leaf.blake3),
    };
    let digest = distillation(&*store, vec![source]);
    let digest_ref = target(EntityKind::Distillation, "digest");
    let collection = Collection {
        slug: "reading-list".into(),
        title: "Reading list".into(),
        description: "Topology bibliography".into(),
        items: [
            book_ref.clone(),
            target(EntityKind::Note, "standalone"),
            digest_ref.clone(),
        ]
        .into_iter()
        .map(|target| CollectionItem {
            target,
            at_cut: None,
            locator: None,
            note: None,
        })
        .collect(),
        curator: "reader".into(),
        guide_link: None,
        moria_record: None,
        tags: vec!["geometry".into()],
        rights: rights(),
        status: status(),
        created_at: NOW.into(),
        updated_at: NOW.into(),
    };
    let second = BatchManifest {
        distillations: vec![digest.clone()],
        collections: vec![collection],
        ..BatchManifest::default()
    };
    let mut session = head.session();
    *session.batch_mut() =
        BatchManifest::from_yaml(&serde_yaml::to_string(&second).unwrap()).unwrap();
    let head = session.commit().unwrap();
    assert_eq!(
        head.check_stale(&digest).unwrap()[0].status,
        Staleness::Fresh
    );
    assert_eq!(
        empty.check_stale(&digest).unwrap()[0].status,
        Staleness::MissingSource
    );
    assert_eq!(head.number(digest_ref.object).unwrap(), Some(number(8)));
    assert_eq!(list(&head, IndexKind::Doi, "10.1000/book"), [1]);
    assert_eq!(list(&head, IndexKind::Arxiv, "2601.00123"), [1]);
    assert_eq!(list(&head, IndexKind::Isbn, "9781402894626"), [1]);
    let hex = |digest: [u8; 32]| digest.map(|b| format!("{b:02x}")).concat();
    assert_eq!(
        list(&head, IndexKind::ArtifactBlake3, &hex(large.blake3)),
        [1]
    );
    assert_eq!(
        list(&head, IndexKind::ArtifactSha256, &hex(directory.sha256)),
        [1]
    );
    assert_eq!(list(&head, IndexKind::Bibkey, "the-book"), [1]);
    assert_eq!(list(&head, IndexKind::Slug, "digest"), [8]);
    assert_eq!(list(&head, IndexKind::Author, "lin example"), [1, 2, 3, 4]);
    assert_eq!(
        list(&head, IndexKind::Tag, "geometry"),
        (1..=9).collect::<Vec<_>>()
    );
    assert_eq!(list(&head, IndexKind::Kind, "work:chapter"), [2]);
    assert_eq!(list(&head, IndexKind::Collection, "9"), [1, 5, 8]);
    let Some(Value::Map(neighborhood)) = head.lookup(IndexKind::Backlinks, "1").unwrap() else {
        panic!("missing backlinks");
    };
    assert!(matches!(&neighborhood["inbound"], Value::List(rows) if rows.len() == 10));
    assert!(matches!(&neighborhood["outbound"], Value::List(rows) if rows.is_empty()));
    assert!(head.relations().unwrap().edges.contains(&Relation {
        from: chapter_ref.object,
        to: book_ref.object,
        kind: RelationKind::PartOf
    }));
    let hits = head.search("topology", 30).unwrap();
    let hit_numbers: Vec<_> = hits
        .iter()
        .map(|hit| u64::from_be_bytes(hit.position.id.as_bytes().try_into().unwrap()))
        .collect();
    assert!(hit_numbers.contains(&1) && hit_numbers.contains(&5) && hit_numbers.contains(&8));
    head.verify(LIMITS).unwrap();
    verify_indexes(store.clone(), head.head()).unwrap();

    let archive = head.export_car(&CarV2WriteOptions::default()).unwrap();
    let imported = Arena::import_car(cas(), &archive[..], &CarLimits::default(), LIMITS).unwrap();
    assert_eq!(imported.head(), head.head());
    assert_eq!(imported.search("topology", 30).unwrap().len(), hits.len());
    assert!(
        Arena::import_car(
            cas(),
            &archive[..archive.len() / 2],
            &CarLimits::default(),
            LIMITS
        )
        .is_err()
    );
    assert!(
        Arena::import_car(
            cas(),
            &archive[..],
            &CarLimits::default(),
            Limits {
                blocks: 1,
                ..LIMITS
            }
        )
        .is_err()
    );

    book.title = "Revised topology".into();
    let changed = head
        .commit_batch(BatchManifest {
            works: vec![book],
            ..BatchManifest::default()
        })
        .unwrap();
    assert!(matches!(
        changed.check_stale(&digest).unwrap()[0].status,
        Staleness::Stale { .. }
    ));
}

#[test]
fn dedup_and_failed_batches_preserve_head() {
    let store = cas();
    let empty = Arena::create(store.clone(), default_domain_id()).unwrap();
    let mut a = work("first", "First", WorkKind::Paper);
    a.external_ids.doi = Some("10.1000/one".into());
    let mut b = work("second", "Second", WorkKind::Paper);
    b.external_ids.isbn_10 = Some("0306406152".into());
    let first = empty
        .commit_batch(BatchManifest {
            works: vec![a.clone(), b.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    let mut ambiguous = a.clone();
    ambiguous.external_ids.isbn_10 = b.external_ids.isbn_10;
    assert!(
        first
            .commit_batch(BatchManifest {
                works: vec![ambiguous],
                ..BatchManifest::default()
            })
            .is_err()
    );
    assert!(
        first
            .commit_batch(BatchManifest {
                notes: vec![note(&*store, "invalid", "[[#500]]", vec![])],
                ..BatchManifest::default()
            })
            .is_err()
    );
    assert_eq!(first.identify(number(3)).unwrap(), None);
    a.slug = "renamed".into();
    let renamed = first
        .commit_batch(BatchManifest {
            works: vec![a.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    assert_eq!(
        renamed.identify(number(1)).unwrap(),
        first.identify(number(1)).unwrap()
    );
    assert_eq!(renamed.identify(number(3)).unwrap(), None);
    assert_eq!(list(&renamed, IndexKind::Slug, "renamed"), [1]);
    assert_eq!(
        renamed
            .commit_batch(BatchManifest {
                works: vec![a],
                ..BatchManifest::default()
            })
            .unwrap()
            .head(),
        renamed.head()
    );
}

#[test]
fn renamed_work_rejects_reuse_of_its_derived_identity() {
    let empty = Arena::create(cas(), default_domain_id()).unwrap();
    let mut original = work("original", "Original", WorkKind::Paper);
    original.external_ids.doi = Some("10.1000/rename".into());
    let first = empty
        .commit_batch(BatchManifest {
            works: vec![original.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    original.slug = "renamed".into();
    let renamed = first
        .commit_batch(BatchManifest {
            works: vec![original],
            ..BatchManifest::default()
        })
        .unwrap();
    assert!(matches!(
        renamed.commit_batch(BatchManifest {
            works: vec![work("original", "New work", WorkKind::Paper)],
            ..BatchManifest::default()
        }),
        Err(Error::Invalid {
            reason: "derived object identity is already in use"
        })
    ));
    assert_eq!(
        renamed.identify(number(1)).unwrap(),
        first.identify(number(1)).unwrap()
    );
    assert_eq!(list(&renamed, IndexKind::Slug, "renamed"), [1]);
}

#[test]
fn batch_keeps_original_identity_keys_until_all_updates_are_resolved() {
    let empty = Arena::create(cas(), default_domain_id()).unwrap();
    let mut original = work("original", "Original", WorkKind::Paper);
    original.external_ids.doi = Some("10.1000/rename".into());
    let first = empty
        .commit_batch(BatchManifest {
            works: vec![original.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    let update = work("original", "Update without DOI", WorkKind::Paper);
    original.slug = "renamed".into();
    let renamed = first
        .commit_batch(BatchManifest {
            works: vec![update.clone(), original.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    let reversed = first
        .commit_batch(BatchManifest {
            works: vec![original, update],
            ..BatchManifest::default()
        })
        .unwrap();
    for arena in [&renamed, &reversed] {
        assert_eq!(
            arena.identify(number(1)).unwrap(),
            first.identify(number(1)).unwrap()
        );
        assert_eq!(arena.identify(number(2)).unwrap(), None);
    }
    assert_eq!(list(&renamed, IndexKind::Slug, "renamed"), [1]);
    assert_eq!(list(&reversed, IndexKind::Slug, "original"), [1]);
}

#[test]
fn xorb_verification_rejects_repeated_slices_over_the_decoded_limit() {
    let store = cas();
    let (packed, _) =
        put_large_blob_bytes(&*store, &[42; 64 * 1024], &XorbPackOptions::default()).unwrap();
    let slice = &packed.slices()[0];
    let repeats = (1024 * 1024 * 1024 / slice.uncompressed_len + 1) as usize;
    let size = repeats as u64 * slice.uncompressed_len;
    let repeated =
        BlobManifest::new(packed.blob_cid(), size, vec![slice.clone(); repeats]).unwrap();
    let content = store.put_bdasl(repeated.encode().unwrap()).unwrap();
    let repeated = artifact(
        "repeated",
        StoredArtifact {
            encoding: ArtifactEncoding::Xorb,
            content,
            size,
            blake3: [0; 32],
            sha256: [0; 32],
        },
    );
    assert!(matches!(
        verify_artifact(store, &repeated),
        Err(Error::Invalid {
            reason: "Xorb decoded byte verification limit exceeded"
        })
    ));
}

#[test]
fn swapped_index_cid_fails_replay() {
    let store = cas();
    let arena = Arena::create(store.clone(), default_domain_id()).unwrap();
    let mut commit = Commit::open(&*store, arena.head()).unwrap();
    let Value::Map(fields) = &mut commit.metadata else {
        panic!("expected metadata");
    };
    let Some(Value::Map(indexes)) = fields.get_mut("indexes") else {
        panic!("expected index map");
    };
    indexes.insert(
        "by_doi".into(),
        Value::Link(arena.index_cid(IndexKind::Slug)),
    );
    let wrong: Cid<Bdasl> = commit.store(&*store).unwrap();
    assert!(verify_indexes(store, wrong).is_err());
}

#[test]
fn references_between_notes_and_to_self_are_retry_safe() {
    let store = cas();
    let empty = Arena::create(store.clone(), default_domain_id()).unwrap();
    let batch = BatchManifest {
        notes: vec![
            note(&*store, "first", "[[second]] and [[#1]]", vec![]),
            note(&*store, "second", "[[first]]", vec![]),
        ],
        ..BatchManifest::default()
    };
    let head = empty.commit_batch(batch.clone()).unwrap();
    assert_eq!(head.relations().unwrap().edges.len(), 3);
    head.verify(LIMITS).unwrap();
    assert_eq!(head.head(), head.commit_batch(batch).unwrap().head());
}

#[test]
fn commit_rejects_unverified_citations_and_artifacts() {
    let store = cas();
    let empty = Arena::create(store.clone(), default_domain_id()).unwrap();
    let mut book = work("the-book", "The book", WorkKind::Book);
    let bytes = ingest_blob(&*store, b"artifact").unwrap();
    let mut artifact = artifact("file", bytes);
    artifact.sha256[0] ^= 1;
    book.artifacts = vec![artifact];
    assert!(
        empty
            .commit_batch(BatchManifest {
                works: vec![book.clone()],
                ..BatchManifest::default()
            })
            .is_err()
    );
    book.artifacts[0].sha256 = bytes.sha256;
    let arena = empty
        .commit_batch(BatchManifest {
            works: vec![book.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    let target = target(EntityKind::Work, "the-book");
    let cut = arena.cite(target.object).unwrap().unwrap();
    let mut source = DistillationSource {
        target,
        at_cut: cut.clone(),
        locator: None,
        role: SourceRole::PrimarySource,
        artifact_blake3: Some([0; 32]),
    };
    let batch = |source| BatchManifest {
        distillations: vec![distillation(&*store, vec![source])],
        ..BatchManifest::default()
    };
    assert!(arena.commit_batch(batch(source.clone())).is_err());
    source.artifact_blake3 = Some(bytes.blake3);
    source.at_cut.commit = empty.head();
    assert!(arena.commit_batch(batch(source.clone())).is_err());
    source.at_cut = cut;
    assert!(arena.commit_batch(batch(source.clone())).is_ok());

    // The historical record claims the pinned digest but links to different bytes.
    book.artifacts[0].content = ingest_blob(&*store, b"changed content").unwrap().content;
    let mut historical = Commit::open(&*store, arena.head()).unwrap();
    let state = ObjectIndex::open(store.clone(), historical.state)
        .unwrap()
        .put(source.target.object, &book.to_value().unwrap())
        .unwrap();
    historical.state = state.root();
    source.at_cut.commit = historical.store(&*store).unwrap();
    source.at_cut.value = state.content_cid(source.target.object).unwrap().unwrap();
    assert!(matches!(
        arena.commit_batch(batch(source)),
        Err(Error::Invalid {
            reason: "artifact size, layout or digest mismatch"
        })
    ));
}
