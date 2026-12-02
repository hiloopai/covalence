use std::{fs, path::Path, sync::Arc};

use covalence_app_lit::{
    Arena, ArenaLimits, ArtifactEncoding, Entity, IngestManifest, IngestResult, MoriaImportOptions,
    RelationKind, ReviewState, Staleness, VerificationStatus, WorkKind, default_domain_id,
    export_moria_dir, import_moria_dir,
};
use covalence_cas_car::{CarLimits, CarV2WriteOptions};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::GetExt;
use serde_json::json;
use sha2::{Digest, Sha256};

const LIMITS: ArenaLimits = ArenaLimits {
    blocks: 10_000,
    bytes: 256 * 1024 * 1024,
    rows: 10_000,
};

fn apply(arena: &Arena, dir: &Path, text: &str, preview: bool) -> IngestResult {
    arena
        .apply_manifest(IngestManifest::parse(text).unwrap(), dir, preview)
        .unwrap()
}

fn entity(arena: &Arena, selector: &str) -> Entity {
    arena
        .get(arena.resolve_selector(selector).unwrap().0)
        .unwrap()
        .unwrap()
}

#[test]
fn dry_run_results_keep_the_original_store_for_later_writes() {
    let store = Arc::new(MemoryCas::default());
    let root = Arena::create(store.clone(), default_domain_id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let manifest = r#"
schema: vc.cov.lit.ingest-manifest.v1
works: [{slug: first, title: First, work_kind: paper}]
"#;
    let manifest_preview = apply(&root, dir.path(), manifest, true);
    let moria_preview = import_moria_dir(
        &root,
        dir.path(),
        MoriaImportOptions {
            dry_run: true,
            ..MoriaImportOptions::default()
        },
    )
    .unwrap();
    for (preview, slug) in [(manifest_preview, "manifest"), (moria_preview, "moria")] {
        assert_eq!(preview.arena.head(), root.head());
        let mutation = manifest.replace("first", slug);
        let committed = apply(&preview.arena, dir.path(), &mutation, false);
        assert_ne!(committed.arena.head(), root.head());
        Arena::open(store.clone(), committed.arena.head())
            .unwrap()
            .verify(LIMITS)
            .unwrap();
    }
}

#[test]
fn manifest_compiles_human_selectors_and_local_content() {
    let cas = Arc::new(MemoryCas::default());
    let root = Arena::create(cas.clone(), default_domain_id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("mechanics.pdf"), b"reference material").unwrap();
    fs::create_dir(dir.path().join("source")).unwrap();
    fs::write(dir.path().join("source/main.tex"), b"source").unwrap();
    fs::write(dir.path().join("note.md"), "[[#1@p91-95]]").unwrap();
    fs::write(
        dir.path().join("claims.yml"),
        "- id: c1\n  kind: theorem\n  statement_markdown: A statement\n",
    )
    .unwrap();

    let manifest = r#"
schema: vc.cov.lit.ingest-manifest.v1
commit_message: Add mechanics reading
works:
  - work_kind: book
    title: '  Classical   Mechanics  '
    issued_date: [1976]
    external_ids: { isbn13: '978-0-7506-2896-9' }
    book_meta: { pages: '1-200' }
    authors: [{family: Landau, given: L. D.}]
    toc: [{id: ch7, level: 1, title: Canonical Equations, page_start: 91, page_end: 95}]
    artifacts:
      - {path: mechanics.pdf, role: primary_pdf}
      - {path: source, role: latex_source}
    collections: [physics]
  - slug: equations
    work_kind: chapter
    title: Equations
    relations: [{kind: chapter_of, target: '#1'}]
  - slug: cited-paper
    work_kind: paper
    title: A paper
    external_ids: {doi: 'https://doi.org/10.1234/TEST', arxiv: '2401.00001v3'}
notes:
  - {slug: evergreen, title: Evergreen, note_kind: evergreen, body: Unpinned prose, author: staff}
  - slug: reading
    title: Reading
    note_kind: reading_note
    body_file: note.md
    author: staff
    targets: ['#1@ch7.sec40:p132', 'doi:10.1234/TEST@eq3.14', 'arxiv:2401.00001v3@p91-95']
distillations:
  - slug: digest
    title: Mechanics digest
    distillation_kind: chapter_digest
    body: An argument
    author: staff
    claims_file: claims.yml
    sources: [{target: 'isbn:978-0-7506-2896-9@p91', role: primary}]
collections:
  - {slug: physics, title: Physics, guide_body: Reading guide, add_items: [reading]}
relations:
  - {from: cited-paper, kind: cites, to: equations}
"#;

    let preview = apply(&root, dir.path(), manifest, true);
    assert_eq!(preview.arena.head(), root.head());
    assert_eq!(preview.assigned.len(), 7);
    for assigned in preview.assigned {
        let cid: covalence_lib_cid::Cid = assigned.value_cid.into();
        assert!(cas.get_fact(&cid).unwrap().is_none());
    }
    let result = apply(&root, dir.path(), manifest, false);
    let arena = result.arena;
    assert_eq!(result.counts.works, 3);
    assert_ne!(arena.head(), root.head());
    let Entity::Work(book) = entity(&arena, "#1") else {
        panic!()
    };
    assert_eq!(book.work_kind, WorkKind::Book);
    assert_eq!(book.slug, "classical-mechanics");
    assert_eq!(book.title_key, "classical mechanics");
    assert_eq!(book.external_ids.isbn_13.as_deref(), Some("9780750628969"));
    assert_eq!(book.issued_year, Some(1976));
    assert_eq!(book.toc[0].id, "ch7");
    assert_eq!(book.authors[0].name_key, "landau l. d.");
    assert_eq!(book.artifacts[0].mime, "application/pdf");
    assert_eq!(book.artifacts[1].encoding, ArtifactEncoding::FsDir);
    assert_eq!(book.rights_default.status, "private-reference");
    let Entity::Note(note) = entity(&arena, "reading") else {
        panic!()
    };
    assert_eq!(note.rights.status, "staff-internal");
    assert_eq!(note.targets.len(), 3);
    assert_ne!(note.targets[0].at_cut.as_ref().unwrap().commit, root.head());
    assert_eq!(
        note.targets[0].locator.as_ref().unwrap().page_start,
        Some(132)
    );
    assert_eq!(
        note.targets[1]
            .locator
            .as_ref()
            .unwrap()
            .equation_label
            .as_deref(),
        Some("3.14")
    );
    assert_eq!(note.targets[2].locator.as_ref().unwrap().page_end, Some(95));
    let Entity::Note(evergreen) = entity(&arena, "evergreen") else {
        panic!()
    };
    assert!(evergreen.targets.is_empty());
    let Entity::Distillation(digest) = entity(&arena, "digest") else {
        panic!()
    };
    assert_eq!(digest.key_claims[0].id, "c1");
    assert_eq!(
        arena.check_stale(&digest).unwrap()[0].status,
        Staleness::Fresh
    );
    let Entity::Collection(collection) = entity(&arena, "physics") else {
        panic!()
    };
    assert_eq!(collection.items.len(), 2);
    assert!(collection.guide_link.is_some());
    assert!(
        arena
            .relations()
            .unwrap()
            .edges
            .iter()
            .any(|edge| edge.kind == RelationKind::PartOf)
    );
    arena.verify(LIMITS).unwrap();

    let number = arena.resolve_selector("#1").unwrap().0.0.to_string();
    let manifest = format!(
        r#"
schema: vc.cov.lit.ingest-manifest.v1
collections: [{{slug: physics, remove_items: ['{number}', reading]}}]
notes: [{{slug: newer, title: Newer, note_kind: reading_note, targets: ['{number}'], body: Existing target, author: staff}}]
"#
    );
    let updated = apply(&arena, dir.path(), &manifest, false).arena;
    let Entity::Collection(collection) = entity(&updated, "physics") else {
        panic!()
    };
    assert!(collection.items.is_empty());
    let Entity::Note(note) = entity(&updated, "newer") else {
        panic!()
    };
    assert_eq!(
        note.targets[0].at_cut.as_ref().unwrap().commit,
        arena.head()
    );
}

#[test]
fn distillation_refresh_classifies_changes_and_preserves_reviews() {
    let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("paper.pdf"), b"original").unwrap();
    let work = r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - slug: paper
    work_kind: paper
    title: Paper
    artifacts: [{path: paper.pdf, role: primary_pdf}]
"#;
    let first = apply(
        &arena,
        dir.path(),
        &format!(
            "{work}{}",
            r#"
distillations:
  - slug: synthesis
    title: Synthesis
    distillation_kind: single_work_distillation
    body: Body
    author: staff
    sources: [{target: '#1', role: supporting}]
"#
        ),
        false,
    )
    .arena;
    let reviewed = first
        .verify_distillation(
            "synthesis",
            VerificationStatus {
                status: ReviewState::HumanVerified,
                note: Some("Checked".into()),
                reviewed_by: Some("reader".into()),
                reviewed_at: None,
            },
        )
        .unwrap();
    let tagged = apply(
        &reviewed,
        dir.path(),
        &format!("{work}    tags: [logic]\n"),
        false,
    )
    .arena;
    let Entity::Distillation(digest) = entity(&tagged, "synthesis") else {
        panic!()
    };
    assert!(matches!(
        tagged.check_stale(&digest).unwrap()[0].status,
        Staleness::MetadataDrift { .. }
    ));
    let refreshed = tagged
        .refresh_distillation_cuts("synthesis", false)
        .unwrap();
    let Entity::Distillation(digest) = entity(&refreshed, "synthesis") else {
        panic!()
    };
    assert_eq!(digest.verification.status, ReviewState::HumanVerified);
    assert_eq!(digest.sources[0].at_cut.commit, tagged.head());
    assert_eq!(
        refreshed.check_stale(&digest).unwrap()[0].status,
        Staleness::Fresh
    );
    fs::write(dir.path().join("paper.pdf"), b"materially changed").unwrap();
    let changed = apply(&refreshed, dir.path(), work, false).arena;
    assert!(matches!(
        changed.check_stale(&digest).unwrap()[0].status,
        Staleness::Stale { .. }
    ));
    assert!(
        changed
            .refresh_distillation_cuts("synthesis", false)
            .is_err()
    );
    let forced = changed
        .refresh_distillation_cuts("synthesis", true)
        .unwrap();
    let Entity::Distillation(digest) = entity(&forced, "synthesis") else {
        panic!()
    };
    assert_eq!(
        forced.check_stale(&digest).unwrap()[0].status,
        Staleness::Fresh
    );
    forced.verify(LIMITS).unwrap();
}

