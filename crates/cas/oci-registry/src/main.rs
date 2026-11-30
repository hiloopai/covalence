use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use covalence_cas_oci::{Closure, Image, Limits, Rosetta, import_from};
use covalence_cas_oci_registry::{
    DockerCredentials, Layout, PushScope, Registry, RegistryConfig, RegistryReference,
};
use covalence_cas_sqlite::{Sha256Policy, SqliteCas};
use covalence_lib_cli::clap::{self, Args as ClapArgs, Parser, Subcommand, ValueEnum};
use covalence_lib_error::BoxError;
use covalence_lib_sqlite::{
    Connection, OptionalExtension,
    rusqlite::{Transaction, TransactionBehavior, params},
};
use covalence_oci_spec::{Digest, Manifest, PlatformSelector, Reference};
use serde_json::json;

#[derive(Parser)]
#[command(
    name = "covalence-oci",
    about = "Verify and move OCI images through a content-addressed store"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pull exact image content and retain a verified rootfs.
    Pull {
        #[arg(long)]
        cas: PathBuf,
        #[arg(long = "ref")]
        reference: RegistryReference,
        #[arg(long, default_value = "linux/amd64")]
        platform: PlatformSelector,
        #[arg(long, value_enum, default_value = "selected")]
        closure: PullClosure,
        #[command(flatten)]
        network: Network,
    },
    /// Pull standalone referrers and retain their verified imports.
    PullReferrers {
        #[arg(long)]
        cas: PathBuf,
        #[arg(long = "ref")]
        reference: RegistryReference,
        #[arg(long)]
        artifact_type: Option<String>,
        #[command(flatten)]
        network: Network,
    },
    /// Verify an OCI layout in CAS and push it to a registry.
    Push {
        #[arg(long)]
        cas: PathBuf,
        #[arg(long)]
        layout: PathBuf,
        #[arg(long = "ref")]
        reference: RegistryReference,
        #[arg(long, value_enum, default_value = "selected")]
        scope: Scope,
        #[arg(long, default_value = "linux/amd64")]
        platform: PlatformSelector,
        #[command(flatten)]
        network: Network,
    },
    /// Write a retained rootfs as a portable Unix directory.
    #[cfg(unix)]
    Project {
        #[arg(long)]
        cas: PathBuf,
        #[arg(long)]
        manifest: Digest,
        #[arg(long)]
        out: PathBuf,
    },
    /// Serve a retained portable rootfs on a read-only Linux mount.
    #[cfg(target_os = "linux")]
    Mount {
        #[arg(long)]
        cas: PathBuf,
        #[arg(long)]
        manifest: Digest,
        #[arg(long)]
        mountpoint: PathBuf,
    },
}

#[derive(ClapArgs)]
struct Network {
    #[arg(long)]
    insecure_http: bool,
    #[arg(long, requires = "token_service")]
    token_realm: Option<String>,
    #[arg(long, requires = "token_realm")]
    token_service: Option<String>,
    #[arg(long = "blob-redirect-origin")]
    redirects: Vec<String>,
    #[arg(long = "descriptor-url-origin")]
    descriptor_urls: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum PullClosure {
    Selected,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum Scope {
    Selected,
    Whole,
}

impl From<PullClosure> for Closure {
    fn from(value: PullClosure) -> Self {
        match value {
            PullClosure::Selected => Self::Selected,
            PullClosure::All => Self::AllPlatforms,
        }
    }
}

fn registry(reference: &RegistryReference, network: Network) -> Result<Registry, BoxError> {
    let dir = env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".docker")));
    let credentials = match dir {
        Some(dir) => DockerCredentials::open(dir.join("config.json"))?,
        None => DockerCredentials::default(),
    };
    let name = reference.registry();
    let mut config = RegistryConfig::default().insecure_http(network.insecure_http);
    if let Some((realm, service)) = network.token_realm.zip(network.token_service) {
        config = config.trust_realm(name, &realm, &service)?;
    }
    for origin in network.redirects {
        config = config.trust_blob_redirect(name, &origin)?;
    }
    for origin in network.descriptor_urls {
        config = config.trust_descriptor_url(name, &origin)?;
    }
    Ok(Registry::new(config, Arc::new(credentials)))
}

