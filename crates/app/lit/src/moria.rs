use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use covalence_cas_xorb::XorbStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use unicode_normalization::UnicodeNormalization;

use super::{ingest::*, *};
use crate::{
    artifact::raw, ingest_blob, ingest_body, normalize_arxiv, normalize_doi, normalize_isbn,
    validation::slug_valid, verify_artifact,
};

const PAPER_SCHEMA: &str = "moria.paper.v1";
const COLLECTION_SCHEMA: &str = "moria.collection.v1";

/// Options for admitting a Moria catalogue.
#[derive(Clone, Copy, Debug, Default)]
pub struct MoriaImportOptions {
    /// Validate and compile the catalogue in temporary storage.
    pub dry_run: bool,
    /// Accept mismatched file hashes and sizes and record the measured values.
    pub allow_digest_mismatch: bool,
}

/// The number of records and files written by an export.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct MoriaExportSummary {
    /// Work records.
    pub works: usize,
    /// Reading notes.
    pub notes: usize,
    /// Collection records.
    pub collections: usize,
    /// Archived files.
    pub files: usize,
}

#[derive(Deserialize)]
struct Paper {
    schema: String,
    id: String,
    csl: Json,
    bibtex: Option<BibtexRecord>,
    #[serde(default)]
    files: Vec<ArchivedFile>,
    #[serde(default)]
    collections: Vec<String>,
    #[serde(default)]
    extra: BTreeMap<String, Json>,
}

#[derive(Deserialize)]
struct ArchivedFile {
    path: String,
    size: u64,
    mime: String,
    sha256: String,
    blake3: String,
    version: Option<String>,
    source_url: Option<String>,
    retrieved: Option<String>,
    rights: ArchiveRights,
}

#[derive(Deserialize)]
struct ArchiveRights {
    status: String,
    #[serde(default)]
    redistributable: bool,
    #[serde(alias = "license")]
    license_spdx: Option<String>,
    note: Option<String>,
}

#[derive(Deserialize)]
struct Topic {
    schema: String,
    id: String,
    title: String,
    works: Vec<String>,
    notes: Option<String>,
}

impl Topic {
    fn guide_name(&self) -> String {
        self.notes
            .clone()
            .unwrap_or_else(|| format!("{}.md", self.id))
    }
}

fn path_error(operation: &'static str, path: &Path, reason: impl std::fmt::Display) -> Error {
    Error::Operation {
        operation,
        source: format!("{}: {reason}", path.display()).into(),
    }
}

fn portable_component(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with(['.', ' '])
        || part
            .chars()
            .any(|c| c <= '\u{1f}' || "<>:\"\\|?*".contains(c))
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn safe_relative(relative: &str) -> Result<(), Error> {
    if relative.split('/').any(|part| !portable_component(part)) {
        return Err(path_error(
            "check catalogue path",
            Path::new(relative),
            "unsafe relative path",
        ));
    }
    Ok(())
}

fn checked_path(base: &Path, relative: &str) -> Result<PathBuf, Error> {
    safe_relative(relative)?;
    let mut path = base.to_owned();
    for part in relative.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(path_error("check catalogue path", &path, "symbolic link"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(path_error("inspect catalogue path", &path, error)),
        }
    }
    Ok(path)
}

fn files(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(path_error("read catalogue directory", dir, error)),
    };
    let mut entries = Vec::new();
    for entry in iter {
        let entry = entry.context("read catalogue entry")?;
        if entry
            .file_type()
            .context("inspect catalogue entry")?
            .is_symlink()
        {
            return Err(path_error(
                "inspect catalogue entry",
                &entry.path(),
                "symbolic link",
            ));
        }
        entries.push(entry.path());
    }
    entries.sort();
    Ok(entries)
}

fn read_file(path: &Path) -> Result<Vec<u8>, Error> {
    let metadata =
        fs::metadata(path).map_err(|error| path_error("inspect catalogue file", path, error))?;
    if !metadata.is_file() {
        return Err(path_error(
            "inspect catalogue file",
            path,
            "expected a regular file",
        ));
    }
    fs::read(path).map_err(|error| path_error("read catalogue file", path, error))
}