#[test]
fn distillation_source_changes_require_a_forced_downstream_refresh() {
    let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = apply(
        &arena,
        dir.path(),
        r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: first, title: First, work_kind: paper}
  - {slug: second, title: Second, work_kind: paper}
distillations:
  - slug: synthesis
    title: Synthesis
    distillation_kind: single_work_distillation
    body: Same body
    author: reader
    sources: [{target: first, role: supporting}]
"#,
        false,
    )
    .arena;
    let first = apply(
        &first,
        dir.path(),
        r#"
schema: vc.cov.lit.ingest-manifest.v1
distillations:
  - slug: downstream
    title: Downstream synthesis
    distillation_kind: single_work_distillation
    body: Downstream body
    author: reader
    sources: [{target: synthesis, role: supporting}]
"#,
        false,
    )
    .arena;
    let Entity::Distillation(downstream) = entity(&first, "downstream") else {
        panic!()
    };
    assert_eq!(
        first.check_stale(&downstream).unwrap()[0].status,
        Staleness::Fresh
    );
    let changed = apply(
        &first,
        dir.path(),
        r#"
schema: vc.cov.lit.ingest-manifest.v1
distillations:
  - slug: synthesis
    title: Synthesis
    distillation_kind: single_work_distillation
    body: Same body
    author: reader
    sources: [{target: second, role: supporting}]
"#,
        false,
    )
    .arena;
    let Entity::Distillation(downstream) = entity(&changed, "downstream") else {
        panic!()
    };
    assert!(matches!(
        changed.check_stale(&downstream).unwrap()[0].status,
        Staleness::Stale { .. }
    ));
    assert!(
        changed
            .refresh_distillation_cuts("downstream", false)
            .is_err()
    );
    assert!(
        changed
            .refresh_distillation_cuts("downstream", true)
            .is_ok()
    );
}