fn store(path: &Path) -> Result<Arc<SqliteCas>, BoxError> {
    fs::create_dir_all(path)?;
    let db = path.join("cas.db");
    let cas = if db.exists() {
        SqliteCas::open(db)
    } else {
        SqliteCas::open_with(db, Sha256Policy::OnDemand)
    }?;
    Ok(Arc::new(cas))
}

fn remember(
    dir: &Path,
    cas: Arc<SqliteCas>,
    image: &Image,
    source: Option<&RegistryReference>,
) -> Result<(), BoxError> {
    catalog_transaction(dir, |tx| {
        if let Some(source) = source {
            let pinned = pinned_reference(source, &image.index().digest);
            update_catalog(tx, cas, |map| Ok(map.record_import(image, &pinned)?))?;
        }
        tx.execute("INSERT INTO images VALUES (?1, ?2) ON CONFLICT(manifest) DO UPDATE SET record=excluded.record",
            params![image.manifest().digest.as_str(), image.record().to_string()])?;
        Ok(())
    })
}

fn pinned_reference(source: &RegistryReference, digest: &Digest) -> String {
    format!("{}/{}@{}", source.registry(), source.repository(), digest)
}

fn catalog_transaction(
    dir: &Path,
    run: impl FnOnce(&Transaction<'_>) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let mut db = Connection::open(dir.join("images.db"))?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    db.execute_batch("
        CREATE TABLE IF NOT EXISTS images (manifest TEXT PRIMARY KEY, record TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS rosetta (id INTEGER PRIMARY KEY CHECK(id = 0), root TEXT NOT NULL);
    ")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    run(&tx)?;
    tx.commit()?;
    Ok(())
}

fn update_catalog(
    tx: &Transaction<'_>,
    cas: Arc<SqliteCas>,
    update: impl FnOnce(&mut Rosetta) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let previous: Option<String> = tx
        .query_row("SELECT root FROM rosetta WHERE id=0", [], |row| row.get(0))
        .optional()?;
    let mut map = match previous {
        Some(root) => Rosetta::open(cas, root.parse()?),
        None => Rosetta::empty(cas)?,
    };
    update(&mut map)?;
    tx.execute(
        "INSERT INTO rosetta VALUES (0, ?1) ON CONFLICT(id) DO UPDATE SET root=excluded.root",
        [map.root().to_string()],
    )?;
    Ok(())
}

#[cfg(unix)]
fn reopen(path: &Path, manifest: &Digest) -> Result<(Arc<SqliteCas>, Image), BoxError> {
    let cas = Arc::new(SqliteCas::open(path.join("cas.db"))?);
    let db = Connection::open_with_flags(
        path.join("images.db"),
        covalence_lib_sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let record: String = db
        .query_row(
            "SELECT record FROM images WHERE manifest=?1",
            [manifest.as_str()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or("manifest has no retained image record")?;
    let image = Image::open(cas.clone(), record.parse()?, Limits::default())?;
    if image.manifest().digest != *manifest {
        return Err("stored image record names another manifest".into());
    }
    Ok((cas, image))
}

#[cfg(unix)]
fn project(image: &Image, out: &Path) -> Result<(), BoxError> {
    use covalence_cas_vfs::{Entry, file};
    use std::io::Write as _;
    use std::os::unix::{
        ffi::OsStrExt as _,
        fs::{PermissionsExt as _, symlink},
    };

    if out.symlink_metadata().is_ok() {
        return Err("projection destination already exists".into());
    }
    let tree = image.rootfs().tree();
    let parent = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stage = tempfile::tempdir_in(parent)?;
    for entry in tree.walk()? {
        let (path, entry) = entry?;
        let mut dest = stage.path().to_path_buf();
        dest.extend(path.names().map(std::ffi::OsStr::from_bytes));
        match entry {
            Entry::Directory { .. } => fs::create_dir(dest)?,
            Entry::Symlink { target } => symlink(std::ffi::OsStr::from_bytes(&target), dest)?,
            Entry::File {
                executable,
                content,
            } => {
                let mut output = fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(dest)?;
                let mut offset = 0;
                while offset < content.size {
                    let bytes = file::read(
                        tree.cas().as_ref(),
                        tree.profile(),
                        content,
                        offset,
                        1 << 20,
                    )?;
                    output.write_all(&bytes)?;
                    offset += bytes.len() as u64;
                }
                output.set_permissions(fs::Permissions::from_mode(if executable {
                    0o755
                } else {
                    0o644
                }))?;
            }
        }
    }
    fs::rename(stage.path(), out)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn mount(cas: Arc<SqliteCas>, image: &Image, mountpoint: &Path) -> Result<(), BoxError> {
    use covalence_cas_mount::{readonly::ReadOnly, service};
    use std::os::fd::AsFd as _;

    let backend = Arc::new(ReadOnly::local_basis(image.rootfs().tree().root(), cas)?);
    let control = tempfile::tempdir()?;
    let stop = service::stop_fd()?;
    service::serve(
        backend,
        mountpoint,
        &control.path().join("control.sock"),
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
        0,
        stop.as_fd(),
    )?;
    Ok(())
}

fn main() -> Result<(), BoxError> {
    match Args::parse().command {
        Command::Pull {
            cas,
            reference,
            platform,
            closure,
            network,
        } => {
            let store = store(&cas)?;
            let image = registry(&reference, network)?.pull(
                store.clone(),
                &reference,
                &platform,
                closure.into(),
                Limits::default(),
            )?;
            let manifest = Manifest::from_json(&image.blob(&image.manifest().digest)?)?;
            remember(&cas, store, &image, Some(&reference))?;
            println!(
                "{}",
                json!({
                    "manifest_digest": image.manifest().digest,
                    "config_digest": manifest.config.digest,
                    "rootfs_cid": image.rootfs().root().to_string(),
                    "image_record_cid": image.record().to_string(),
                    "verified_blob_count": image.verified_descriptors().count(),
                    "verified_blob_bytes": image.verified_descriptors().map(|desc| desc.size).sum::<u64>(),
                })
            );
        }
        Command::PullReferrers {
            cas,
            reference,
            artifact_type,
            network,
        } => {
            let registry = registry(&reference, network)?;
            let subject = match reference.reference() {
                Reference::Digest(digest) => digest.clone(),
                Reference::Tag(_) => registry.resolve(&reference)?.digest,
            };
            let store = store(&cas)?;
            let mut retained = Vec::new();
            for descriptor in registry.referrers(&reference, &subject, artifact_type.as_deref())? {
                let artifact = registry.pull_artifact(
                    store.clone(),
                    &reference,
                    &descriptor,
                    &subject,
                    Limits::default(),
                )?;
                let from = pinned_reference(&reference, &descriptor.digest);
                catalog_transaction(&cas, |tx| {
                    update_catalog(tx, store.clone(), |map| {
                        Ok(map.record_artifact(&artifact, &from)?)
                    })
                })?;
                retained.push(json!({"digest": descriptor.digest, "complete": artifact.has_complete_closure()}));
            }
            println!("{}", json!({"subject": subject, "referrers": retained}));
        }
        Command::Push {
            cas,
            layout,
            reference,
            scope,
            platform,
            network,
        } => {
            let mut layout = Layout::open(layout)?;
            let root = match layout.roots() {
                [root] => root,
                roots => {
                    let mut matches = roots.iter().filter(|root| {
                        root.annotations
                            .get("org.opencontainers.image.ref.name")
                            .is_some_and(|tag| tag == reference.reference().as_str())
                            || root.digest.as_str() == reference.reference().as_str()
                    });
                    let selected = matches
                        .next()
                        .ok_or("layout must name a single root or match the target reference")?;
                    if matches.next().is_some() {
                        return Err("multiple layout roots match the target reference".into());
                    }
                    selected
                }
            }
            .clone();
            let (closure, scope) = match scope {
                Scope::Selected => (Closure::Selected, PushScope::SelectedManifest),
                Scope::Whole => (Closure::AllPlatforms, PushScope::WholeIndex),
            };
            let store = store(&cas)?;
            let image = import_from(
                store.clone(),
                &root,
                &platform,
                closure,
                &mut layout,
                Limits::default(),
            )?;
            remember(&cas, store, &image, None)?;
            let descriptor = registry(&reference, network)?.push(&image, &reference, scope)?;
            println!(
                "{}",
                json!({"digest": descriptor.digest, "bytes": descriptor.size})
            );
        }
        #[cfg(unix)]
        Command::Project { cas, manifest, out } => {
            let (_, image) = reopen(&cas, &manifest)?;
            project(&image, &out)?;
        }
        #[cfg(target_os = "linux")]
        Command::Mount {
            cas,
            manifest,
            mountpoint,
        } => {
            let (cas, image) = reopen(&cas, &manifest)?;
            mount(cas, &image, &mountpoint)?;
        }
    }
    Ok(())
}