fn optional_text(base: &Path, name: &str) -> Result<Option<String>, Error> {
    let path = checked_path(base, name)?;
    if path.try_exists().context("inspect catalogue text")? {
        let text = String::from_utf8(read_file(&path)?)
            .map_err(|error| path_error("read catalogue UTF-8", &path, error))?;
        Ok(Some(text))
    } else {
        Ok(None)
    }
}

fn verify_id(path: &Path, id: &str) -> Result<(), Error> {
    if !slug_valid(id) || id.contains('/') || !portable_component(id) || path.to_str() != Some(id) {
        return Err(path_error(
            "check catalogue ID",
            path,
            format!("invalid or mismatched ID {id:?}"),
        ));
    }
    Ok(())
}

fn work_kind(csl_type: &str) -> WorkKind {
    match csl_type {
        "book" => WorkKind::Book,
        "chapter" | "entry-encyclopedia" | "entry-dictionary" => WorkKind::Chapter,
        "edition" => WorkKind::Edition,
        "proceedings" => WorkKind::Proceedings,
        "thesis" => WorkKind::Thesis,
        "report" | "document" => WorkKind::Report,
        "standard" => WorkKind::Standard,
        "manuscript" | "preprint" => WorkKind::Preprint,
        "lecture-notes" => WorkKind::LectureNotes,
        "speech" | "presentation" | "slides" => WorkKind::Slides,
        "webpage" | "post" | "post-weblog" => WorkKind::Webpage,
        "dataset" => WorkKind::Dataset,
        "software" => WorkKind::Software,
        _ => WorkKind::Paper,
    }
}

fn csl_field<'a>(csl: &'a Json, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| csl[*name].as_str())
        .filter(|text| !text.trim().is_empty())
}

fn project_external(csl: &Json, id: &str) -> ExternalIds {
    let url = csl_field(csl, &["URL", "url"]);
    let doi = csl_field(csl, &["DOI", "doi"]).and_then(normalize_doi);
    let arxiv = csl_field(csl, &["arXiv", "arxiv"])
        .or_else(|| {
            csl["archive"]
                .as_str()
                .filter(|archive| archive.eq_ignore_ascii_case("arxiv"))
                .and_then(|_| csl_field(csl, &["archive_location", "archive-location"]))
        })
        .or_else(|| url.filter(|url| url.contains("arxiv.org/")))
        .or_else(|| {
            doi.as_deref()
                .and_then(|doi| doi.strip_prefix("10.48550/arxiv."))
        });
    let (arxiv_base, arxiv_version) = arxiv
        .and_then(normalize_arxiv)
        .map_or((None, None), |(base, version)| (Some(base), version));
    let mut external = ExternalIds {
        doi,
        arxiv_base,
        arxiv_version,
        issn: csl_field(csl, &["ISSN", "issn"]).map(str::to_owned),
        url: url.map(str::to_owned),
        moria_id: Some(id.into()),
        ..Default::default()
    };
    for name in ["ISBN", "isbn", "ISBN13", "isbn13", "ISBN10", "isbn10"] {
        for part in csl[name].as_str().unwrap_or_default().split([',', ';']) {
            if let Some(isbn) = normalize_isbn(part) {
                match isbn.len() {
                    10 => external.isbn_10 = Some(isbn),
                    13 => external.isbn_13 = Some(isbn),
                    _ => {}
                }
            }
        }
    }
    external
}