#[test]
fn manifest_pins_existing_sources_updated_in_the_same_batch() {
    let root = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = apply(
        &root,
        dir.path(),
        r#"
schema: vc.cov.lit.ingest-manifest.v1
works: [{slug: paper, title: Original, work_kind: paper}]
"#,
        false,
    )
    .arena;
    let updated = apply(
        &first,
        dir.path(),
        r#"
schema: vc.cov.lit.ingest-manifest.v1
works: [{slug: paper, title: Revised, work_kind: paper}]
distillations:
  - slug: synthesis
    title: Synthesis
    distillation_kind: single_work_distillation
    body: Revised source
    author: reader
    sources: [{target: paper, role: supporting}]
"#,
        false,
    )
    .arena;
    let Entity::Distillation(synthesis) = entity(&updated, "synthesis") else {
        panic!()
    };
    assert_eq!(
        updated.check_stale(&synthesis).unwrap()[0].status,
        Staleness::Fresh
    );
    updated.verify(LIMITS).unwrap();
}

#[test]
fn changing_note_kind_or_targets_requires_a_forced_downstream_refresh() {
    let root = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = apply(&root, dir.path(), r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: first, title: First, work_kind: paper}
  - {slug: second, title: Second, work_kind: paper}
notes:
  - {slug: source, title: Source, note_kind: reading_note, author: reader, body: Same, targets: [first]}
"#, false).arena;
    let first = apply(
        &first,
        dir.path(),
        r#"
schema: vc.cov.lit.ingest-manifest.v1
distillations:
  - slug: synthesis
    title: Synthesis
    distillation_kind: single_work_distillation
    body: Synthesis
    author: reader
    sources: [{target: source, role: supporting}]
"#,
        false,
    )
    .arena;
    for (kind, target) in [("evergreen", "first"), ("reading_note", "second")] {
        let changed = apply(&first, dir.path(), &format!(
            "schema: vc.cov.lit.ingest-manifest.v1
notes:
  - {{slug: source, title: Source, note_kind: {kind}, author: reader, body: Same, targets: [{target}]}}
"
        ), false).arena;
        let Entity::Distillation(synthesis) = entity(&changed, "synthesis") else {
            panic!()
        };
        assert!(matches!(
            changed.check_stale(&synthesis).unwrap()[0].status,
            Staleness::Stale { .. }
        ));
        assert!(
            changed
                .refresh_distillation_cuts("synthesis", false)
                .is_err()
        );
    }
}

