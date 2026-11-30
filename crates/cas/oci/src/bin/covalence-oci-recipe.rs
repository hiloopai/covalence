//! Local OCI ingestion and convergence commands for recipe build harnesses.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use covalence_cas_oci::{
    Builder, CanaryScanner, Image, ImageError, Limits, Recipe, converge, descriptor,
    import_platform, ingest_recipe, ingest_recipe_with, load_recipe, runnable_identity,
    to_oci_config, verify_convergence_independently, write_canonical_tar,
};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Format, Sha256};
use covalence_lib_cli::clap::{self, Parser, Subcommand};
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use covalence_lib_serde::Deserialize;
use covalence_lib_sqlite::{Blob, Connection, Transaction};
use covalence_oci_spec::{Descriptor, Digest, Index, Platform, PlatformSelector, media_type};
use serde_json::{Value, json};
use sha2::Digest as _;

#[derive(Parser)]
#[command(about = "Ingest local OCI recipes and verify image convergence")]
struct Cli {
    /// SQLite CAS database.
    #[arg(long, global = true)]
    cas: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate pinned inputs and store the recipe.
    IngestRecipe {
        /// Path to the recipe parameters JSON.
        #[arg(long)]
        recipe: PathBuf,
        /// Path to the Dockerfile.
        #[arg(long)]
        dockerfile: PathBuf,
        /// Directory sent as the Docker build context.
        #[arg(long)]
        context: PathBuf,
        /// OCI layout supplying blobs for bases or package snapshots. Repeat as needed.
        #[arg(long = "input-layout")]
        input_layouts: Vec<PathBuf>,
    },
    /// Import the selected platform from an OCI layout and report its identities.
    ImportLayout {
        /// OCI layout directory.
        #[arg(long)]
        layout: PathBuf,
        /// Target os/architecture[/variant]. Use the recipe's target when supplied.
        #[arg(long)]
        platform: Option<PlatformSelector>,
        /// Maximum mtime in the canonical tar. Use the recipe's epoch when supplied.
        #[arg(long)]
        source_date_epoch: Option<u64>,
        /// A recipe CID returned by ingest-recipe to associate with this import.
        #[arg(long)]
        recipe_cid: Option<Cid<Bdasl>>,
    },
    /// Compare imported image records, then check both filesystem roots independently.
    Converge {
        /// Image record CID from the first import.
        #[arg(long)]
        a: Cid<Bdasl>,
        /// Image record CID from the second import.
        #[arg(long)]
        b: Cid<Bdasl>,
    },
    /// Search given build outputs for a canary. Exit 1 on a match, 2 on a scan error.
    ScanCanary {
        /// Read the exact canary bytes from this file.
        #[arg(long)]
        canary_file: PathBuf,
        /// OCI layout directory. Repeat as needed.
        #[arg(long = "layout")]
        layouts: Vec<PathBuf>,
        /// A log file or directory. Repeat as needed.
        #[arg(long = "log")]
        logs: Vec<PathBuf>,
        /// Also verify and scan the named recipe records. Repeat as needed.
        #[arg(long = "recipe-cid")]
        recipes: Vec<Cid<Bdasl>>,
    },
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct RecipeParameters {
    #[serde(default)]
    bases: Vec<(String, Descriptor)>,
    #[serde(default)]
    package_snapshots: Vec<(String, Descriptor)>,
    builder: Builder,
    platform: Platform,
    #[serde(default)]
    build_args: BTreeMap<String, String>,
    #[serde(default)]
    secret_ids: Vec<String>,
    source_date_epoch: u64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn store(path: Option<&Path>) -> Result<Arc<dyn Cas>, BoxError> {
    Ok(Arc::new(SqliteCas::open(
        path.ok_or_else(|| invalid("--cas is required"))?,
    )?))
}

fn transfer(source: io::Error) -> ImageError {
    ImageError::Transfer {
        source: source.into(),
    }
}

fn layout_blob(layouts: &[PathBuf], desc: &Descriptor) -> Result<Option<Bytes>, ImageError> {
    if desc.digest.registered().is_none() || desc.size > Limits::default().max_blob_bytes {
        return Err(ImageError::Invalid {
            reason: "invalid layout blob digest or size",
        });
    }
    for root in layouts {
        let location = root
            .join("blobs")
            .join(desc.digest.algorithm())
            .join(desc.digest.encoded());
        match File::open(location) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(desc.size + 1)
                    .read_to_end(&mut bytes)
                    .map_err(transfer)?;
                return Ok(Some(bytes.into()));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(transfer(error)),
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn admit(
    cas: Arc<dyn Cas>,
    parameters: &Path,
    dockerfile: &Path,
    context: &Path,
    layouts: &[PathBuf],
) -> Result<Value, BoxError> {
    use covalence_cas_oci::{hash_build_context, hash_build_context_with_ignore};

    let params: RecipeParameters = serde_json::from_slice(&fs::read(parameters)?)?;
    let ignore = dockerfile.with_file_name({
        let mut name = dockerfile
            .file_name()
            .ok_or_else(|| invalid("Dockerfile name required"))?
            .to_os_string();
        name.push(".dockerignore");
        name
    });
    let context = match fs::symlink_metadata(&ignore) {
        Ok(_) => hash_build_context_with_ignore(cas.clone(), context, &ignore)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            hash_build_context(cas.clone(), context)?
        }
        Err(error) => return Err(error.into()),
    };
    let recipe = Recipe {
        dockerfile: fs::read(dockerfile)?.into(),
        context,
        bases: params.bases,
        package_snapshots: params.package_snapshots,
        builder: params.builder,
        platform: params.platform,
        build_args: params.build_args,
        secret_ids: params.secret_ids,
        source_date_epoch: params.source_date_epoch,
    };
    let cid = if layouts.is_empty() {
        ingest_recipe(cas, &recipe)?
    } else {
        ingest_recipe_with(cas, &recipe, |desc| layout_blob(layouts, desc))?
    };
    Ok(json!({ "recipe_cid": cid.to_string(), "context_root_cid": context.to_string() }))
}

fn import_layout(
    cas: Arc<dyn Cas>,
    layout: PathBuf,
    mut platform: Option<PlatformSelector>,
    mut epoch: Option<u64>,
    recipe_cid: Option<Cid<Bdasl>>,
) -> Result<Value, BoxError> {
    if let Some(cid) = recipe_cid {
        let recipe = load_recipe(cas.clone(), &cid)?;
        let selected = PlatformSelector {
            os: recipe.platform.os,
            architecture: recipe.platform.architecture,
            variant: recipe.platform.variant,
        };
        if platform.as_ref().is_some_and(|value| value != &selected)
            || epoch.is_some_and(|value| value != recipe.source_date_epoch)
        {
            return Err(
                invalid("the platform or timestamp ceiling disagrees with the recipe").into(),
            );
        }
        platform = Some(selected);
        epoch = Some(recipe.source_date_epoch);
    }
    let platform = platform.ok_or_else(|| invalid("--platform or --recipe-cid is required"))?;
    let epoch = epoch.ok_or_else(|| invalid("--source-date-epoch or --recipe-cid is required"))?;
    let marker: Value = serde_json::from_slice(&fs::read(layout.join("oci-layout"))?)?;
    if marker.get("imageLayoutVersion").and_then(Value::as_str) != Some("1.0.0") {
        return Err(invalid("unsupported OCI layout version").into());
    }
    let mut index = Vec::new();
    let limits = Limits::default();
    File::open(layout.join("index.json"))?
        .take(limits.max_blob_bytes + 1)
        .read_to_end(&mut index)?;
    if index.len() as u64 > limits.max_blob_bytes {
        return Err(invalid("OCI layout index exceeds the admission limit").into());
    }
    let index: Bytes = index.into();
    let index_descriptor = Descriptor {
        media_type: media_type::OCI_INDEX.into(),
        digest: Digest::sha256(&index),
        size: index.len() as u64,
        urls: Vec::new(),
        annotations: BTreeMap::new(),
        platform: None,
        extra: BTreeMap::new(),
    };
    let document = Index::from_json(&index)?;
    if document
        .media_type
        .as_deref()
        .is_some_and(|media| media != media_type::OCI_INDEX)
        || document.extra.contains_key("artifactType")
        || document.extra.contains_key("subject")
    {
        return Err(invalid("layout index must be an OCI image index").into());
    }
    // OCI layout writers such as crane omit platform on the sole image
    // descriptor. Use the exact manifest and verify its config's platform.
    let root = match document.manifests.as_slice() {
        [only]
            if only.platform.is_none()
                && media_type::is_image_manifest(&only.media_type)
                && !only.is_attestation() =>
        {
            only
        }
        _ => &index_descriptor,
    };
    let image = import_platform(
        cas,
        root,
        &platform,
        |desc| {
            if desc.digest == index_descriptor.digest {
                Ok(index.clone())
            } else {
                layout_blob(std::slice::from_ref(&layout), desc)?.ok_or_else(|| {
                    ImageError::NotFound {
                        digest: desc.digest.clone(),
                    }
                })
            }
        },
        limits,
    )?;
    let runnable = descriptor(&image)?;
    let mut hash = HashWriter(sha2::Sha256::new());
    write_canonical_tar(image.rootfs(), epoch, &mut hash)?;
    let (config, _) = image.selected_config()?;
    let manifest = image.selected_manifest()?;
    let mut report = json!({
        "record_cid": image.record().to_string(),
        "manifest_digest": image.manifest().digest,
        "config_digest": config.digest,
        "diff_ids": image.diff_ids()?,
        "layers": manifest.layers.iter().map(|desc| json!({"digest": desc.digest, "size": desc.size})).collect::<Vec<_>>(),
        "rootfs_root_cid": image.rootfs().root().to_string(),
        "runnable_identity_cid": runnable_identity(&runnable)?.to_string(),
        "runnable_config": to_oci_config(&runnable)?,
        "canonical_tar_sha256": Digest::from(Sha256::new(Format::SHA2_256, &hash.0.finalize())?).encoded(),
    });
    if let Some(cid) = recipe_cid {
        report["recipe_cid"] = json!(cid.to_string());
    }
    Ok(report)
}

struct HashWriter(sha2::Sha256);

impl io::Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn compare(cas: Arc<dyn Cas>, a: Cid<Bdasl>, b: Cid<Bdasl>) -> Result<Value, BoxError> {
    let a = Image::open(cas.clone(), a, Limits::default())?;
    let b = Image::open(cas.clone(), b, Limits::default())?;
    let report = converge(cas.clone(), &a, &b)?;
    let verified = verify_convergence_independently(cas, a.rootfs().root(), b.rootfs().root())?;
    if report.rootfs_equal != verified.rootfs_equal
        || report.identical_files != verified.identical_files
        || report.identical_file_blocks != verified.identical_file_blocks
        || report.shared_blocks != verified.shared_blocks
        || report.differences != verified.differences
    {
        return Err(invalid("convergence and the independent tree walk disagree").into());
    }
    let mut output = json!({
        "rootfs_equal": report.rootfs_equal,
        "identical_files": report.identical_files,
        "identical_file_blocks": report.identical_file_blocks,
        "shared_blocks": report.shared_blocks,
        "runnable_equal": report.runnable_equal,
        "differences": report.differences.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "independently_verified": true,
    });
    if let Some(ratio) = report.shared_ratio() {
        output["shared_ratio"] = json!(ratio);
    }
    Ok(output)
}

struct BlobReader<'a> {
    blob: Blob<'a>,
    offset: u64,
}

impl std::io::Read for BlobReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = (self.blob.len() as u64).saturating_sub(self.offset);
        let amount = buf.len().min(remaining as usize);
        if amount != 0 {
            self.blob
                .read_at_exact(&mut buf[..amount], self.offset as usize)
                .map_err(std::io::Error::other)?;
            self.offset += amount as u64;
        }
        Ok(amount)
    }
}