fn project_authors(csl: &Json) -> Vec<Contributor> {
    csl["author"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|author| {
            let field = |name| author[name].as_str().map(str::to_owned);
            let family = field("family");
            let given = field("given");
            let literal = field("literal");
            let name = literal.clone().unwrap_or_else(|| {
                [family.as_deref(), given.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            let name_key = key(&name);
            (!name_key.is_empty()).then(|| Contributor {
                family,
                given,
                literal,
                name_key,
                role: ContributorRole::Author,
                orcid: field("ORCID").or_else(|| field("orcid")),
                affiliations: Vec::new(),
            })
        })
        .collect()
}

// Values outside the arena metadata model are retained in the original JSON block.
fn projected_fields<'a>(
    fields: impl Iterator<Item = (&'a String, &'a Json)>,
) -> BTreeMap<String, Value> {
    fields
        .filter_map(|(key, value)| {
            Value::from_json(&value.to_string())
                .ok()
                .filter(|value| value.links().next().is_none())
                .map(|value| (key.clone(), value))
        })
        .collect()
}

fn store_archived(
    arena: &Arena,
    base: &Path,
    record: ArchivedFile,
    allow_mismatch: bool,
) -> Result<(Artifact, bool), Error> {
    let path = checked_path(base, &record.path)?;
    let stored = ingest_blob(&*arena.cas, &read_file(&path)?)?;
    let mismatch = record.size != stored.size
        || !record
            .sha256
            .eq_ignore_ascii_case(&indexes::hex(&stored.sha256))
        || !record
            .blake3
            .eq_ignore_ascii_case(&indexes::hex(&stored.blake3));
    if mismatch && !allow_mismatch {
        return Err(path_error(
            "verify archive file",
            &path,
            "size, SHA-256 or BLAKE3 mismatch",
        ));
    }
    Ok((
        Artifact {
            artifact_id: record.path.clone(),
            filename: record.path,
            role: if record.mime == "application/pdf" {
                "primary_pdf"
            } else {
                "other"
            }
            .into(),
            mime: record.mime,
            encoding: stored.encoding,
            content: stored.content,
            size: stored.size,
            blake3: stored.blake3,
            sha256: stored.sha256,
            version_label: record.version,
            source_url: record.source_url,
            retrieved_at: record.retrieved,
            provenance: generation(None, None),
            rights: Rights {
                status: record.rights.status,
                redistributable: record.rights.redistributable,
                license_spdx: record.rights.license_spdx,
                note: record.rights.note,
            },
        },
        mismatch,
    ))
}

fn update_file_digests(entry: &mut Json, artifact: &Artifact) {
    entry["size"] = json!(artifact.size);
    entry["sha256"] = json!(indexes::hex(&artifact.sha256));
    entry["blake3"] = json!(indexes::hex(&artifact.blake3));
}

type Memberships = BTreeMap<String, BTreeSet<String>>;

/// Import Moria works, archived files, notes and collections as an arena batch.
///
/// Original JSON records stay linked to the arena for lossless export.
pub fn import_moria_dir(
    arena: &Arena,
    papers_dir: &Path,
    options: MoriaImportOptions,
) -> Result<IngestResult, Error> {
    let original = arena;
    let arena = original.ingest_base(options.dry_run)?;
    let mut batch = BatchManifest::default();
    let mut memberships = Memberships::new();
    let mut notes = Vec::new();
    let works = checked_path(papers_dir, "works")?;
    for dir in files(&works)?.into_iter().filter(|path| path.is_dir()) {
        let source = checked_path(&dir, "work.json")?;
        let bytes = read_file(&source)?;
        let paper: Paper = serde_json::from_slice(&bytes)
            .map_err(|error| path_error("decode Moria work", &source, error))?;
        if paper.schema != PAPER_SCHEMA || !paper.csl.is_object() {
            return Err(path_error(
                "check Moria work schema",
                &source,
                "expected moria.paper.v1 with CSL object",
            ));
        }
        verify_id(
            Path::new(dir.file_name().ok_or_else(|| invalid("Moria work path"))?),
            &paper.id,
        )?;
        let mut artifacts = Vec::new();
        let mut changed = Vec::new();
        let mut output_paths = work_output_paths();
        for (index, file) in paper.files.into_iter().enumerate() {
            claim_work_artifact_path(&mut output_paths, &file.path)?;
            let (artifact, mismatch) =
                store_archived(&arena, &dir, file, options.allow_digest_mismatch)?;
            if mismatch {
                changed.push(index);
            }
            artifacts.push(artifact);
        }
        let bytes = if changed.is_empty() {
            bytes
        } else {
            let mut doc: Json =
                serde_json::from_slice(&bytes).context("read Moria work for digest correction")?;
            for index in changed {
                update_file_digests(&mut doc["files"][index], &artifacts[index]);
            }
            serde_json::to_vec_pretty(&doc).context("write corrected Moria work")?
        };
        let title = csl_field(&paper.csl, &["title"])
            .unwrap_or(&paper.id)
            .to_owned();
        let issued = &paper.csl["issued"]["date-parts"][0];
        let issued_date: Vec<i64> = issued
            .as_array()
            .into_iter()
            .flatten()
            .take(3)
            .map_while(Json::as_i64)
            .enumerate()
            .take_while(|(i, n)| match i {
                1 => (1..=12).contains(n),
                2 => (1..=31).contains(n),
                _ => true,
            })
            .map(|(_, n)| n)
            .collect();
        for collection in paper.collections {
            memberships
                .entry(collection)
                .or_default()
                .insert(paper.id.clone());
        }
        let moria_notes = if let Some(text) = optional_text(&dir, "notes.md")? {
            let (link, inline) = ingest_body(&*arena.cas, &text)?;
            let mut note = empty_note(
                format!("note-moria-{}", paper.id),
                format!("Reading notes for {title}"),
                link,
                inline,
            );
            note.author = "moria".into();
            notes.push((paper.id.clone(), note));
            Some(link)
        } else {
            None
        };
        batch.works.push(Work {
            work_kind: work_kind(paper.csl["type"].as_str().unwrap_or_default()),
            slug: paper.id.clone(),
            title_key: key(&title),
            title,
            abstract_text: csl_field(&paper.csl, &["abstract"]).map(str::to_owned),
            issued_year: issued_date.first().copied(),
            issued_date,
            venue: csl_field(&paper.csl, &["container-title"]).map(str::to_owned),
            tags: Vec::new(),
            external_ids: project_external(&paper.csl, &paper.id),
            book_meta: None,
            authors: project_authors(&paper.csl),
            contributors: Vec::new(),
            toc: Vec::new(),
            bibtex: paper.bibtex,
            csl: projected_fields(paper.csl.as_object().into_iter().flatten()),
            extra: projected_fields(paper.extra.iter()),
            artifacts,
            rights_default: rights("private-reference"),
            moria_record: Some(crate::artifact::put_raw(&*arena.cas, &bytes)?),
            moria_notes,
            moria_artifacts: None,
            status: active_status(),
        });
    }
    let staged = arena.stage(batch.clone())?;
    let work_ids: BTreeMap<_, _> = staged
        .changed
        .iter()
        .filter_map(|&object| match &staged.rows[&object].entity {
            Entity::Work(work) => Some((work.external_ids.moria_id.as_deref()?, object)),
            _ => None,
        })
        .collect();
    for work in &mut batch.works {
        let id = work.external_ids.moria_id.as_deref().expect("Moria ID");
        work.slug = staged.rows[&work_ids[id]].entity.slug().to_owned();
    }
    let collections = checked_path(papers_dir, "collections")?;
    for path in files(&collections)?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
    {
        let bytes = read_file(&path)?;
        let topic: Topic = serde_json::from_slice(&bytes)
            .map_err(|error| path_error("decode Moria collection", &path, error))?;
        if topic.schema != COLLECTION_SCHEMA {
            return Err(path_error(
                "check Moria collection schema",
                &path,
                "expected moria.collection.v1",
            ));
        }
        verify_id(
            Path::new(
                path.file_stem()
                    .ok_or_else(|| invalid("Moria collection path"))?,
            ),
            &topic.id,
        )?;
        let guide_name = topic.guide_name();
        let mut collection = new_collection(topic.id.clone(), topic.title);
        if let Some(guide) = optional_text(&collections, &guide_name)? {
            collection.guide_link = Some(ingest_body(&*arena.cas, &guide)?.0);
        }
        collection.moria_record = Some(crate::artifact::put_raw(&*arena.cas, &bytes)?);
        let listed: BTreeSet<_> = topic.works.iter().cloned().collect();
        // Either Moria list can supply a membership. Keep the original ordering
        // and preserve both original lists in the exported records.
        let from_papers = memberships.remove(&topic.id).unwrap_or_default();
        for id in topic
            .works
            .into_iter()
            .chain(from_papers.difference(&listed).cloned())
        {
            let &object = work_ids.get(id.as_str()).ok_or_else(|| {
                path_error(
                    "resolve Moria collection member",
                    &path,
                    format!("unknown work {id:?}"),
                )
            })?;
            add_item(
                &mut collection,
                crate::EntityRef {
                    object,
                    expected_profile: Some(Work::TAG.into()),
                },
                None,
            );
        }
        batch.collections.push(collection);
    }
    if !memberships.is_empty() {
        return Err(invalid("Moria work references a missing collection"));
    }
    let pins = Pins::new(&arena, &staged);
    for (work, mut note) in notes {
        let id = work_ids[work.as_str()];
        let note_id = object_id_for_slug(EntityKind::Note, &note.slug);
        if let Some(Entity::Note(existing)) = arena.get(note_id)? {
            let belongs_to_work = existing.moria_work == Some(id);
            if !belongs_to_work {
                return Err(invalid("Moria note slug is already in use"));
            }
        }
        let (target, cut, locator) = pins.anchor(&id.0.to_string())?;
        note.moria_work = Some(id);
        note.targets.push(AnchoredRef {
            target,
            at_cut: Some(cut),
            locator,
        });
        batch.notes.push(note);
    }
    arena.finish_ingest(
        batch,
        None,
        Some("Import Moria papers".into()),
        options.dry_run.then_some(original),
    )
}

// Use a shared key for names that can alias on case-insensitive filesystems.
fn output_path_key(path: &str) -> String {
    path.nfc().flat_map(char::to_uppercase).nfc().collect()
}

fn output_path_conflicts(paths: &BTreeSet<String>, key: &str) -> bool {
    let descendant = format!("{key}/");
    paths.contains(key)
        || key
            .match_indices('/')
            .any(|(index, _)| paths.contains(&key[..index]))
        || paths
            .range(descendant.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&descendant))
}

fn claim_output_path(paths: &mut BTreeSet<String>, path: &str) -> bool {
    let key = output_path_key(path);
    !output_path_conflicts(paths, &key) && paths.insert(key)
}

fn work_output_paths() -> BTreeSet<String> {
    BTreeSet::from([output_path_key("work.json"), output_path_key("notes.md")])
}

fn claim_work_artifact_path(paths: &mut BTreeSet<String>, path: &str) -> Result<(), Error> {
    safe_relative(path)?;
    if !claim_output_path(paths, path) {
        return Err(path_error(
            "check archive path",
            Path::new(path),
            "colliding or reserved archive file path",
        ));
    }
    Ok(())
}

fn validate_archived_work(
    cas: &dyn Cas,
    work: &Work,
    record: Cid<Bdasl>,
    id: &str,
) -> Result<Vec<String>, Error> {
    let paper: Paper =
        serde_json::from_slice(&raw(cas, record)?).context("read original Moria work")?;
    if paper.schema != PAPER_SCHEMA || !paper.csl.is_object() || paper.id != id {
        return Err(invalid("invalid original Moria work record"));
    }
    let mut attachments: BTreeMap<_, _> = work
        .archived_artifacts()
        .iter()
        .map(|artifact| (artifact.artifact_id.as_str(), artifact))
        .collect();
    if attachments.len() != work.archived_artifacts().len() {
        return Err(invalid("duplicate archived Moria attachment IDs"));
    }
    let mut paths = work_output_paths();
    for file in paper.files {
        claim_work_artifact_path(&mut paths, &file.path)?;
        let artifact = attachments
            .remove(file.path.as_str())
            .ok_or_else(|| invalid("missing declared Moria attachment"))?;
        if artifact.encoding == ArtifactEncoding::FsDir {
            return Err(invalid("Moria archives require file artifacts"));
        }
        if file.size != artifact.size
            || !file
                .blake3
                .eq_ignore_ascii_case(&indexes::hex(&artifact.blake3))
            || !file
                .sha256
                .eq_ignore_ascii_case(&indexes::hex(&artifact.sha256))
        {
            return Err(invalid("Moria attachment differs from its work record"));
        }
    }
    if !attachments.is_empty() {
        return Err(invalid("undeclared Moria attachments"));
    }
    Ok(paper.collections)
}

pub(super) fn validate_catalogue(cas: &dyn Cas, rows: &Rows) -> Result<(), Error> {
    let mut work_paths = BTreeSet::new();
    let mut work_ids = BTreeSet::new();
    let mut collection_ids = BTreeSet::new();
    let mut referenced_works = BTreeSet::new();
    let mut referenced_collections = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut unlinked_guides = Vec::new();
    let collision = |path: &str| {
        path_error(
            "check Moria collection output",
            Path::new(path),
            "colliding collection paths",
        )
    };
    for row in rows.values() {
        if let Entity::Work(work) = &row.entity
            && let Some(record) = work.moria_record
        {
            let id = work
                .external_ids
                .moria_id
                .as_deref()
                .ok_or_else(|| invalid("missing Moria work ID"))?;
            verify_id(Path::new(id), id)?;
            if !work_paths.insert(output_path_key(id)) {
                return Err(invalid("colliding Moria work paths"));
            }
            work_ids.insert(id);
            referenced_collections.extend(validate_archived_work(cas, work, record, id)?);
        }
        let Entity::Collection(collection) = &row.entity else {
            continue;
        };
        let Some(record) = collection.moria_record else {
            continue;
        };
        let topic: Topic =
            serde_json::from_slice(&raw(cas, record)?).context("read original Moria collection")?;
        verify_id(Path::new(&collection.slug), &topic.id)?;
        if topic.schema != COLLECTION_SCHEMA {
            return Err(invalid("invalid original Moria collection record"));
        }
        let record_path = format!("{}.json", topic.id);
        if !claim_output_path(&mut paths, &record_path) {
            return Err(collision(&record_path));
        }
        let guide = topic.guide_name();
        safe_relative(&guide)?;
        if collection.guide_link.is_some() {
            if !claim_output_path(&mut paths, &guide) {
                return Err(collision(&guide));
            }
        } else {
            unlinked_guides.push(guide);
        }
        collection_ids.insert(topic.id);
        referenced_works.extend(topic.works);
    }
    for guide in unlinked_guides {
        if output_path_conflicts(&paths, &output_path_key(&guide)) {
            return Err(collision(&guide));
        }
    }
    if let Some(id) = referenced_collections
        .iter()
        .find(|id| !collection_ids.contains(*id))
    {
        return Err(path_error(
            "check Moria membership",
            Path::new(id),
            "missing collection",
        ));
    }
    if let Some(id) = referenced_works
        .iter()
        .find(|id| !work_ids.contains(id.as_str()))
    {
        return Err(path_error(
            "check Moria membership",
            Path::new(id),
            "missing work",
        ));
    }
    Ok(())
}

fn output(base: &Path, relative: &str) -> Result<File, Error> {
    let path = checked_path(base, relative)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| path_error("create export directory", parent, error))?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| path_error("create export file", &path, error))
}

