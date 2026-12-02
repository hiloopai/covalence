//! Command-line access to a local or archived literature arena.
#![deny(missing_docs)]

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use covalence_app_lit::{
    Arena, ArenaLimits, DomainId, Entity, EntityBinding, EntityKind, IndexKind, IngestManifest,
    IngestResult, MoriaImportOptions, ObjectId, RelationKind, ReviewState, Staleness,
    VerificationStatus, default_domain_id, export_moria_dir, import_moria_dir,
};
use covalence_cas_car::{CarLimits, CarV2WriteOptions};
use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_cli::clap::{self, Parser, Subcommand};
use covalence_lib_error::BoxError;
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::NamedTempFile;

type Result<T> = std::result::Result<T, BoxError>;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Persistent SQLite CAS; its head is stored beside it.
    #[arg(long, global = true, conflicts_with = "car_in")]
    store: Option<PathBuf>,
    /// Read an arena from this CARv2 archive.
    #[arg(long, global = true)]
    car_in: Option<PathBuf>,
    /// Write the resulting head and its closure as CARv2.
    #[arg(long, global = true)]
    car_out: Option<PathBuf>,
    /// Choose the input head; otherwise use the stored head or archive root.
    #[arg(long, global = true)]
    head: Option<Cid<Bdasl>>,
    /// Write a compact JSON response to stdout.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize a new arena.
    Init {
        /// Use a custom 256-bit numbering domain.
        #[arg(long)]
        domain_hex: Option<String>,
    },
    /// Apply a YAML or JSON ingestion manifest.
    Apply {
        /// Manifest file.
        #[arg(short, long)]
        file: PathBuf,
        /// Validate and show proposed assignments.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show one entity.
    Show { selector: String },
    /// Find entities by structured filters or full-text search.
    Find {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        collection: Option<String>,
        #[arg(long)]
        search: Option<String>,
    },
    /// List connections to an entity.
    Backlinks { selector: String },
    /// Check pinned distillation sources against the current records.
    CheckStale {
        #[arg(conflicts_with = "all")]
        selector: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Update a distillation's source cuts.
    RefreshCuts {
        selector: String,
        /// Also update cuts with changed material.
        #[arg(long)]
        force: bool,
    },
    /// Record a review of a distillation.
    VerifyDistill {
        selector: String,
        #[arg(long, value_parser = review_state)]
        status: ReviewState,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        reviewer: Option<String>,
    },
    /// Verify the arena state and its indexes.
    Verify {
        /// Verify recorded artifact sizes, digests, and storage layouts.
        #[arg(long)]
        full_artifacts: bool,
    },
    /// Import a Moria papers directory.
    ImportMoria {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        dry_run: bool,
        /// Admit archive files with changed sizes or digests.
        #[arg(long)]
        allow_digest_mismatch: bool,
    },
    /// Export imported Moria papers to a directory.
    ExportMoria {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Export the complete arena closure as CARv2.
    ExportCar {
        #[arg(long)]
        out: PathBuf,
    },
    /// Verify and import a CARv2 archive.
    ImportCar {
        #[arg(long = "in")]
        input: PathBuf,
    },
}

const LIMITS: ArenaLimits = ArenaLimits {
    blocks: 1_000_000,
    bytes: 64 * 1024 * 1024 * 1024,
    rows: 10_000_000,
};

fn review_state(input: &str) -> std::result::Result<ReviewState, serde_json::Error> {
    serde_json::from_value(json!(input))
}

fn domain(input: &str) -> Result<DomainId> {
    if input.len() != 64 || !input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected 64 hexadecimal digits for the numbering domain".into());
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[2 * i..2 * i + 2], 16)?;
    }
    Ok(DomainId(O256::from_array(bytes)))
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    name.into()
}

fn atomic_file(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn import_car(cas: Arc<dyn Cas>, path: &Path, head: Option<Cid<Bdasl>>) -> Result<Arena> {
    let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    Ok(Arena::import_car_at(
        cas,
        BufReader::new(file),
        head,
        &CarLimits::default(),
        LIMITS,
    )?)
}

fn export_car(arena: &Arena, path: &Path) -> Result<()> {
    atomic_file(path, |file| {
        arena.export_car_to(file, &CarV2WriteOptions::default())?;
        Ok(())
    })
}

fn summary(binding: &EntityBinding) -> Value {
    json!({
        "number": binding.number,
        "kind": binding.entity.kind(),
        "slug": binding.entity.slug(),
        "object_id": binding.object_id.0.to_string(),
        "value_cid": binding.value_cid.to_string(),
    })
}

fn record(entity: &Entity) -> Result<Value> {
    Ok(match entity {
        Entity::Work(work) => serde_json::to_value(work)?,
        Entity::Note(note) => serde_json::to_value(note)?,
        Entity::Distillation(distillation) => serde_json::to_value(distillation)?,
        Entity::Collection(collection) => serde_json::to_value(collection)?,
    })
}

fn selected<'a>(
    arena: &Arena,
    entities: &'a [EntityBinding],
    selector: &str,
) -> Result<&'a EntityBinding> {
    let (id, _) = arena.resolve_selector(selector)?;
    entities
        .iter()
        .find(|entry| entry.object_id == id)
        .ok_or_else(|| "selector resolved outside arena listing".into())
}

