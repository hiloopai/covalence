use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::Limits;
use covalence_cas_trait::Cas;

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
        rights_default: rights(),
        moria_artifacts: None,
        moria_notes: None,
        moria_record: None,
        status: status(),
    }
}

fn target(kind: EntityKind, slug: &str) -> EntityRef {
    EntityRef {
        object: object_id_for_slug(kind, slug),
        expected_profile: None,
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
        retrieved_at: None,
        source_url: None,
        provenance: generation(),
        rights: rights(),
    }
}
use crate::*;

#[test]
fn incremental_derived_roots_match_full_replay() {
    let store = cas();
    let empty = Arena::create(store.clone(), default_domain_id()).unwrap();
    let numbered_work = |n| {
        work(
            &format!("work-{n}"),
            &format!("Catalog work {n}"),
            WorkKind::Book,
        )
    };
    let first = object_id_for_slug(EntityKind::Work, "work-1");
    let second = target(EntityKind::Work, "work-2");
    let mut updated = numbered_work(1);
    updated.external_ids.doi = Some("10.1000/stable".into());
    updated.external_ids.arxiv_base = Some("2601.00123".into());
    updated.external_ids.isbn_13 = Some("9781402894626".into());
    updated.artifacts = vec![artifact("before", ingest_blob(&*store, b"before").unwrap())];
    updated.tags.push("old-tag".into());

    let mut collection = Collection {
        slug: "selection".into(),
        title: "Selection".into(),
        description: "Picked works".into(),
        items: vec![],
        curator: "reader".into(),
        guide_link: None,
        moria_record: None,
        tags: vec![],
        rights: rights(),
        status: status(),
        created_at: NOW.into(),
        updated_at: NOW.into(),
    };
    let cold = empty
        .commit_batch(BatchManifest {
            works: std::iter::once(updated.clone())
                .chain((2..=200).map(numbered_work))
                .collect(),
            collections: vec![collection.clone()],
            ..BatchManifest::default()
        })
        .unwrap();
    cold.verify_indexes().unwrap();
    for selector in [
        "#1",
        &first.0.to_string(),
        "work-1",
        "https://doi.org/10.1000/STABLE",
        "arXiv:2601.00123v2",
        "isbn:978-1-4028-9462-6",
    ] {
        assert_eq!(cold.identify_selector(selector).unwrap(), Some(first));
    }
    assert_eq!(cold.identify_selector("missing").unwrap(), None);
    let tagged = cold.lookup_ids(IndexKind::Tag, "old-tag").unwrap();
    assert_eq!(tagged, [first]);
    assert_eq!(cold.get(tagged[0]).unwrap().unwrap().slug(), "work-1");
    let hits = cold.search_ids("catalog", 3).unwrap();
    assert_eq!(hits.len(), 3);
    for id in hits {
        assert!(matches!(cold.get(id).unwrap(), Some(Entity::Work(_))));
    }

    let plus_one = cold
        .commit_batch(BatchManifest {
            works: vec![numbered_work(201)],
            ..BatchManifest::default()
        })
        .unwrap();
    plus_one.verify_indexes().unwrap();
    let plus_fifty = plus_one
        .commit_batch(BatchManifest {
            works: (202..=251).map(numbered_work).collect(),
            ..BatchManifest::default()
        })
        .unwrap();
    plus_fifty.verify_indexes().unwrap();

    updated.slug = "renamed-work".into();
    updated.work_kind = WorkKind::Chapter;
    updated.authors[0].name_key = "jules example".into();
    updated.tags = vec!["new-tag".into()];
    updated.external_ids.arxiv_base = Some("2601.00456".into());
    updated.external_ids.isbn_13 = None;
    updated.bibtex = None;
    updated.artifacts = vec![artifact("after", ingest_blob(&*store, b"after").unwrap())];
    collection.items.push(CollectionItem {
        target: second.clone(),
        at_cut: None,
        locator: None,
        note: None,
    });
    let edited = plus_fifty
        .commit_batch(BatchManifest {
            works: vec![updated.clone()],
            collections: vec![collection.clone()],
            relations: vec![Relation {
                from: first,
                to: second.object,
                kind: RelationKind::Cites,
            }],
            ..BatchManifest::default()
        })
        .unwrap();
    edited.verify_indexes().unwrap();
    assert_eq!(edited.identify_selector("work-1").unwrap(), None);
    assert_eq!(
        edited.identify_selector("renamed-work").unwrap(),
        Some(first)
    );
    assert_eq!(edited.identify_selector("#1").unwrap(), Some(first));
    assert_eq!(
        edited
            .lookup_ids(IndexKind::Author, "jules example")
            .unwrap(),
        [first]
    );

    updated.status.state = EntityState::Retracted;
    updated.status.reason = Some("withdrawn".into());
    updated.tags.clear();
    updated.artifacts.clear();
    collection.items.clear();
    let retracted = edited
        .commit_batch(BatchManifest {
            works: vec![updated],
            collections: vec![collection],
            ..BatchManifest::default()
        })
        .unwrap();
    retracted.verify(LIMITS).unwrap();
    assert_eq!(retracted.identify_selector("#1").unwrap(), Some(first));
    assert!(
        retracted
            .lookup_ids(IndexKind::Tag, "new-tag")
            .unwrap()
            .is_empty()
    );
}