impl std::io::Seek for BlobReader<'_> {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        self.offset = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => (self.blob.len() as u64).checked_add_signed(delta),
            SeekFrom::Current(delta) => self.offset.checked_add_signed(delta),
        }
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        Ok(self.offset)
    }
}

fn scan_sqlite(path: &Path, scanner: &CanaryScanner) -> Result<bool, BoxError> {
    // CAS has no enumeration method. Scan inline SQLite payloads in one
    // read snapshot, including unreferenced objects and WAL-visible data.
    let db = Connection::open_read_only(path)?;
    let snapshot = Transaction::deferred(&db)?;
    let mut select = snapshot.prepare("SELECT blobid, storage FROM blobs ORDER BY blobid")?;
    let mut rows = select.rows(())?;
    while let Some(mut row) = rows.next()? {
        let id: i64 = row.column(0)?;
        let storage: String = row.column(1)?;
        if !storage.is_empty() {
            return Err(invalid("cannot scan non-inline SQLite CAS objects").into());
        }
        let blob = snapshot.blob_open("blobs", "data", id)?;
        if scanner.scan_blob(BlobReader { blob, offset: 0 })? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn scan(
    database: Option<&Path>,
    canary_file: &Path,
    outputs: impl IntoIterator<Item = PathBuf>,
    recipes: &[Cid<Bdasl>],
) -> Result<bool, BoxError> {
    if database.is_none() && !recipes.is_empty() {
        return Err(invalid("--cas is required with --recipe-cid").into());
    }
    let scanner = CanaryScanner::new(&fs::read(canary_file)?)
        .ok_or_else(|| invalid("the canary file is empty"))?;
    let mut any = database.is_some();
    for path in outputs {
        any = true;
        if scanner.scan_path(&path)? {
            return Ok(true);
        }
    }
    if !any {
        return Err(invalid("select at least one OCI layout, log or SQLite CAS").into());
    }
    if let Some(path) = database {
        if scan_sqlite(path, &scanner)? {
            return Ok(true);
        }
        if !recipes.is_empty() {
            let cas = store(Some(path))?;
            for cid in recipes {
                load_recipe(cas.clone(), cid)?;
            }
            return Ok(scanner.scan_cas(&*cas, recipes.iter().copied())?);
        }
    }
    Ok(false)
}

fn run(cli: Cli) -> Result<(Value, ExitCode), BoxError> {
    let path = cli.cas.as_deref();
    let output = match cli.command {
        Command::IngestRecipe {
            recipe,
            dockerfile,
            context,
            input_layouts,
        } => {
            #[cfg(unix)]
            {
                admit(store(path)?, &recipe, &dockerfile, &context, &input_layouts)?
            }
            #[cfg(not(unix))]
            {
                let _ = (recipe, dockerfile, context, input_layouts);
                return Err(invalid("build context capture requires a Unix host").into());
            }
        }
        Command::ImportLayout {
            layout,
            platform,
            source_date_epoch,
            recipe_cid,
        } => import_layout(
            store(path)?,
            layout,
            platform,
            source_date_epoch,
            recipe_cid,
        )?,
        Command::Converge { a, b } => compare(store(path)?, a, b)?,
        Command::ScanCanary {
            canary_file,
            layouts,
            logs,
            recipes,
        } => {
            let found = scan(
                path,
                &canary_file,
                layouts.into_iter().chain(logs),
                &recipes,
            )?;
            return Ok((
                json!({ "canary_found": found }),
                if found {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                },
            ));
        }
    };
    Ok((output, ExitCode::SUCCESS))
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok((report, status)) => {
            println!("{report}");
            status
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