fn binding(arena: &Arena, object_id: ObjectId) -> Result<EntityBinding> {
    let number = arena
        .number(object_id)?
        .ok_or("entity has no arena number")?;
    let entity = arena.get(object_id)?.ok_or("entity is absent")?;
    let citation = arena
        .cite(object_id)?
        .ok_or("entity has no value binding")?;
    Ok(EntityBinding {
        object_id,
        number,
        value_cid: citation.value,
        entity,
    })
}

fn intersect(ids: &mut Option<BTreeSet<ObjectId>>, matches: BTreeSet<ObjectId>) {
    if let Some(ids) = ids {
        ids.retain(|id| matches.contains(id));
    } else {
        *ids = Some(matches);
    }
}

fn find(
    arena: &Arena,
    kind: Option<&str>,
    author: Option<&str>,
    tag: Option<&str>,
    collection: Option<&str>,
    search: Option<&str>,
) -> Result<Value> {
    let mut ids = None;
    let lookup = |kind, key| -> Result<BTreeSet<_>> {
        Ok(arena.lookup_ids(kind, key)?.into_iter().collect())
    };
    if let Some(kind) = kind {
        let mut matches = lookup(IndexKind::Kind, kind)?;
        if !kind.contains(':') {
            for family in ["work", "note", "distillation"] {
                matches.extend(arena.lookup_ids(IndexKind::Kind, &format!("{family}:{kind}"))?);
            }
        }
        intersect(&mut ids, matches);
    }
    if let Some(author) = author {
        let mut matches = lookup(IndexKind::Author, author)?;
        let normalized = author
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if normalized != author {
            matches.extend(arena.lookup_ids(IndexKind::Author, &normalized)?);
        }
        intersect(&mut ids, matches);
    }
    if let Some(tag) = tag {
        intersect(&mut ids, lookup(IndexKind::Tag, tag)?);
    }
    if let Some(selector) = collection {
        let (id, _) = arena.resolve_selector(selector)?;
        let entry = binding(arena, id)?;
        if entry.entity.kind() != EntityKind::Collection {
            return Err("collection filter requires a collection selector".into());
        }
        intersect(
            &mut ids,
            lookup(IndexKind::Collection, &entry.number.to_string())?,
        );
    }
    if let Some(query) = search
        && ids.as_ref().is_none_or(|ids| !ids.is_empty())
        && arena.identify(std::num::NonZeroU64::MIN)?.is_some()
    {
        intersect(
            &mut ids,
            arena.search_ids(query, usize::MAX)?.into_iter().collect(),
        );
    }
    let mut entries = match ids {
        Some(ids) => ids
            .into_iter()
            .map(|id| binding(arena, id))
            .collect::<Result<Vec<_>>>()?,
        None if search.is_some() => Vec::new(),
        None => arena.entities()?,
    };
    entries.sort_unstable_by_key(|entry| entry.number);
    let results: Vec<_> = entries.iter().map(summary).collect();
    Ok(json!({ "head": arena.head().to_string(), "results": results }))
}

fn backlinks(arena: &Arena, selector: &str) -> Result<Value> {
    let entities = arena.entities()?;
    let target = selected(arena, &entities, selector)?;
    let by_id: BTreeMap<ObjectId, _> = entities
        .iter()
        .map(|entry| (entry.object_id, entry))
        .collect();
    let mut outgoing = Vec::new();
    let mut incoming = Vec::new();
    let mut groups = BTreeMap::<EntityKind, BTreeSet<_>>::new();
    for edge in arena.relations()?.edges {
        if edge.from == target.object_id {
            let destination = by_id.get(&edge.to).ok_or("missing backlink destination")?;
            outgoing.push(json!({ "kind": edge.kind, "target": summary(destination) }));
        }
        if edge.to == target.object_id {
            let source = by_id.get(&edge.from).ok_or("missing backlink origin")?;
            incoming.push(json!({ "kind": edge.kind, "source": summary(source) }));
            match edge.kind {
                RelationKind::Collects
                | RelationKind::Annotates
                | RelationKind::Distills
                | RelationKind::Synthesizes
                | RelationKind::Mentions => {
                    groups
                        .entry(source.entity.kind())
                        .or_default()
                        .insert(edge.from);
                }
                _ => {}
            }
        }
    }
    let group = |kind| {
        groups
            .get(&kind)
            .into_iter()
            .flatten()
            .map(|id| summary(by_id[id]))
            .collect::<Vec<_>>()
    };
    Ok(
        json!({ "target": summary(target), "outgoing": outgoing, "incoming": incoming,
        "notes": group(EntityKind::Note), "distillations": group(EntityKind::Distillation),
        "collections": group(EntityKind::Collection) }),
    )
}

