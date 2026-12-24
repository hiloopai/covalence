use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    io::{self, Seek as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use covalence_cas_oci::{Error as ImageError, Recipe, RecipeError, Rootfs, write_canonical_tar};
use covalence_cas_trait::Cas;
use covalence_lib_process::{Exit, Limits, Output, local::LocalChild, run};
use covalence_lib_serde::Deserialize;
use covalence_oci_spec::{Descriptor, Platform, PlatformSelector, Repository};
use tempfile::TempDir;
use tokio::process;

use crate::{
    Build, RecipeRef,
    builder::{Builder, Capabilities, Error, async_trait, blocking, load},
};

/// Limits for asking a daemon what it has.
const ASK: Limits = Limits {
    time: Duration::from_secs(30),
    output: 1 << 20,
};
/// How much of a build's log to read. Its end says why a build failed.
const LOG: usize = 64 << 20;
/// How much of the end of a log to report.
const TAIL: usize = 4 << 10;

/// Where the staged inputs of a build lie, below its scratch directory.
const CONTEXT: &str = "context";
const DOCKERFILE: &str = "dockerfile";
const METADATA: &str = "metadata.json";

/// Builds with a BuildKit daemon, local or remote, and pushes to one
/// repository.
///
/// It runs the `buildctl` command, which finds registry credentials in the
/// Docker configuration of this user. The front page says how a recipe becomes
/// a build.
#[derive(Clone)]
pub struct BuildKit {
    program: PathBuf,
    address: String,
    tls: Option<PathBuf>,
    repository: Repository,
    insecure: bool,
    frontend: Repository,
    secrets: BTreeMap<String, String>,
    time: Duration,
}

impl BuildKit {
    /// Build with the daemon at `address` and push to `repository`, such as
    /// `ghcr.io/acme/app`. One build can run for at most `time`.
    ///
    /// The address is one that `buildctl --addr` takes:
    ///
    /// - `unix:///run/buildkit/buildkitd.sock` or `tcp://builder.example:1234`
    /// - `docker-container://name`, also for a builder that `docker buildx`
    ///   made, or `kube-pod://name`
    pub fn new(address: &str, repository: &str, time: Duration) -> Result<Self, Error> {
        if !address.contains("://") {
            return Err(Error::Config {
                reason: "expected the address of a BuildKit daemon, such as tcp://host:1234",
            });
        }
        Ok(Self {
            program: "buildctl".into(),
            address: address.into(),
            tls: None,
            repository: self::repository(repository)?,
            insecure: false,
            frontend: self::repository("docker/dockerfile")?,
            secrets: BTreeMap::new(),
            time,
        })
    }

    /// Run the `buildctl` at this absolute path instead of the one on the
    /// `PATH`.
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Result<Self, Error> {
        self.program = absolute(program)?;
        Ok(self)
    }

    /// Prove who both sides are with the `ca.pem`, `cert.pem` and `key.pem` in
    /// this absolute directory. Use this for every daemon on a network.
    pub fn with_tls(mut self, directory: impl Into<PathBuf>) -> Result<Self, Error> {
        self.tls = Some(absolute(directory)?);
        Ok(self)
    }

    /// Pull the Dockerfile frontend from this repository instead of
    /// `docker/dockerfile`. The recipe has its digest.
    pub fn with_frontend(mut self, repository: &str) -> Result<Self, Error> {
        self.frontend = self::repository(repository)?;
        Ok(self)
    }

    /// Push over plain HTTP. Only for a registry on this host.
    pub fn with_insecure_registry(mut self) -> Self {
        self.insecure = true;
        self
    }

    /// Allow a recipe to mount this secret by its ID.
    pub fn grant_secret(mut self, id: &str, value: &str) -> Self {
        self.secrets.insert(id.into(), value.into());
        self
    }

    /// The arguments that [`Builder::build`] gives `buildctl`, to see what a
    /// recipe does without building it.
    ///
    /// Paths are relative to a scratch directory with the staged inputs. No
    /// argument has the value of a secret.
    pub fn arguments(&self, recipe: &Recipe) -> Vec<String> {
        let settings = &recipe.builder.serialization;
        let platform = PlatformSelector::from(&recipe.platform);
        let mut args = vec![
            "build".into(),
            "--progress=plain".into(),
            format!("--local=context={CONTEXT}"),
            format!("--local=dockerfile={DOCKERFILE}"),
            "--frontend=gateway.v0".into(),
            format!(
                "--opt=source={}",
                self.frontend.pin(recipe.builder.frontend_digest.clone())
            ),
            format!("--opt=platform={platform}"),
        ];
        for (name, value) in &recipe.build_args {
            args.push(format!("--opt=build-arg:{name}={value}"));
        }
        // The exporter clamps times to this too. A recipe that also has it as
        // a build argument gives the same time.
        args.push(format!(
            "--opt=build-arg:SOURCE_DATE_EPOCH={}",
            recipe.source_date_epoch
        ));
        for id in &recipe.secret_ids {
            args.push(format!("--secret=id={id},src={}", secret(id)));
        }
        let output = [
            "type=image".into(),
            format!("name={}", self.repository),
            "push=true".into(),
            "push-by-digest=true".into(),
            format!("registry.insecure={}", self.insecure),
            format!("oci-mediatypes={}", settings.oci_mediatypes),
            format!("compatibility-version={}", settings.compatibility_version),
            format!("compression={}", settings.compression),
            format!("compression-level={}", settings.compression_level),
            format!("force-compression={}", settings.force_compression),
            "rewrite-timestamp=true".into(),
        ];
        args.push(format!("--output={}", output.join(",")));
        args.push(format!("--metadata-file={METADATA}"));
        args
    }

    /// Write what a build reads to a directory that only this user can open.
    fn stage(&self, store: Arc<dyn Cas>, recipe: &Recipe) -> Result<TempDir, Error> {
        let scratch = tempfile::tempdir().map_err(Error::unavailable)?;
        let path = |name: &str| scratch.path().join(name);
        let staged = || -> io::Result<()> {
            fs::create_dir(path(CONTEXT))?;
            fs::create_dir(path(DOCKERFILE))?;
            fs::write(path(DOCKERFILE).join("Dockerfile"), &recipe.dockerfile)?;
            // The stored context is what is left after its ignore file was
            // applied. This keeps BuildKit from applying another.
            fs::write(
                path(DOCKERFILE).join("Dockerfile.dockerignore"),
                "# The context is already filtered.\n",
            )?;
            for id in &recipe.secret_ids {
                if let Some(value) = self.secrets.get(id) {
                    fs::write(path(&secret(id)), value)?;
                }
            }
            Ok(())
        };
        staged().map_err(Error::unavailable)?;
        extract(store, recipe, &path(CONTEXT))?;
        Ok(scratch)
    }

    /// Run `buildctl` in a directory.
    async fn buildctl(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        directory: &Path,
        limits: Limits,
    ) -> Result<Output, Error> {
        let mut command = process::Command::new(&self.program);
        command.arg("--addr").arg(&self.address);
        if let Some(tls) = &self.tls {
            command.arg("--tlsdir").arg(tls);
        }
        command.args(args).current_dir(directory);
        let child = LocalChild::spawn_host(command).map_err(Error::unavailable)?;
        run(child, b"", limits).await.map_err(Error::unavailable)
    }
}

#[async_trait]
impl Builder for BuildKit {
    async fn capabilities(&self) -> Result<Capabilities, Error> {
        let args = ["debug", "workers", "--format={{json .}}"];
        let output = self.buildctl(args, Path::new("/"), ASK).await?;
        if output.exit != Exit::Code(0) {
            return Err(Error::unavailable(tail(&output.stderr)));
        }
        let workers: Vec<Worker> =
            serde_json::from_slice(&output.stdout).map_err(Error::unavailable)?;
        // A daemon builds with its first worker.
        let worker = workers.into_iter().next();
        let worker = worker.ok_or_else(|| Error::unavailable("the daemon has no worker"))?;
        let platforms = worker.platforms.iter();
        Ok(Capabilities {
            buildkit_version: worker.buildkit_version.version,
            package_snapshots: false,
            platforms: platforms
                .map(|platform| PlatformSelector::from(platform).to_string())
                .collect(),
            secrets: self.secrets.keys().cloned().collect(),
        })
    }

    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error> {
        let inputs = load(store.clone(), recipe).await?;
        // `buildctl` would take the rest of such a name as its value.
        if inputs.build_args.keys().any(|name| name.contains('=')) {
            let reason = "a build argument has = in its name";
            return Err(RecipeError::Invalid { reason }.into());
        }
        self.capabilities().await?.check(&inputs)?;
        let args = self.arguments(&inputs);
        let builder = self.clone();
        let scratch = blocking(move || builder.stage(store, &inputs)).await?;
        let limits = Limits {
            time: self.time,
            output: LOG,
        };
        let output = self.buildctl(args, scratch.path(), limits).await?;
        if output.exit != Exit::Code(0) {
            return Err(failure(&output.stderr));
        }
        blocking(move || {
            let metadata = fs::read(scratch.path().join(METADATA));
            let metadata = metadata.map_err(Error::unavailable)?;
            let Metadata { image } =
                serde_json::from_slice(&metadata).map_err(Error::unavailable)?;
            Ok(image)
        })
        .await
        .map(|image| Build {
            recipe,
            image: self.repository.pin(image.digest),
            media_type: image.media_type,
            size: image.size,
        })
    }
}

/// A worker as `buildctl debug workers` prints it.
#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "camelCase")]
struct Worker {
    platforms: Vec<Platform>,
    buildkit_version: Version,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Version {
    version: String,
}

/// What a build reports about its image.
#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Metadata {
    #[serde(rename = "containerimage.descriptor")]
    image: Descriptor,
}

fn absolute(path: impl Into<PathBuf>) -> Result<PathBuf, Error> {
    let path = path.into();
    if path.is_absolute() {
        Ok(path)
    } else {
        // `buildctl` runs in a scratch directory.
        Err(Error::Config {
            reason: "expected an absolute path",
        })
    }
}

fn repository(text: &str) -> Result<Repository, Error> {
    text.parse().map_err(|_| Error::Config {
        reason: "expected a repository without a tag, such as ghcr.io/acme/app",
    })
}

/// The file with the value of a secret.
fn secret(id: &str) -> String {
    format!("secret-{id}")
}

/// Write the files of a recipe's context, with their modes and times.
fn extract(store: Arc<dyn Cas>, recipe: &Recipe, to: &Path) -> Result<(), Error> {
    let context = Rootfs::open(store, recipe.context).map_err(|error| match error {
        ImageError::Record => Error::Recipe {
            source: RecipeError::Invalid {
                reason: "the context has no file metadata; make it from a directory",
            },
        },
        error => Error::unavailable(error),
    })?;
    let mut archive = tempfile::tempfile().map_err(Error::unavailable)?;
    write_canonical_tar(&context, recipe.source_date_epoch, &mut archive)
        .map_err(Error::unavailable)?;
    archive.rewind().map_err(Error::unavailable)?;
    let mut archive = tar::Archive::new(io::BufReader::new(archive));
    archive.set_preserve_permissions(true);
    archive.unpack(to).map_err(Error::unavailable)
}

/// Tell a recipe that does not build from a builder that does not work.
fn failure(log: &[u8]) -> Error {
    let log = tail(log);
    // The last line says why. Those before it can repeat a command's output.
    let last = log.lines().last().unwrap_or_default();
    let recipe = [
        "did not complete successfully: exit code:",
        "dockerfile parse error",
    ];
    if last.starts_with("error: failed to solve: ") && recipe.iter().any(|why| last.contains(why)) {
        Error::Failed { log }
    } else {
        Error::unavailable(log)
    }
}

fn tail(log: &[u8]) -> String {
    let log = &log[log.len().saturating_sub(TAIL)..];
    String::from_utf8_lossy(log).trim().to_owned()
}