fn file_record(path: &str, bytes: &[u8]) -> serde_json::Value {
    json!({
        "path": path, "size": bytes.len(), "mime": "application/octet-stream",
        "sha256": Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "blake3": blake3::hash(bytes).to_hex().to_string(),
        "source_url": "https://example.com/archive", "retrieved": "2026-10-15",
        "rights": {"status": "private-reference", "redistributable": false, "note": "archive only"}
    })
}

#[test]
fn moria_round_trips_original_records_and_bytes_through_car() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("input");
    let work_dir = input.join("works/archive");
    fs::create_dir_all(work_dir.join("assets")).unwrap();
    fs::create_dir_all(input.join("collections")).unwrap();
    let small = [0, 1, 4, 128, 255];
    let large = vec![0xf1; 2 * 1024 * 1024 + 13];
    fs::write(work_dir.join("assets/raw.bin"), small).unwrap();
    fs::write(work_dir.join("assets/chunked.bin"), &large).unwrap();
    fs::write(
        work_dir.join("notes.md"),
        "# Reading\r\nPreserve the newlines.\n",
    )
    .unwrap();
    let paper = json!({
        "schema": "moria.paper.v1", "id": "archive",
        "csl": {"type": "book", "title": "Archived book", "author": [{"literal": "A. Writer"}],
                "issued": {"date-parts": [[1990]]}, "ISBN": "978-0-7506-2896-9", "DOI": "10.0123/book",
                "other-field": {"unusual": 0.25}},
        "bibtex": {"key": "writer90", "entry": "@book{writer90}"},
        "files": [file_record("assets/raw.bin", &small), file_record("assets/chunked.bin", &large)],
        "collections": ["topic"], "extra": {"rating": 3.125},
        "future-field": {"preserved": true},
    });
    let metadata = serde_json::to_vec_pretty(&paper).unwrap();
    fs::write(work_dir.join("work.json"), &metadata).unwrap();
    let duplicate = input.join("works/another-edition");
    fs::create_dir(&duplicate).unwrap();
    fs::write(
        duplicate.join("work.json"),
        serde_json::to_vec(&json!({
            "schema":"moria.paper.v1", "id":"another-edition",
            "csl":{"type":"edition","title":"Another edition","DOI":"10.0123/book"}
        }))
        .unwrap(),
    )
    .unwrap();
    let topic = br#"{"schema":"moria.collection.v1","id":"topic","title":"Topic","works":["archive"],"notes":"topic.md","extra":{"float":1.4}}"#;
    fs::write(input.join("collections/topic.json"), topic).unwrap();
    fs::write(input.join("collections/topic.md"), "A guide.\n").unwrap();

    let root = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let mut reserved = paper.clone();
    reserved["files"][0] = file_record("NOTES.MD", b"# Reading\r\nPreserve the newlines.\n");
    fs::write(
        work_dir.join("work.json"),
        serde_json::to_vec(&reserved).unwrap(),
    )
    .unwrap();
    let error = import_moria_dir(&root, &input, MoriaImportOptions::default())
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("colliding or reserved archive file path")
    );

    let mut escaping = paper.clone();
    escaping["files"][0]["path"] = json!("../raw.bin");
    fs::write(
        work_dir.join("work.json"),
        serde_json::to_vec(&escaping).unwrap(),
    )
    .unwrap();
    let error = import_moria_dir(&root, &input, MoriaImportOptions::default())
        .err()
        .unwrap();
    assert!(error.to_string().contains("unsafe relative path"));
    fs::write(work_dir.join("work.json"), &metadata).unwrap();
    fs::write(work_dir.join("assets/raw.bin"), b"wrong bytes").unwrap();
    let error = import_moria_dir(&root, &input, MoriaImportOptions::default())
        .err()
        .unwrap();
    assert!(error.to_string().contains("assets/raw.bin"));
    assert!(error.to_string().contains("mismatch"));
    let corrected = import_moria_dir(
        &root,
        &input,
        MoriaImportOptions {
            dry_run: true,
            allow_digest_mismatch: true,
        },
    )
    .unwrap();
    assert_eq!(corrected.arena.head(), root.head());
    fs::write(work_dir.join("assets/raw.bin"), small).unwrap();
    let arena = import_moria_dir(&root, &input, MoriaImportOptions::default())
        .unwrap()
        .arena;
    let Entity::Work(book) = entity(&arena, "archive") else {
        panic!()
    };
    assert_eq!(book.issued_year, Some(1990));
    assert_eq!(book.artifacts[0].encoding, ArtifactEncoding::Raw);
    assert_eq!(book.artifacts[1].encoding, ArtifactEncoding::Xorb);
    assert!(arena.resolve_selector("doi:10.0123/book").is_err());
    let Entity::Note(note) = entity(&arena, "note-moria-archive") else {
        panic!()
    };
    assert_eq!(
        note.targets[0].at_cut.as_ref().unwrap().value,
        arena
            .cite(arena.resolve_selector("archive").unwrap().0)
            .unwrap()
            .unwrap()
            .value
    );
    // A slug update keeps provenance even when the manifest changes the DOI.
    let update = r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: archive, work_kind: book, title: Updated bibliography, external_ids: {doi: '10.0123/revised'}}