fn stale(arena: &Arena, selector: Option<&str>) -> Result<Value> {
    let entities = arena.entities()?;
    let entries: Vec<_> = if let Some(selector) = selector {
        let binding = selected(arena, &entities, selector)?;
        if binding.entity.kind() != EntityKind::Distillation {
            return Err("selector must name a distillation".into());
        }
        vec![binding]
    } else {
        entities
            .iter()
            .filter(|entry| entry.entity.kind() == EntityKind::Distillation)
            .collect()
    };
    let mut reports = Vec::new();
    for entry in entries {
        let Entity::Distillation(distillation) = &entry.entity else {
            continue;
        };
        let sources: Vec<_> = arena.check_stale(distillation)?.into_iter().map(|source| {
            let (status, current) = match source.status {
                Staleness::Fresh => ("FRESH", Some(source.source.value)),
                Staleness::MetadataDrift { current } => ("METADATA_DRIFT", Some(current)),
                Staleness::Stale { current } => ("MATERIAL_STALE", Some(current)),
                Staleness::MissingSource => ("MISSING_SOURCE", None),
            };
            json!({ "status": status, "object_id": source.source.object.0.to_string(),
                "cut": source.source.commit.to_string(), "value_cid": source.source.value.to_string(),
                "current_value_cid": current.map(|cid| cid.to_string()) })
        }).collect();
        reports.push(json!({ "distillation": summary(entry), "sources": sources }));
    }
    Ok(json!({ "head": arena.head().to_string(), "reports": reports }))
}

fn ingest_result(result: IngestResult) -> (Arena, Value, bool) {
    let assigned: Vec<_> = result.assigned.iter().map(summary).collect();
    let response = json!({ "head": result.arena.head().to_string(),
        "previous_head": result.previous_head.to_string(), "dry_run": result.dry_run,
        "assigned": assigned, "counts": result.counts });
    (result.arena, response, !result.dry_run)
}

fn run(args: Args) -> Result<Value> {
    let Args {
        store,
        car_in,
        car_out,
        head,
        command,
        ..
    } = args;
    let sidecar = store.as_deref().map(|path| suffixed(path, ".head"));
    let _lock = store
        .as_deref()
        .map(|path| {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(suffixed(path, ".lock"))?;
            file.lock()?;
            Ok::<_, io::Error>(file)
        })
        .transpose()?;
    let saved_head = sidecar
        .as_ref()
        .map(|path| match fs::read_to_string(path) {
            Ok(text) => text.trim().parse().map(Some).map_err(BoxError::from),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        })
        .transpose()?
        .flatten();
    for path in car_out.iter().chain(match &command {
        Command::ExportCar { out } => Some(out),
        _ => None,
    }) {
        if store.as_ref().is_some_and(|store| {
            same_path(store, path)
                || same_path(&suffixed(store, ".head"), path)
                || same_path(&suffixed(store, ".lock"), path)
        }) {
            return Err("CAR output would overwrite a local store file".into());
        }
    }
    let cas: Arc<dyn Cas> = match store {
        Some(path) => Arc::new(SqliteCas::open(path)?),
        None => Arc::new(MemoryCas::default()),
    };
    let (arena, response, persist) = match command {
        Command::Init { domain_hex } => {
            if saved_head.is_some() || head.is_some() || car_in.is_some() {
                return Err("arena already has an input head".into());
            }
            let domain = domain_hex
                .as_deref()
                .map(domain)
                .transpose()?
                .unwrap_or_else(default_domain_id);
            let arena = Arena::create(cas, domain)?;
            let response =
                json!({ "head": arena.head().to_string(), "domain_id": domain.0.to_string() });
            (arena, response, true)
        }
        Command::ImportCar { input } => {
            if car_in.is_some() {
                return Err("provide one CAR input".into());
            }
            let arena = import_car(cas, &input, head)?;
            let response = json!({ "head": arena.head().to_string() });
            (arena, response, true)
        }
        command => {
            let arena = if let Some(path) = car_in {
                import_car(cas, &path, head)?
            } else {
                Arena::open(
                    cas,
                    head.or(saved_head)
                        .ok_or("missing arena head; use init or supply --car-in")?,
                )?
            };
            match command {
                Command::Apply { file, dry_run } => {
                    let manifest = IngestManifest::parse(
                        &fs::read_to_string(&file)
                            .map_err(|error| format!("read {}: {error}", file.display()))?,
                    )?;
                    ingest_result(arena.apply_manifest(
                        manifest,
                        file.parent().unwrap_or_else(|| Path::new(".")),
                        dry_run,
                    )?)
                }
                Command::ImportMoria {
                    dir,
                    dry_run,
                    allow_digest_mismatch,
                } => ingest_result(import_moria_dir(
                    &arena,
                    &dir,
                    MoriaImportOptions {
                        dry_run,
                        allow_digest_mismatch,
                    },
                )?),
                Command::VerifyDistill {
                    selector,
                    status,
                    note,
                    reviewer,
                } => {
                    let updated = arena.verify_distillation(
                        &selector,
                        VerificationStatus {
                            status,
                            note,
                            reviewed_by: reviewer,
                            reviewed_at: None,
                        },
                    )?;
                    mutation(updated, arena.head())
                }
                Command::RefreshCuts { selector, force } => {
                    let updated = arena.refresh_distillation_cuts(&selector, force)?;
                    mutation(updated, arena.head())
                }
                command => {
                    let response = read_only(&arena, command)?;
                    (arena, response, false)
                }
            }
        }
    };
    if let Some(path) = car_out
        && response["dry_run"] != true
    {
        export_car(&arena, &path)?;
    }
    if persist && let Some(path) = sidecar {
        atomic_file(&path, |file| {
            writeln!(file, "{}", arena.head())?;
            Ok(())
        })?;
    }
    Ok(response)
}

