use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZeroU64,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use covalence_cas_fs::{Directory, Entry, EntryKind, LeafMode, Trees};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};
use covalence_lib_cid::{Cid as UntypedCid, Fact};
use covalence_lib_data::Bytes;
use serde::{Deserialize, Serialize};

use super::*;
use crate::{
    EntityRef, ingest_blob, ingest_body, ingest_directory, normalize_arxiv, normalize_doi,
    normalize_isbn, validation::split_selector,
};

/// The schema identifier for an author-facing manifest.
pub const INGEST_SCHEMA: &str = "vc.cov.lit.ingest-manifest.v1";

/// A YAML or JSON manifest of literature arena changes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestManifest {
    schema: String,
    commit_message: Option<String>,
    #[serde(default)]
    works: Vec<WorkInput>,
    #[serde(default)]
    notes: Vec<NoteInput>,
    #[serde(default)]
    distillations: Vec<DistillationInput>,
    #[serde(default)]
    collections: Vec<CollectionInput>,
    #[serde(default)]
    relations: Vec<EdgeInput>,
}

impl IngestManifest {
    /// Parse YAML or JSON and check the manifest schema identifier.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let manifest: Self = serde_yaml::from_str(text).context("parse ingestion manifest")?;
        if manifest.schema != INGEST_SCHEMA {
            return Err(invalid("ingestion manifest schema"));
        }
        Ok(manifest)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkInput {
    slug: Option<String>,
    work_kind: WorkKind,
    title: String,
    abstract_text: Option<String>,
    issued_year: Option<i64>,
    #[serde(default)]
    issued_date: Vec<i64>,
    venue: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    external_ids: ExternalIds,
    book_meta: Option<BookMeta>,
    #[serde(default)]
    authors: Vec<CreditInput>,
    #[serde(default)]
    contributors: Vec<CreditInput>,
    #[serde(default)]
    toc: Vec<TocEntry>,
    bibtex: Option<BibtexRecord>,
    #[serde(default, with = "wire::values")]
    csl: BTreeMap<String, Value>,
    #[serde(default, with = "wire::values")]
    extra: BTreeMap<String, Value>,
    rights_default: Option<RightsInput>,
    #[serde(default)]
    artifacts: Vec<ArtifactInput>,
    #[serde(default)]
    collections: Vec<String>,
    #[serde(default)]
    relations: Vec<WorkEdge>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreditInput {
    role: Option<ContributorRole>,
    family: Option<String>,
    given: Option<String>,
    literal: Option<String>,
    orcid: Option<String>,
    #[serde(default)]
    affiliations: Vec<String>,
}

impl CreditInput {
    fn record(self, role: ContributorRole) -> Contributor {
        let name = self.literal.clone().unwrap_or_else(|| {
            [self.family.as_deref(), self.given.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        });
        Contributor {
            family: self.family,
            given: self.given,
            literal: self.literal,
            name_key: key(&name),
            role: self.role.unwrap_or(role),
            orcid: self.orcid,
            affiliations: self.affiliations,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RightsInput {
    status: Option<String>,
    redistributable: Option<bool>,
    #[serde(alias = "license")]
    license_spdx: Option<String>,
    note: Option<String>,
}

impl RightsInput {
    fn apply(input: Option<Self>, inherited: Rights) -> Rights {
        let Some(input) = input else {
            return inherited;
        };
        Rights {
            status: input.status.unwrap_or(inherited.status),
            redistributable: input.redistributable.unwrap_or(inherited.redistributable),
            license_spdx: input.license_spdx.or(inherited.license_spdx),
            note: input.note.or(inherited.note),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactInput {
    path: String,
    role: String,
    mime: Option<String>,
    version_label: Option<String>,
    source_url: Option<String>,
    retrieved_at: Option<String>,
    rights: Option<RightsInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkEdge {
    kind: RelationKind,
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EdgeInput {
    from: String,
    kind: RelationKind,
    to: String,
}

#[derive(Deserialize)]
struct WritingInput {
    slug: String,
    title: String,
    body_format: Option<BodyFormat>,
    body: Option<String>,
    body_file: Option<String>,
    author: String,
    author_display: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    rights: Option<RightsInput>,
    generation_mode: Option<GenerationMode>,
    model: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteInput {
    #[serde(flatten)]
    writing: WritingInput,
    note_kind: NoteKind,
    #[serde(default)]
    targets: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DistillationInput {
    #[serde(flatten)]
    writing: WritingInput,
    distillation_kind: DistillationKind,
    sources: Vec<SourceInput>,
    #[serde(default)]
    claims: Vec<KeyClaim>,
    claims_file: Option<String>,
    verification_status: Option<ReviewState>,
    verification_note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceInput {
    target: String,
    role: SourceRole,
    artifact_blake3: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CollectionInput {
    slug: String,
    title: Option<String>,
    description: Option<String>,
    guide_body: Option<String>,
    guide_file: Option<String>,
    #[serde(default)]
    add_items: Vec<String>,
    #[serde(default)]
    remove_items: Vec<String>,
    tags: Option<Vec<String>>,
    rights: Option<RightsInput>,
}

/// An entity and its binding at the current head.
#[derive(Clone, Debug)]
pub struct EntityBinding {
    /// Shared arena number.
    pub number: NonZeroU64,
    /// Stable identity.
    pub object_id: ObjectId,
    /// CID of the record.
    pub value_cid: Cid<Bdasl>,
    /// The typed record.
    pub entity: Entity,
}

/// The counts of compiled records and relations.
#[derive(Debug, Serialize)]
pub struct IngestCounts {
    /// Works in the batch.
    pub works: usize,
    /// Notes in the batch.
    pub notes: usize,
    /// Distillations in the batch.
    pub distillations: usize,
    /// Collections in the batch.
    pub collections: usize,
    /// Explicit relations in the batch.
    pub relations: usize,
}

/// The result of validating and applying an ingestion batch.
pub struct IngestResult {
    /// Resulting arena cut, or the original cut for a dry run.
    pub arena: Arena,
    /// The input arena head.
    pub previous_head: Cid<Bdasl>,
    /// Whether the candidate head was held in a temporary store.
    pub dry_run: bool,
    /// Bindings assigned in the candidate cut.
    pub assigned: Vec<EntityBinding>,
    /// Number of records and explicit relations staged by family.
    pub counts: IngestCounts,
}

pub(super) const UNSPECIFIED_TIME: &str = "1970-01-01T00:00:00Z";

pub(super) fn active_status() -> EntityStatus {
    EntityStatus {
        state: EntityState::Active,
        merged_into: None,
        reason: None,
        updated_at: UNSPECIFIED_TIME.into(),
    }
}

pub(super) fn rights(status: &str) -> Rights {
    Rights {
        status: status.into(),
        redistributable: false,
        license_spdx: None,
        note: None,
    }
}

pub(super) fn generation(
    mode: Option<GenerationMode>,
    model: Option<String>,
) -> GenerationProvenance {
    GenerationProvenance {
        mode: mode.unwrap_or(GenerationMode::Human),
        model,
        harness: None,
        tool: None,
        prompt_or_recipe_cid: None,
        run_trace_cid: None,
    }
}

pub(super) fn review(
    status: Option<ReviewState>,
    note: Option<String>,
    reviewer: Option<String>,
) -> VerificationStatus {
    VerificationStatus {
        status: status.unwrap_or(ReviewState::Unreviewed),
        reviewed_by: reviewer,
        reviewed_at: None,
        note,
    }
}

pub(super) fn key(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn slug(text: &str) -> String {
    let value = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    if value.is_empty() {
        format!("work-{}", O256::from_bytes(text))
    } else {
        value
    }
}

pub(super) fn digest(text: &str) -> Result<[u8; 32], Error> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("expected 64 hexadecimal digits"));
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte =
            u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).context("parse hex digest")?;
    }
    Ok(digest)
}

fn manifest_path(base: &Path, relative: &str) -> Result<PathBuf, Error> {
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid(
            "manifest input path must be relative and cannot traverse parents",
        ));
    }

    let mut path = base.to_owned();
    for part in relative.components() {
        if let Component::Normal(name) = part {
            path.push(name);
            if fs::symlink_metadata(&path)
                .context("inspect manifest input path")?
                .is_symlink()
            {
                return Err(invalid("manifest input path contains a symbolic link"));
            }
        }
    }
    Ok(path)
}

fn read_manifest_text(base: &Path, relative: &str) -> Result<String, Error> {
    let path = manifest_path(base, relative)?;
    if !fs::symlink_metadata(&path)
        .context("inspect manifest text file")?
        .is_file()
    {
        return Err(invalid("manifest text input must be a regular file"));
    }
    fs::read_to_string(path).context("read manifest text file")
}

fn read_body(
    base: &Path,
    inline: Option<String>,
    file: Option<String>,
) -> Result<Option<String>, Error> {
    match (inline, file) {
        (Some(_), Some(_)) => Err(invalid("provide one body source")),
        (None, Some(file)) => Ok(Some(read_manifest_text(base, &file)?)),
        (inline, None) => Ok(inline),
    }
}

fn directory(cas: Arc<dyn Cas>, path: &Path) -> Result<Directory, Error> {
    let mut children = Vec::new();
    for entry in fs::read_dir(path).context("list artifact directory")? {
        let entry = entry.context("read directory entry")?;
        let ty = entry.file_type().context("inspect directory entry")?;
        let (kind, cid) = if ty.is_dir() {
            let dir = directory(cas.clone(), &entry.path())?;
            (
                EntryKind::Directory,
                Trees::new(cas.clone())
                    .store(&dir)
                    .context("store child directory")?,
            )
        } else if ty.is_file() {
            let bytes = fs::read(entry.path()).context("read directory file")?;
            (EntryKind::Leaf, crate::artifact::put_raw(&*cas, &bytes)?)
        } else {
            return Err(invalid(
                "directory artifacts require regular files and directories",
            ));
        };
        children.push(Entry {
            name: entry.file_name().into_encoded_bytes().into(),
            kind,
            cid,
        });
    }
    Directory::new(LeafMode::Bytes, children).context("construct artifact directory")
}

fn infer_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "application/pdf",
        Some("epub") => "application/epub+zip",
        Some("djvu" | "djv") => "image/vnd.djvu",
        Some("html" | "htm") => "text/html",
        Some("tex") => "application/x-tex",
        Some("txt") => "text/plain",
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

impl ArtifactInput {
    fn store(self, arena: &Arena, base: &Path, inherited: &Rights) -> Result<Artifact, Error> {
        let path = manifest_path(base, &self.path)?;
        let ty = fs::symlink_metadata(&path)
            .context("inspect artifact path")?
            .file_type();
        let (stored, inferred) = if ty.is_dir() {
            let dir = directory(arena.cas.clone(), &path)?;
            (
                ingest_directory(arena.cas.clone(), &dir)?,
                "inode/directory",
            )
        } else if ty.is_file() {
            (
                ingest_blob(&*arena.cas, &fs::read(&path).context("read artifact file")?)?,
                infer_mime(&path),
            )
        } else {
            return Err(invalid("artifact path must be a regular file or directory"));
        };
        Ok(Artifact {
            artifact_id: self.path,
            filename: path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| invalid("artifact filename"))?
                .into(),
            role: self.role,
            mime: self.mime.unwrap_or_else(|| inferred.into()),
            encoding: stored.encoding,
            content: stored.content,
            size: stored.size,
            blake3: stored.blake3,
            sha256: stored.sha256,
            version_label: self.version_label,
            source_url: self.source_url,
            retrieved_at: self.retrieved_at,
            provenance: generation(None, None),
            rights: RightsInput::apply(self.rights, inherited.clone()),
        })
    }
}

impl WritingInput {
    fn store(&mut self, arena: &Arena, base: &Path) -> Result<(Cid<Bdasl>, Option<String>), Error> {
        let text = read_body(base, self.body.take(), self.body_file.take())?
            .ok_or_else(|| invalid("missing body"))?;
        ingest_body(&*arena.cas, &text)
    }
}

pub(super) fn new_collection(slug: String, title: String) -> Collection {
    Collection {
        slug,
        title,
        description: String::new(),
        items: Vec::new(),
        curator: "staff".into(),
        guide_link: None,
        moria_record: None,
        tags: Vec::new(),
        rights: rights("staff-internal"),
        status: active_status(),
        created_at: UNSPECIFIED_TIME.into(),
        updated_at: UNSPECIFIED_TIME.into(),
    }
}

pub(super) fn empty_note(
    slug: String,
    title: String,
    body_link: Cid<Bdasl>,
    body_inline: Option<String>,
) -> Note {
    Note {
        slug,
        title,
        note_kind: NoteKind::ReadingNote,
        targets: Vec::new(),
        moria_work: None,
        body_format: BodyFormat::Markdown,
        body_link,
        body_inline,
        outbound_refs: Vec::new(),
        author: "staff".into(),
        author_display: None,
        tags: Vec::new(),
        rights: rights("staff-internal"),
        generation: generation(None, None),
        verification: review(None, None, None),
        status: active_status(),
        created_at: UNSPECIFIED_TIME.into(),
        updated_at: UNSPECIFIED_TIME.into(),
    }
}

pub(super) struct Selectors {
    numbers: BTreeMap<NonZeroU64, ObjectId>,
    keys: BTreeMap<String, BTreeSet<ObjectId>>,
    objects: BTreeSet<ObjectId>,
}

impl Selectors {
    pub(super) fn new<'a>(rows: impl IntoIterator<Item = (&'a ObjectId, &'a Row)>) -> Self {
        let mut selectors = Self {
            numbers: BTreeMap::new(),
            keys: BTreeMap::new(),
            objects: BTreeSet::new(),
        };
        selectors.extend(rows);
        selectors
    }

    fn extend<'a>(&mut self, rows: impl IntoIterator<Item = (&'a ObjectId, &'a Row)>) {
        for (&id, row) in rows {
            self.numbers.insert(row.number, id);
            self.objects.insert(id);
            let mut insert = |key: String| {
                self.keys.entry(key).or_default().insert(id);
            };
            insert(row.entity.slug().into());
            insert(format!(
                "{}:{}",
                row.entity.kind().label(),
                row.entity.slug()
            ));
            if let Entity::Work(work) = &row.entity {
                let ids = &work.external_ids;
                for (prefix, value) in [
                    ("doi", &ids.doi),
                    ("arxiv", &ids.arxiv_base),
                    ("arxiv", &ids.arxiv_version),
                    ("isbn", &ids.isbn_10),
                    ("isbn", &ids.isbn_13),
                ] {
                    if let Some(value) = value {
                        insert(format!("{prefix}:{value}"));
                    }
                }
            }
        }
    }

    pub(super) fn resolve(&self, selector: &str) -> Result<(ObjectId, Option<Locator>), Error> {
        // A registered DOI can itself end in text that looks like a locator.
        if selector.contains('@')
            && let Some(doi) = selector.strip_prefix("doi:").and_then(normalize_doi)
            && let Some(ids) = self.keys.get(&format!("doi:{doi}"))
        {
            return match ids.first() {
                Some(&id) if ids.len() == 1 => Ok((id, None)),
                _ => Err(invalid("ambiguous entity selector")),
            };
        }
        let (name, locator) =
            split_selector(selector).ok_or_else(|| invalid("selector or locator syntax"))?;
        let id = if let Some(number) = name.strip_prefix('#') {
            let number = number.parse().context("parse selector number")?;
            self.numbers.get(&number).copied()
        } else if let Ok(bytes) = digest(name) {
            let id = ObjectId(O256::from_array(bytes));
            self.objects.contains(&id).then_some(id)
        } else {
            let name = if let Some(doi) = name.strip_prefix("doi:") {
                format!(
                    "doi:{}",
                    normalize_doi(doi).ok_or_else(|| invalid("DOI selector"))?
                )
            } else if let Some(arxiv) = name.strip_prefix("arxiv:") {
                let (base, version) =
                    normalize_arxiv(arxiv).ok_or_else(|| invalid("arXiv selector"))?;
                format!("arxiv:{}", version.unwrap_or(base))
            } else if let Some(isbn) = name.strip_prefix("isbn:") {
                format!(
                    "isbn:{}",
                    normalize_isbn(isbn).ok_or_else(|| invalid("ISBN selector"))?
                )
            } else {
                name.into()
            };
            match self.keys.get(&name) {
                Some(ids) if ids.len() == 1 => ids.first().copied(),
                Some(_) => return Err(invalid("ambiguous entity selector")),
                None => None,
            }
        };
        id.map(|id| (id, locator)).ok_or_else(|| Error::Operation {
            operation: "resolve entity selector",
            source: format!("unknown entity selector {selector:?}").into(),
        })
    }
}

pub(super) fn target(id: ObjectId, entity: &Entity) -> EntityRef {
    EntityRef {
        object: id,
        expected_profile: Some(entity.tag().into()),
    }
}

pub(super) struct Pins<'a> {
    arena: &'a Arena,
    staged: &'a commit::Staged<'a>,
    selectors: Selectors,
    cut: Cell<Option<Cid<Bdasl>>>,
}

impl<'a> Pins<'a> {
    pub(super) fn new(arena: &'a Arena, staged: &'a commit::Staged<'a>) -> Self {
        Self {
            arena,
            staged,
            selectors: Selectors::new(&staged.rows),
            cut: Cell::new(None),
        }
    }

    fn cut(&self) -> Result<Cid<Bdasl>, Error> {
        if let Some(cut) = self.cut.get() {
            return Ok(cut);
        }
        let cut = Commit {
            state: self.staged.store_cut_state(self.arena)?.root(),
            parents: vec![self.arena.head],
            metadata: Value::Null,
        }
        .store(&*self.arena.cas)
        .context("store ingestion citation cut")?;
        self.cut.set(Some(cut));
        Ok(cut)
    }

    pub(super) fn anchor(
        &self,
        selector: &str,
    ) -> Result<(EntityRef, AtCutCitation, Option<Locator>), Error> {
        let (id, locator) = self.selectors.resolve(selector)?;
        let row = &self.staged.rows[&id];
        let target = target(id, &row.entity);
        let cut = match self.arena.cite(id)? {
            Some(cut) if cut.value == row.cid => cut,
            _ => AtCutCitation {
                commit: self.cut()?,
                object: id,
                value: row.cid,
                profile: target.expected_profile.clone(),
            },
        };
        Ok((target, cut, locator))
    }
}

impl Arena {
    /// List the current bindings in arena number order.
    pub fn entities(&self) -> Result<Vec<EntityBinding>, Error> {
        let mut entities: Vec<_> = read_rows(self, &bindings::Bindings::new(self)?)?
            .into_iter()
            .map(|(object_id, row)| EntityBinding {
                object_id,
                number: row.number,
                value_cid: row.cid,
                entity: row.entity,
            })
            .collect();
        entities.sort_unstable_by_key(|entry| entry.number);
        Ok(entities)
    }

    /// Resolve an arena number, slug, external ID, or hexadecimal object ID.
    pub fn resolve_selector(&self, selector: &str) -> Result<(ObjectId, Option<Locator>), Error> {
        if selector.contains('@')
            && let Some(doi) = selector.strip_prefix("doi:").and_then(normalize_doi)
        {
            let ids = self.lookup_ids(IndexKind::Doi, &doi)?;
            match ids.as_slice() {
                [id] => return Ok((*id, None)),
                [] => {}
                _ => return Err(invalid("ambiguous entity selector")),
            }
        }
        let (name, locator) =
            split_selector(selector).ok_or_else(|| invalid("selector or locator syntax"))?;
        let id = if name.starts_with('#') || digest(name).is_ok() {
            self.identify_selector(name)?
        } else {
            let ids = if let Some(doi) = name.strip_prefix("doi:") {
                let doi = normalize_doi(doi).ok_or_else(|| invalid("DOI selector"))?;
                self.lookup_ids(IndexKind::Doi, &doi)?
            } else if let Some(isbn) = name.strip_prefix("isbn:") {
                let isbn = normalize_isbn(isbn).ok_or_else(|| invalid("ISBN selector"))?;
                self.lookup_ids(IndexKind::Isbn, &isbn)?
            } else if let Some(arxiv) = name.strip_prefix("arxiv:") {
                let (base, version) =
                    normalize_arxiv(arxiv).ok_or_else(|| invalid("arXiv selector"))?;
                let mut ids = Vec::new();
                for id in self.lookup_ids(IndexKind::Arxiv, &base)? {
                    if version.is_none()
                        || matches!(self.get(id)?, Some(Entity::Work(work)) if work.external_ids.arxiv_version == version)
                    {
                        ids.push(id);
                    }
                }
                ids
            } else if let Some((family, slug)) = name.split_once(':') {
                let mut ids = Vec::new();
                for id in self.lookup_ids(IndexKind::Slug, slug)? {
                    if self
                        .get(id)?
                        .is_some_and(|entity| entity.kind().label() == family)
                    {
                        ids.push(id);
                    }
                }
                ids
            } else {
                self.lookup_ids(IndexKind::Slug, name)?
            };
            match ids.as_slice() {
                [id] => Some(*id),
                [] => None,
                _ => return Err(invalid("ambiguous entity selector")),
            }
        };
        id.map(|id| (id, locator)).ok_or_else(|| Error::Operation {
            operation: "resolve entity selector",
            source: format!("unknown entity selector {selector:?}").into(),
        })
    }

    /// Apply a YAML or JSON manifest using paths relative to the manifest's directory.
    pub fn apply_manifest(
        &self,
        mut manifest: IngestManifest,
        base: &Path,
        dry_run: bool,
    ) -> Result<IngestResult, Error> {
        let arena = self.ingest_base(dry_run)?;
        let message = manifest.commit_message.take();
        let (batch, staged) = arena.compile_staged(manifest, base)?;
        arena.finish_ingest(batch, Some(staged), message, dry_run.then_some(self))
    }

    pub(super) fn ingest_base(&self, dry_run: bool) -> Result<Self, Error> {
        let cas = if dry_run {
            Arc::new(PreviewCas {
                base: self.cas.clone(),
                writes: Default::default(),
            }) as Arc<dyn Cas>
        } else {
            self.cas.clone()
        };
        Self::open(cas, self.head)
    }

    /// Compile a manifest into a batch for this arena cut.
    ///
    /// Compilation stores artifact, body, and citation blocks. Use
    /// [`Arena::apply_manifest`] to validate the final commit, attach the
    /// commit message, or preview the result in temporary storage.
    pub fn compile_manifest(
        &self,
        manifest: IngestManifest,
        base: &Path,
    ) -> Result<BatchManifest, Error> {
        self.compile_staged(manifest, base).map(|(batch, _)| batch)
    }

    fn compile_staged(
        &self,
        manifest: IngestManifest,
        base: &Path,
    ) -> Result<(BatchManifest, commit::Staged<'_>), Error> {
        let mut batch = BatchManifest::default();
        let mut work_edges = Vec::new();
        for input in manifest.works {
            let slug = input.slug.unwrap_or_else(|| slug(&input.title));
            let work_rights = RightsInput::apply(input.rights_default, rights("private-reference"));
            let mut external_ids = input.external_ids;
            external_ids.normalize()?;
            let artifacts = input
                .artifacts
                .into_iter()
                .map(|artifact| artifact.store(self, base, &work_rights))
                .collect::<Result<_, _>>()?;
            work_edges.push((slug.clone(), input.collections, input.relations));
            batch.works.push(Work {
                slug,
                work_kind: input.work_kind,
                title_key: key(&input.title),
                title: input.title,
                abstract_text: input.abstract_text,
                issued_year: input
                    .issued_year
                    .or_else(|| input.issued_date.first().copied()),
                issued_date: input.issued_date,
                venue: input.venue,
                tags: input.tags,
                external_ids,
                book_meta: input.book_meta,
                authors: input
                    .authors
                    .into_iter()
                    .map(|a| a.record(ContributorRole::Author))
                    .collect(),
                contributors: input
                    .contributors
                    .into_iter()
                    .map(|a| a.record(ContributorRole::Contributor))
                    .collect(),
                toc: input.toc,
                bibtex: input.bibtex,
                csl: input.csl,
                extra: input.extra,
                artifacts,
                rights_default: work_rights,
                moria_record: None,
                moria_notes: None,
                moria_artifacts: None,
                status: active_status(),
            });
        }
        let mut note_targets = Vec::new();
        for input in manifest.notes {
            let mut w = input.writing;
            let (link, inline) = w.store(self, base)?;
            let mut note = empty_note(w.slug, w.title, link, inline);
            note.note_kind = input.note_kind;
            note.body_format = w.body_format.unwrap_or(BodyFormat::Markdown);
            note.author = w.author;
            note.author_display = w.author_display;
            note.tags = w.tags;
            note.rights = RightsInput::apply(w.rights, note.rights);
            note.generation = generation(w.generation_mode, w.model);
            note_targets.push(input.targets);
            batch.notes.push(note);
        }
        let mut distillation_sources = Vec::new();
        for input in manifest.distillations {
            let mut w = input.writing;
            let (body_link, body_inline) = w.store(self, base)?;
            let key_claims = match input.claims_file {
                Some(_) if !input.claims.is_empty() => {
                    return Err(invalid("provide one claims source"));
                }
                Some(file) => serde_yaml::from_str(&read_manifest_text(base, &file)?)
                    .context("parse claims file")?,
                None => input.claims,
            };
            if input.sources.is_empty() {
                return Err(invalid("distillation has no sources"));
            }
            let id = object_id_for_slug(EntityKind::Distillation, &w.slug);
            // A draft supplies the identity that the final batch will assign. Its
            // provisional source is replaced before the published record is built.
            let draft_source = DistillationSource {
                target: EntityRef {
                    object: id,
                    expected_profile: None,
                },
                at_cut: AtCutCitation {
                    commit: self.head,
                    object: id,
                    value: self.head,
                    profile: None,
                },
                locator: None,
                role: SourceRole::PrimarySource,
                artifact_blake3: None,
            };
            distillation_sources.push(input.sources);
            batch.distillations.push(Distillation {
                slug: w.slug,
                title: w.title,
                summary: String::new(),
                distillation_kind: input.distillation_kind,
                sources: vec![draft_source],
                key_claims,
                assumptions: Vec::new(),
                proof_or_method_sketch: None,
                open_questions: Vec::new(),
                body_format: w.body_format.unwrap_or(BodyFormat::Markdown),
                body_encoding: BodyEncoding::Raw,
                body_inline,
                body_link,
                outbound_refs: Vec::new(),
                authored_by: w.author,
                authored_by_display: w.author_display,
                tags: w.tags,
                rights: RightsInput::apply(w.rights, rights("staff-internal")),
                generation: generation(w.generation_mode, w.model),
                verification: review(input.verification_status, input.verification_note, None),
                status: active_status(),
                created_at: UNSPECIFIED_TIME.into(),
                updated_at: UNSPECIFIED_TIME.into(),
            });
        }
        let mut collection_changes = Vec::new();
        for input in manifest.collections {
            let id = object_id_for_slug(EntityKind::Collection, &input.slug);
            let mut collection = match self.get(id)? {
                Some(Entity::Collection(collection)) => *collection,
                _ => new_collection(input.slug.clone(), input.slug),
            };
            if let Some(title) = input.title {
                collection.title = title;
            }
            if let Some(description) = input.description {
                collection.description = description;
            }
            if let Some(tags) = input.tags {
                collection.tags = tags;
            }
            collection.rights = RightsInput::apply(input.rights, collection.rights);
            if let Some(guide) = read_body(base, input.guide_body, input.guide_file)? {
                collection.guide_link = Some(ingest_body(&*self.cas, &guide)?.0);
            }
            collection_changes.push((input.add_items, input.remove_items));
            batch.collections.push(collection);
        }
        check_unique(&batch)?;
        let mut staged = self.stage(batch.clone())?;
        check_distinct(&batch, &staged.changed)?;
        let mut pins = Pins::new(self, &staged);
        pins.selectors.extend(&staged.old_rows);
        let resolve = |s: &str| pins.selectors.resolve(s);
        for (note, targets) in batch.notes.iter_mut().zip(note_targets) {
            note.targets = targets
                .iter()
                .map(|selector| {
                    let (target, at_cut, locator) = pins.anchor(selector)?;
                    Ok(AnchoredRef {
                        target,
                        at_cut: Some(at_cut),
                        locator,
                    })
                })
                .collect::<Result<_, Error>>()?;
        }
        for (distillation, sources) in batch.distillations.iter_mut().zip(distillation_sources) {
            distillation.sources = sources
                .iter()
                .map(|source| {
                    let (target, at_cut, locator) = pins.anchor(&source.target)?;
                    let artifact_blake3 =
                        source.artifact_blake3.as_deref().map(digest).transpose()?;
                    Ok(DistillationSource {
                        target,
                        at_cut,
                        locator,
                        role: source.role,
                        artifact_blake3,
                    })
                })
                .collect::<Result<_, Error>>()?;
        }
        for (collection, (additions, removals)) in
            batch.collections.iter_mut().zip(collection_changes)
        {
            let removals = removals
                .iter()
                .map(|item| resolve(item))
                .collect::<Result<Vec<_>, _>>()?;
            collection.items.retain(|item| {
                !removals.iter().any(|(id, loc)| {
                    *id == item.target.object && (loc.is_none() || *loc == item.locator)
                })
            });
            for selector in additions {
                let (id, locator) = resolve(&selector)?;
                add_item(collection, target(id, &staged.rows[&id].entity), locator);
            }
        }
        for (slug, collections, edges) in work_edges {
            let (from, _) = resolve(&format!("work:{slug}"))?;
            for edge in edges {
                batch.relations.push(Relation {
                    from,
                    kind: edge.kind,
                    to: resolve(&edge.target)?.0,
                });
            }
            for selector in collections {
                let (id, _) = resolve(&selector)?;
                let Entity::Collection(existing) = &staged.rows[&id].entity else {
                    return Err(invalid("work membership target is not a collection"));
                };
                let index = batch
                    .collections
                    .iter()
                    .position(|c| c.slug == existing.slug)
                    .unwrap_or_else(|| {
                        batch.collections.push((**existing).clone());
                        batch.collections.len() - 1
                    });
                add_item(
                    &mut batch.collections[index],
                    target(from, &staged.rows[&from].entity),
                    None,
                );
            }
        }
        for edge in manifest.relations {
            batch.relations.push(Relation {
                from: resolve(&edge.from)?.0,
                kind: edge.kind,
                to: resolve(&edge.to)?.0,
            });
        }
        let final_selectors = Selectors::new(&staged.rows);
        for note in &batch.notes {
            let (id, _) = final_selectors.resolve(&format!("note:{}", note.slug))?;
            staged.update(id, |entity| {
                if let Entity::Note(record) = entity {
                    let inherited = std::mem::take(&mut record.targets);
                    record.targets.clone_from(&note.targets);
                    if let Some(owner) = record.moria_work
                        && !record
                            .targets
                            .iter()
                            .any(|target| target.target.object == owner)
                    {
                        record.targets.extend(inherited);
                    }
                }
            })?;
        }
        for distillation in &batch.distillations {
            let (id, _) =
                final_selectors.resolve(&format!("distillation:{}", distillation.slug))?;
            staged.update(id, |entity| {
                if let Entity::Distillation(record) = entity {
                    record.sources.clone_from(&distillation.sources);
                }
            })?;
        }
        for collection in &batch.collections {
            let (id, _) = final_selectors.resolve(&format!("collection:{}", collection.slug))?;
            staged.update(id, |entity| {
                if let Entity::Collection(record) = entity {
                    record.items.clone_from(&collection.items);
                }
            })?;
        }
        Ok((batch, staged))
    }

    pub(super) fn finish_ingest(
        &self,
        batch: BatchManifest,
        staged: Option<commit::Staged<'_>>,
        message: Option<String>,
        preview_base: Option<&Arena>,
    ) -> Result<IngestResult, Error> {
        let counts = IngestCounts {
            works: batch.works.len(),
            notes: batch.notes.len(),
            distillations: batch.distillations.len(),
            collections: batch.collections.len(),
            relations: batch.relations.len(),
        };
        let names: BTreeSet<_> = batch
            .works
            .iter()
            .map(|w| (EntityKind::Work, w.slug.clone()))
            .chain(
                batch
                    .notes
                    .iter()
                    .map(|n| (EntityKind::Note, n.slug.clone())),
            )
            .chain(
                batch
                    .distillations
                    .iter()
                    .map(|d| (EntityKind::Distillation, d.slug.clone())),
            )
            .chain(
                batch
                    .collections
                    .iter()
                    .map(|c| (EntityKind::Collection, c.slug.clone())),
            )
            .collect();
        let candidate = match staged {
            Some(staged) => self.commit_staged(staged, batch.relations, message)?,
            None => self.commit_with_message(batch, message)?,
        };
        let assigned = candidate
            .entities()?
            .into_iter()
            .filter(|entry| names.contains(&(entry.entity.kind(), entry.entity.slug().to_owned())))
            .collect();
        let arena = if let Some(original) = preview_base {
            Self::open(original.cas.clone(), original.head)?
        } else {
            candidate
        };
        Ok(IngestResult {
            arena,
            previous_head: self.head,
            dry_run: preview_base.is_some(),
            counts,
            assigned,
        })
    }

    /// Record a distillation review and return the resulting arena cut.
    pub fn verify_distillation(
        &self,
        selector: &str,
        verification: VerificationStatus,
    ) -> Result<Self, Error> {
        let mut distillation = self.distillation(selector)?;
        distillation.verification = verification;
        self.commit_batch(BatchManifest {
            distillations: vec![distillation],
            ..Default::default()
        })
    }

    /// Update metadata-drift source cuts, allowing material changes only when forced.
    pub fn refresh_distillation_cuts(&self, selector: &str, force: bool) -> Result<Self, Error> {
        let mut distillation = self.distillation(selector)?;
        let reports = self.check_stale(&distillation)?;
        let mut replacements = BTreeMap::new();
        for (source, report) in distillation.sources.iter_mut().zip(reports) {
            match report.status {
                Staleness::Fresh => continue,
                Staleness::MissingSource => return Err(invalid("missing distillation source")),
                Staleness::Stale { .. } if !force => {
                    return Err(invalid("materially stale distillation source"));
                }
                Staleness::Stale { .. } | Staleness::MetadataDrift { .. } => {}
            }
            let current = self
                .cite(source.target.object)?
                .ok_or_else(|| invalid("missing distillation source"))?;
            if let Some(digest) = source.artifact_blake3
                && !matches!(self.get(source.target.object)?, Some(Entity::Work(work)) if work.artifacts.iter().any(|a| a.blake3 == digest))
            {
                source.artifact_blake3 = None;
            }
            replacements.insert((source.at_cut.object, source.at_cut.value), current.clone());
            source.at_cut = current;
        }
        for claim in &mut distillation.key_claims {
            for anchor in &mut claim.source_anchors {
                if let Some(cut) = replacements.get(&(anchor.at_cut.object, anchor.at_cut.value)) {
                    anchor.at_cut = cut.clone();
                }
            }
        }
        self.commit_batch(BatchManifest {
            distillations: vec![distillation],
            ..Default::default()
        })
    }

    fn distillation(&self, selector: &str) -> Result<Distillation, Error> {
        let (id, _) = self.resolve_selector(selector)?;
        match self.get(id)? {
            Some(Entity::Distillation(d)) => Ok(*d),
            _ => Err(invalid("selector must name a distillation")),
        }
    }
}

fn check_unique(batch: &BatchManifest) -> Result<(), Error> {
    for slugs in [
        batch
            .works
            .iter()
            .map(|w| w.slug.as_str())
            .collect::<Vec<_>>(),
        batch.notes.iter().map(|n| n.slug.as_str()).collect(),
        batch
            .distillations
            .iter()
            .map(|d| d.slug.as_str())
            .collect(),
        batch.collections.iter().map(|c| c.slug.as_str()).collect(),
    ] {
        if slugs.iter().copied().collect::<BTreeSet<_>>().len() != slugs.len() {
            return Err(invalid("duplicate entity slug in manifest"));
        }
    }
    Ok(())
}

fn check_distinct(batch: &BatchManifest, ids: &BTreeSet<ObjectId>) -> Result<(), Error> {
    if ids.len()
        != batch.works.len()
            + batch.notes.len()
            + batch.distillations.len()
            + batch.collections.len()
    {
        return Err(invalid(
            "multiple manifest entries resolve to the same entity",
        ));
    }
    Ok(())
}

pub(super) fn add_item(collection: &mut Collection, target: EntityRef, locator: Option<Locator>) {
    if !collection
        .items
        .iter()
        .any(|item| item.target.object == target.object && item.locator == locator)
    {
        collection.items.push(CollectionItem {
            target,
            locator,
            at_cut: None,
            note: None,
        });
    }
}

struct PreviewCas {
    base: Arc<dyn Cas>,
    writes: MemoryCas,
}

impl Get for PreviewCas {
    fn get_unchecked(&self, key: &UntypedCid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        match self.writes.get_unchecked(key)? {
            Some(bytes) => Ok(Some(bytes)),
            None => self.base.get_unchecked(key),
        }
    }
}

impl Put for PreviewCas {
    fn put(&self, bytes: Bytes) -> Result<UntypedCid, covalence_cas_trait::Error> {
        self.writes.put(bytes)
    }

    fn put_fact(&self, fact: Fact) -> Result<UntypedCid, covalence_cas_trait::Error> {
        self.writes.put_fact(fact)
    }
}

impl AsyncGet for PreviewCas {
    fn aget_unchecked<'a>(&'a self, key: &'a UntypedCid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for PreviewCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, UntypedCid> {
        ready(self.put(bytes))
    }
}

impl Cas for PreviewCas {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_apply_stores_only_reachable_bindings() {
        use covalence_cas_car::{CarLimits, CarV2WriteOptions};

        let store = Arc::new(MemoryCas::default());
        let arena = Arena::create(store.clone(), crate::default_domain_id()).unwrap();
        let manifest = IngestManifest::parse(
            r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: source, title: Source, work_kind: paper}
notes:
  - {slug: note, title: Note, note_kind: reading_note, targets: ['source@p2'], body: Plain, author: staff}
collections:
  - {slug: selection, title: Selection, add_items: [source]}
"#,
        ).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let result = arena.apply_manifest(manifest, dir.path(), false).unwrap();
        assert_eq!(result.assigned.len(), 3);
        let archive = result
            .arena
            .export_car(&CarV2WriteOptions::default())
            .unwrap();
        let imported = Arc::new(MemoryCas::default());
        Arena::import_car(
            imported.clone(),
            &archive[..],
            &CarLimits::default(),
            Limits {
                blocks: 1_000,
                bytes: 10_000_000,
                rows: 1_000,
            },
        )
        .unwrap();
        assert_eq!(
            store.len(),
            imported.len(),
            "manifest left unreachable blocks"
        );
    }

    #[test]
    fn manifest_paths_reject_absolute_paths_and_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("nested")).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "text").unwrap();
        for path in [file.to_str().unwrap(), "../file", "nested/../file"] {
            assert!(manifest_path(dir.path(), path).is_err(), "{path}");
        }
        assert_eq!(read_manifest_text(dir.path(), "./file").unwrap(), "text");
    }

    #[cfg(unix)]
    #[test]
    fn manifest_paths_reject_symlink_targets_and_ancestors() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        fs::create_dir(&base).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "outside").unwrap();
        symlink(&file, base.join("linked-file")).unwrap();
        symlink(dir.path(), base.join("linked-directory")).unwrap();
        for path in ["linked-file", "linked-directory/file"] {
            let error = manifest_path(&base, path).unwrap_err();
            assert!(error.to_string().contains("symbolic link"), "{path}");
        }
    }

    #[test]
    fn note_and_distillation_reject_unknown_fields_and_accept_python_aliases() {
        let note = r#"
slug: correction
title: Correction
note_kind: erratum
targets: ['#1']
body_format: latex
body: Text
author: staff
author_display: Reader
tags: [logic]
rights: {status: staff-internal, redistributable: false, license: MIT}
generation_mode: agent_assisted
model: example
"#;
        let parsed: NoteInput = serde_yaml::from_str(note).unwrap();
        assert_eq!(parsed.note_kind, NoteKind::ErratumNote);
        let error = serde_yaml::from_str::<NoteInput>(&format!("{note}target: '#1'\n"))
            .err()
            .unwrap();
        assert!(error.to_string().contains("unknown field `target`"));

        let distillation = r#"
slug: synthesis
title: Synthesis
distillation_kind: other
sources: [{target: '#1', role: primary}, {target: '#2', role: background}]
body_file: body.md
body_format: plain
author: staff
author_display: Reader
tags: [logic]
rights: {status: staff-internal, redistributable: false}
generation_mode: agent_generated
model: example
claims: []
claims_file: claims.yaml
verification_status: agent_checked
verification_note: Checked
"#;
        let parsed: DistillationInput = serde_yaml::from_str(distillation).unwrap();
        assert_eq!(
            parsed.verification_status,
            Some(ReviewState::AutomatedChecksPassed)
        );
        assert_eq!(parsed.sources[0].role, SourceRole::PrimarySource);
        let error =
            serde_yaml::from_str::<DistillationInput>(&format!("{distillation}tag: logic\n"))
                .err()
                .unwrap();
        assert!(error.to_string().contains("unknown field `tag`"));
    }

    #[test]
    fn doi_selectors_resolve_at_signs_and_locator_suffixes() {
        let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id())
            .unwrap()
            .apply_manifest(IngestManifest::parse(r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: paper, title: Paper, work_kind: paper, external_ids: {doi: '10.1234/a@b'}}
  - {slug: exact, title: Exact DOI, work_kind: paper, external_ids: {doi: '10.1234/a@p2'}}
notes:
  - {slug: note, title: Note, note_kind: reading_note, author: staff, targets: ['doi:10.1234/a@b@p2'], body: '[[doi:10.1234/a@b]] [[doi:10.1234/a@p2]]'}
"#).unwrap(), Path::new("."), false).unwrap().arena;
        let (id, locator) = arena.resolve_selector("doi:10.1234/a@b").unwrap();
        assert!(locator.is_none());
        let (located, locator) = arena.resolve_selector("doi:10.1234/a@b@p2").unwrap();
        assert_eq!(located, id);
        assert_eq!(locator.unwrap().page_start, Some(2));
        let exact = arena.resolve_selector("exact").unwrap().0;
        assert_eq!(
            arena.resolve_selector("doi:10.1234/a@p2").unwrap(),
            (exact, None)
        );
        arena
            .verify(ArenaLimits {
                blocks: 10_000,
                bytes: 16 * 1024 * 1024,
                rows: 10_000,
            })
            .unwrap();
    }
}