"#;
    let updated = apply(&arena, directory.path(), update, false).arena;
    // A later update through that DOI can rename the work and replace a
    // live artifact with the same path as an archived artifact.
    fs::create_dir(directory.path().join("assets")).unwrap();
    fs::write(directory.path().join("assets/raw.bin"), b"replacement").unwrap();
    let update = r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - slug: renamed
    work_kind: book
    title: Updated again
    external_ids: {doi: '10.0123/revised'}
    artifacts: [{path: assets/raw.bin, role: other}]
"#;
    let arena = apply(&updated, directory.path(), update, false).arena;
    let Entity::Work(renamed) = entity(&arena, "renamed") else {
        panic!()
    };
    assert_eq!(renamed.external_ids.moria_id.as_deref(), Some("archive"));
    assert_eq!(renamed.moria_record, book.moria_record);
    assert_eq!(renamed.artifacts.len(), 1);
    assert_ne!(renamed.artifacts[0].content, book.artifacts[0].content);
    let renamed_id = arena.resolve_selector("renamed").unwrap().0;
    let reimported = import_moria_dir(&arena, &input, MoriaImportOptions::default()).unwrap();
    assert_eq!(
        reimported.arena.resolve_selector("renamed").unwrap().0,
        renamed_id
    );
    assert_eq!(
        reimported.arena.entities().unwrap().len(),
        arena.entities().unwrap().len()
    );
    assert!(
        reimported
            .assigned
            .iter()
            .any(|entry| entry.entity.slug() == "renamed")
    );
    let edited = apply(&reimported.arena, directory.path(), r#"
schema: vc.cov.lit.ingest-manifest.v1
notes:
  - {slug: note-moria-archive, title: Edited, note_kind: reading_note, author: reader, body: A local edit}
"#, false).arena;
    let Entity::Note(edited_note) = entity(&edited, "note-moria-archive") else {
        panic!()
    };
    assert_eq!(edited_note.moria_work, Some(renamed_id));
    let reimported = import_moria_dir(&edited, &input, MoriaImportOptions::default()).unwrap();
    let source_notes = work_dir.join("notes.md");
    let original_notes = fs::read(&source_notes).unwrap();
    fs::remove_file(&source_notes).unwrap();
    let without_notes = import_moria_dir(&reimported.arena, &input, MoriaImportOptions::default())
        .unwrap()
        .arena;
    let output_without_notes = directory.path().join("without-notes");
    assert_eq!(
        export_moria_dir(&without_notes, &output_without_notes)
            .unwrap()
            .notes,
        0
    );
    fs::write(&source_notes, "Restored reading notes").unwrap();
    let restored_notes = import_moria_dir(&without_notes, &input, MoriaImportOptions::default())
        .unwrap()
        .arena;
    let output_restored_notes = directory.path().join("restored-notes");
    export_moria_dir(&restored_notes, &output_restored_notes).unwrap();
    assert_eq!(
        fs::read(output_restored_notes.join("works/archive/notes.md")).unwrap(),
        b"Restored reading notes"
    );
    fs::write(&source_notes, original_notes).unwrap();

    let car = arena.export_car(&CarV2WriteOptions::default()).unwrap();
    let restored = Arena::import_car(
        Arc::new(MemoryCas::default()),
        &car[..],
        &CarLimits::default(),
        LIMITS,
    )
    .unwrap();
    let out = directory.path().join("output");
    fs::create_dir(&out).unwrap();
    let summary = export_moria_dir(&restored, &out).unwrap();
    assert_eq!(
        (
            summary.works,
            summary.notes,
            summary.collections,
            summary.files
        ),
        (2, 1, 1, 2)
    );
    for path in [
        "works/archive/work.json",
        "works/archive/notes.md",
        "works/archive/assets/raw.bin",
        "works/archive/assets/chunked.bin",
        "works/another-edition/work.json",
        "collections/topic.json",
        "collections/topic.md",
    ] {
        assert_eq!(
            fs::read(input.join(path)).unwrap(),
            fs::read(out.join(path)).unwrap(),
            "{path}"
        );
    }
}