fn same_path(a: &Path, b: &Path) -> bool {
    fn normalized(path: &Path) -> Option<PathBuf> {
        fs::canonicalize(path).ok().or_else(|| {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Some(fs::canonicalize(parent).ok()?.join(path.file_name()?))
        })
    }
    a == b
        || normalized(a)
            .zip(normalized(b))
            .is_some_and(|(a, b)| a == b)
}

fn mutation(arena: Arena, previous: Cid<Bdasl>) -> (Arena, Value, bool) {
    let response =
        json!({ "head": arena.head().to_string(), "previous_head": previous.to_string() });
    (arena, response, true)
}

fn read_only(arena: &Arena, command: Command) -> Result<Value> {
    match command {
        Command::Show { selector } => {
            let (id, _) = arena.resolve_selector(&selector)?;
            let entry = binding(arena, id)?;
            let mut value = summary(&entry);
            value["record"] = record(&entry.entity)?;
            Ok(value)
        }
        Command::Find {
            kind,
            author,
            tag,
            collection,
            search,
        } => find(
            arena,
            kind.as_deref(),
            author.as_deref(),
            tag.as_deref(),
            collection.as_deref(),
            search.as_deref(),
        ),
        Command::Backlinks { selector } => backlinks(arena, &selector),
        Command::CheckStale { selector, .. } => stale(arena, selector.as_deref()),
        Command::Verify { full_artifacts } => {
            arena.verify_with_artifacts(LIMITS, full_artifacts)?;
            let artifacts = if full_artifacts {
                arena
                    .entities()?
                    .into_iter()
                    .map(|entry| match entry.entity {
                        Entity::Work(work) => {
                            work.artifacts.len() + work.moria_artifacts.as_ref().map_or(0, Vec::len)
                        }
                        _ => 0,
                    })
                    .sum::<usize>()
            } else {
                0
            };
            Ok(
                json!({ "head": arena.head().to_string(), "ok": true, "indexes_verified": IndexKind::ALL.len(), "artifacts_verified": artifacts }),
            )
        }
        Command::ExportMoria { dir } => Ok(serde_json::to_value(export_moria_dir(arena, &dir)?)?),
        Command::ExportCar { out } => {
            export_car(arena, &out)?;
            Ok(json!({ "head": arena.head().to_string(), "path": out }))
        }
        _ => unreachable!("mutation dispatched before read-only commands"),
    }
}

fn json_line(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writeln!(writer)?;
    Ok(())
}

fn print_human(writer: &mut impl Write, value: &Value) -> Result<()> {
    if let Some(fields) = value.as_object() {
        for (field, value) in fields {
            let label = field.replace('_', " ");
            match value {
                Value::String(text) => writeln!(writer, "{label}: {text}")?,
                Value::Array(items) => {
                    writeln!(writer, "{label} ({})", items.len())?;
                    for item in items {
                        write!(writer, "  ")?;
                        json_line(writer, item)?;
                    }
                }
                _ => {
                    write!(writer, "{label}: ")?;
                    json_line(writer, value)?;
                }
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = Args::parse();
    let json = args.json;
    let result = run(args).and_then(|value| {
        let mut stdout = io::stdout().lock();
        if json {
            json_line(&mut stdout, &value)
        } else {
            print_human(&mut stdout, &value)
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("covalence-lit: {error}");
            ExitCode::FAILURE
        }
    }
}