fn write_bytes(base: &Path, relative: &str, bytes: &[u8]) -> Result<(), Error> {
    use std::io::Write;
    output(base, relative)?
        .write_all(bytes)
        .context("write Moria export")
}

/// Export imported Moria records, their guides, notes and archived file bytes.
///
/// The destination must be absent or an empty directory. Exported rights
/// metadata is preserved.
pub fn export_moria_dir(arena: &Arena, out_dir: &Path) -> Result<MoriaExportSummary, Error> {
    let destination_exists = match fs::symlink_metadata(out_dir) {
        Ok(meta)
            if meta.is_dir()
                && fs::read_dir(out_dir)
                    .context("inspect export directory")?
                    .next()
                    .is_none() =>
        {
            true
        }
        Ok(_) => {
            return Err(path_error(
                "check export directory",
                out_dir,
                "destination must be empty",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(path_error("inspect export directory", out_dir, error)),
    };
    let parent = out_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).context("create export parent directory")?;
    let staging = tempfile::tempdir_in(parent).context("create export staging directory")?;
    let summary = write_catalogue(arena, staging.path())?;
    if destination_exists {
        fs::remove_dir(out_dir)
            .map_err(|error| path_error("remove empty export directory", out_dir, error))?;
    }
    if let Err(error) = fs::rename(staging.path(), out_dir) {
        if destination_exists {
            // Restore the empty directory if the destination is still available.
            let _ = fs::create_dir(out_dir);
        }
        return Err(path_error("publish Moria export", out_dir, error));
    }
    Ok(summary)
}

fn write_catalogue(arena: &Arena, out_dir: &Path) -> Result<MoriaExportSummary, Error> {
    let mut summary = MoriaExportSummary::default();
    let mut entities = arena.entities()?;
    entities.sort_by(|a, b| a.entity.slug().cmp(b.entity.slug()));
    for binding in &entities {
        match &binding.entity {
            Entity::Work(work) => {
                let (Some(record), Some(id)) = (work.moria_record, &work.external_ids.moria_id)
                else {
                    continue;
                };
                verify_id(Path::new(id), id)?;
                let bytes = raw(&*arena.cas, record)?;
                write_bytes(out_dir, &format!("works/{id}/work.json"), &bytes)?;
                if let Some(notes) = work.moria_notes {
                    let bytes = raw(&*arena.cas, notes)?;
                    write_bytes(out_dir, &format!("works/{id}/notes.md"), &bytes)?;
                    summary.notes += 1;
                }
                for artifact in work.archived_artifacts() {
                    verify_artifact(arena.cas.clone(), artifact)?;
                    let path = format!("works/{id}/{}", artifact.artifact_id);
                    match artifact.encoding {
                        ArtifactEncoding::Raw => {
                            write_bytes(out_dir, &path, &raw(&*arena.cas, artifact.content)?)?
                        }
                        ArtifactEncoding::Xorb => {
                            let store = XorbStore::open(&*arena.cas, &artifact.content.into())
                                .context("open archived Xorb")?;
                            store
                                .write_to(&mut output(out_dir, &path)?)
                                .context("export archived Xorb")?;
                        }
                        ArtifactEncoding::FsDir => {
                            return Err(invalid("Moria archives require file artifacts"));
                        }
                    }
                    summary.files += 1;
                }
                summary.works += 1;
            }
            Entity::Collection(collection) => {
                let Some(record) = collection.moria_record else {
                    continue;
                };
                let bytes = raw(&*arena.cas, record)?;
                let topic: Topic =
                    serde_json::from_slice(&bytes).context("read original Moria collection")?;
                verify_id(Path::new(&topic.id), &topic.id)?;
                if topic.schema != COLLECTION_SCHEMA {
                    return Err(invalid("invalid original Moria collection record"));
                }
                write_bytes(out_dir, &format!("collections/{}.json", topic.id), &bytes)?;
                if let Some(guide) = collection.guide_link {
                    let name = topic.guide_name();
                    safe_relative(&name)?;
                    write_bytes(
                        out_dir,
                        &format!("collections/{name}"),
                        &raw(&*arena.cas, guide)?,
                    )?;
                }
                summary.collections += 1;
            }
            _ => {}
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_car::{CarLimits, CarV2WriteOptions};
    use covalence_cas_memory::MemoryCas;

    #[test]
    fn catalogue_paths_reject_windows_device_names_and_invalid_components() {
        for invalid in [
            "AUX",
            "dir/Con.txt",
            "COM¹.pdf",
            "LPT2",
            "bad?.pdf",
            "dir./file",
            "report ",
        ] {
            assert!(safe_relative(invalid).is_err(), "{invalid}");
        }
        assert!(safe_relative("dir/compact.pdf").is_ok());
    }

    #[test]
    fn archived_work_requires_a_matching_record_and_file_attachments() {
        let store = Arc::new(MemoryCas::default());
        let arena = Arena::create(store.clone(), crate::default_domain_id()).unwrap();
        let input = tempfile::tempdir().unwrap();
        let work_dir = input.path().join("works/paper");
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(
            work_dir.join("work.json"),
            r#"{"schema":"moria.paper.v1","id":"paper","csl":{"title":"Paper"}}"#,
        )
        .unwrap();
        let imported = import_moria_dir(&arena, input.path(), MoriaImportOptions::default())
            .unwrap()
            .arena;
        let Entity::Work(mut work) = imported.entities().unwrap().remove(0).entity else {
            panic!()
        };
        let record = |id, files: Vec<Json>| {
            let json = json!({
                "schema": PAPER_SCHEMA,
                "id": id,
                "csl": {"title": "Paper"},
                "files": files,
            });
            crate::artifact::put_raw(&*store, json.to_string().as_bytes()).unwrap()
        };
        assert!(matches!(
            validate_archived_work(&*store, &work, record("other", vec![]), "paper"),
            Err(Error::Invalid {
                reason: "invalid original Moria work record"
            })
        ));
        let file = json!({
            "path": "attachment",
            "size": 0,
            "mime": "text/plain",
            "sha256": "",
            "blake3": "",
            "rights": {"status": "private-reference"},
        });
        let with_file = record("paper", vec![file]);
        assert!(matches!(
            validate_archived_work(&*store, &work, with_file, "paper"),
            Err(Error::Invalid {
                reason: "missing declared Moria attachment"
            })
        ));
        let directory =
            covalence_cas_fs::Directory::new(covalence_cas_fs::LeafMode::Bytes, vec![]).unwrap();
        let stored = crate::ingest_directory(store.clone(), &directory).unwrap();
        work.artifacts.push(Artifact {
            artifact_id: "attachment".into(),
            role: "other".into(),
            filename: "attachment".into(),
            mime: "text/plain".into(),
            encoding: stored.encoding,
            content: stored.content,
            size: stored.size,
            blake3: stored.blake3,
            sha256: stored.sha256,
            version_label: None,
            source_url: None,
            retrieved_at: None,
            provenance: generation(None, None),
            rights: rights("private-reference"),
        });
        assert!(matches!(
            validate_archived_work(&*store, &work, with_file, "paper"),
            Err(Error::Invalid {
                reason: "Moria archives require file artifacts"
            })
        ));
        work.moria_artifacts = Some(vec![work.artifacts[0].clone(), work.artifacts[0].clone()]);
        assert!(matches!(
            validate_archived_work(&*store, &work, with_file, "paper"),
            Err(Error::Invalid {
                reason: "duplicate archived Moria attachment IDs"
            })
        ));
    }

    #[test]
    fn car_admission_rejects_invalid_moria_collection_outputs() {
        let store = Arc::new(MemoryCas::default());
        let arena = Arena::create(store.clone(), crate::default_domain_id()).unwrap();
        let collection = |id: &str, guide: &str, content: bool, works: &[&str]| {
            let record = json!({
                "schema": COLLECTION_SCHEMA,
                "id": id,
                "title": id,
                "works": works,
                "notes": guide,
            });
            let mut collection = new_collection(id.into(), id.into());
            collection.moria_record =
                Some(crate::artifact::put_raw(&*store, record.to_string().as_bytes()).unwrap());
            collection.guide_link = content.then(|| ingest_body(&*store, "A guide").unwrap().0);
            collection
        };
        let mut wrong_id = collection("first", "shared.md", false, &[]);
        wrong_id.slug = "other".into();
        for (collections, reason) in [
            (vec![wrong_id], "invalid or mismatched ID"),
            (
                vec![
                    collection("first", "é.md", true, &[]),
                    collection("second", "e\u{301}.md", true, &[]),
                ],
                "colliding collection paths",
            ),
            (
                vec![collection("first", "first.json", false, &[])],
                "colliding collection paths",
            ),
            (
                vec![
                    collection("first", "shared.md", true, &[]),
                    collection("second", "shared.md", true, &[]),
                ],
                "colliding collection paths",
            ),
            (
                vec![collection("first", "../guide.md", false, &[])],
                "unsafe relative path",
            ),
            (
                vec![collection("first", "guide.md", false, &["missing"])],
                "missing work",
            ),
        ] {
            // Model an external archive with valid indexes and invalid Moria records.
            let staged = arena
                .stage(BatchManifest {
                    collections,
                    ..BatchManifest::default()
                })
                .unwrap();
            let cut = Arena::write(
                store.clone(),
                arena.domain(),
                None,
                staged.store_cut_state(&arena).unwrap(),
                &staged.rows,
                &RelationSet {
                    explicit: vec![],
                    edges: vec![],
                },
                None,
            )
            .unwrap();
            let car = cut.export_car(&CarV2WriteOptions::default()).unwrap();
            let error = Arena::import_car(
                Arc::new(MemoryCas::default()),
                car.as_slice(),
                &CarLimits::default(),
                ArenaLimits {
                    blocks: 1_000,
                    bytes: 10_000_000,
                    rows: 1_000,
                },
            )
            .err()
            .unwrap();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
}