#[test]
fn moria_export_publishes_to_an_existing_empty_directory() {
    let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("export");
    fs::create_dir(&destination).unwrap();

    let summary = export_moria_dir(&arena, &destination).unwrap();

    assert_eq!(summary.works, 0);
    assert!(fs::read_dir(&destination).unwrap().next().is_none());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn moria_import_rejects_colliding_collection_output_paths() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path();
    let collections = input.join("collections");
    fs::create_dir(&collections).unwrap();
    let topic = |id: &str, notes: &str| {
        let json = json!({
            "schema": "moria.collection.v1",
            "id": id,
            "title": id,
            "works": [],
            "notes": notes,
        });
        fs::write(collections.join(format!("{id}.json")), json.to_string()).unwrap();
    };
    let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    fs::write(collections.join("shared.md"), "A guide").unwrap();
    topic("first", "shared.md");
    let prior = import_moria_dir(&arena, input, MoriaImportOptions::default())
        .unwrap()
        .arena;
    topic("second", "shared.md");
    let reject = |arena: &Arena| {
        let error = import_moria_dir(arena, input, MoriaImportOptions::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("colliding collection paths"));
    };
    reject(&arena);
    fs::remove_file(collections.join("first.json")).unwrap();
    reject(&prior);
    topic("first", "shared.md");
    topic("second", "first.json");
    reject(&arena);
    fs::write(collections.join("SHARED.MD"), "A guide").unwrap();
    topic("second", "SHARED.MD");
    reject(&arena);
}

#[test]
fn manifest_rejects_moria_guides_that_would_claim_the_same_output_path() {
    let directory = tempfile::tempdir().unwrap();
    let collections = directory.path().join("collections");
    fs::create_dir(&collections).unwrap();
    for id in ["first", "second"] {
        let topic = json!({
            "schema": "moria.collection.v1",
            "id": id,
            "title": id,
            "works": [],
            "notes": "shared.md",
        });
        fs::write(collections.join(format!("{id}.json")), topic.to_string()).unwrap();
    }
    let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let imported = import_moria_dir(&arena, directory.path(), MoriaImportOptions::default())
        .unwrap()
        .arena;
    let manifest = IngestManifest::parse(
        r#"
schema: vc.cov.lit.ingest-manifest.v1
collections:
  - {slug: first, guide_body: First guide}
  - {slug: second, guide_body: Second guide}
"#,
    )
    .unwrap();
    let error = imported
        .apply_manifest(manifest, directory.path(), false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("colliding collection paths"));
}

#[test]
fn moria_export_never_uses_an_unrelated_note_with_the_generated_slug() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("input");
    let work_dir = input.join("works/reading");
    fs::create_dir_all(&work_dir).unwrap();
    fs::write(
        work_dir.join("work.json"),
        r#"{"schema":"moria.paper.v1","id":"reading","csl":{"title":"Reading"}}"#,
    )
    .unwrap();
    let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id()).unwrap();
    let manifest = r#"
schema: vc.cov.lit.ingest-manifest.v1
notes:
  - {slug: note-moria-reading, title: Unrelated, note_kind: reading_note, author: reader, body: Unrelated note}
"#;
    let arena = apply(&arena, directory.path(), manifest, false).arena;
    let imported = import_moria_dir(&arena, &input, MoriaImportOptions::default())
        .unwrap()
        .arena;
    let destination = directory.path().join("export");
    let summary = export_moria_dir(&imported, &destination).unwrap();
    assert_eq!(summary.works, 1);
    assert_eq!(summary.notes, 0);
    assert!(!destination.join("works/reading/notes.md").exists());

    fs::write(work_dir.join("notes.md"), "Moria notes").unwrap();
    let error = import_moria_dir(&imported, &input, MoriaImportOptions::default())
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("Moria note slug is already in use")
    );
}
