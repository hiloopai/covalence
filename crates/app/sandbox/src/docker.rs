use std::{
    collections::BTreeMap,
    io::{self, Write as _},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use crate::{
    ImageRef, Item, ItemRef, Link, Record, SandboxId, Timestamp,
    capabilities::{Continuity, Exec, Health, Requirements, SandboxProvider, Suspend},
    sandbox::{Child, Command, Exit, Pipes, SandboxRoot, Workspace},
};
use covalence_cas_client::{
    ChunkedFile,
    file::{self, FileReader},
    get_drisl,
};
use covalence_cas_trait::{Get, GetExt as _};
use covalence_lib_cid::Codec;
use covalence_lib_dasl::DecodeProfile;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{self, OptionExt as _, ResultExt as _, Snafu};
use tempfile::{NamedTempFile, TempPath};
use tokio::{
    process,
    sync::Mutex,
    task,
    time::{Instant, timeout},
};

use covalence_lib_process::{Limits, local::LocalChild, run};

/// The label that holds a sandbox's ID.
const SANDBOX: &str = "covalence.sandbox";
/// The label that holds when a sandbox expires, in Unix seconds.
const UNTIL: &str = "covalence.until";
/// The variable that marks the processes of one command.
const PROCESS: &str = "COVALENCE_PROCESS";

/// Limits for one `docker` command that does not run a caller's program.
const CONTROL: Limits = Limits {
    time: Duration::from_secs(120),
    output: 1 << 20,
};

/// Kill every process whose environment has the marker `$1`, including those
/// started meanwhile.
const KILL: &str = r#"found=1
while [ "$found" ]; do
    found=
    for process in /proc/[0-9]*; do
        if grep -qs "$1" "$process/environ"; then
            kill -9 "${process#/proc/}" 2>/dev/null && found=1
        fi
    done
done"#;

/// Why a Docker sandbox could not do what was asked.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A record of the sandbox is invalid or could not be read.
    #[snafu(context(false), display("{source}"))]
    Record {
        /// The record failure.
        source: crate::Error,
    },
    /// The contents of an input could not be read.
    #[snafu(display("could not read input {name}: {source}"))]
    Input {
        /// The name of the input.
        name: String,
        /// The failed read or check.
        source: file::Error,
    },
    /// The sandbox needs something that this provider cannot do or enforce.
    #[snafu(display("unsupported: {reason}"))]
    Unsupported {
        /// What it needs.
        reason: &'static str,
    },
    /// No local image was configured for the image link.
    #[snafu(display("no image is configured for {image}"))]
    Image {
        /// The image link.
        image: ImageRef,
    },
    /// The setup command failed.
    #[snafu(display("setup ended with {exit:?}: {stderr}"))]
    Setup {
        /// How it ended.
        exit: Exit,
        /// The start of its diagnostics.
        stderr: String,
    },
    /// A `docker` command failed.
    #[snafu(display("docker {action} failed: {stderr}"))]
    Docker {
        /// The Docker subcommand.
        action: String,
        /// What it reported.
        stderr: String,
    },
    /// A process could not be run, or ran out of time.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The underlying failure.
        source: io::Error,
    },
}

/// Runs each sandbox as a Docker container.
///
/// It reads records and inputs from `S`. The front page lists what a
/// container can do and what its image needs. Use one `Docker` per Docker
/// daemon: it does not guard against another one creating the same sandbox at
/// the same time.
pub struct Docker<S> {
    store: Arc<S>,
    images: BTreeMap<ImageRef, String>,
    setup: Duration,
    creating: Mutex<()>,
    volumes: BTreeMap<String, String>,
}

impl<S: Get + Send + Sync + 'static> Docker<S> {
    /// Use these local images, each named as for `docker run`.
    ///
    /// Nothing is pulled. A setup command can run for at most `setup`.
    pub fn new(store: S, images: BTreeMap<ImageRef, String>, setup: Duration) -> Self {
        Self {
            store: Arc::new(store),
            images,
            setup,
            creating: Mutex::new(()),
            volumes: BTreeMap::new(),
        }
    }

    /// Allow an alias to mount a named Docker volume. Grant only volumes the
    /// caller may write. Named volumes survive container destruction.
    pub fn grant_volume(&mut self, alias: String, name: String) -> Result<(), Error> {
        if !name.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err(Error::Unsupported {
                reason: "expected a named Docker volume",
            });
        }
        self.volumes.insert(alias, name);
        Ok(())
    }

    /// Destroy the sandboxes that expired before `now`, whoever created them,
    /// and return their IDs.
    pub async fn remove_expired(&self, now: Timestamp) -> Result<Vec<SandboxId>, Error> {
        let format = format!(r#"{{{{.ID}}}} {{{{.Label "{SANDBOX}"}}}} {{{{.Label "{UNTIL}"}}}}"#);
        let filter = format!("label={UNTIL}");
        let listed = docker([
            "ps",
            "-a",
            "--no-trunc",
            "--filter",
            &filter,
            "--format",
            &format,
        ]);
        let mut removed = Vec::new();
        for line in listed.await?.lines() {
            let mut fields = line.split(' ');
            let (Some(container), Some(id), Some(until)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let expired = until
                .parse()
                .is_ok_and(|until: i64| until < now.timestamp());
            if let (true, Ok(id)) = (expired, id.parse()) {
                docker(["rm", "-f", "-v", container]).await?;
                removed.push(id);
            }
        }
        Ok(removed)
    }

    async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&S) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let store = self.store.clone();
        let read = task::spawn_blocking(move || read(&store)).await;
        read.map_err(io::Error::other)?
    }

    /// Start the container, stage its inputs and run its setup command.
    async fn prepare(
        &self,
        container: &str,
        id: SandboxId,
        until: Timestamp,
        workspace: &Workspace,
    ) -> Result<(), Error> {
        let image = workspace.environment.image;
        let image = self.images.get(&image).context(ImageSnafu { image })?;
        let policy = &workspace.policy;
        snafu::ensure!(
            policy.https_hosts.is_empty(),
            UnsupportedSnafu {
                reason: "Docker cannot limit network access to some hosts"
            }
        );
        let cpu = policy.cpu_millis.get();
        let cwd = workspace.startup.cwd.as_str();
        let mut required = policy.requirements.clone();
        let mounts = std::mem::take(&mut required.mounts);
        snafu::ensure!(
            required == Requirements::default(),
            UnsupportedSnafu {
                reason: "Docker cannot enforce the requested sandbox features"
            }
        );
        let mut args = vec!["create".to_owned()];
        for mount in mounts {
            let source = self.volumes.get(&mount.volume).ok_or(Error::Unsupported {
                reason: "volume was not granted",
            })?;
            snafu::ensure!(
                !mount.target.as_str().contains([',', '"']),
                UnsupportedSnafu {
                    reason: "invalid Docker mount target"
                }
            );
            let mode = if mount.read_only { ",readonly" } else { "" };
            args.push(format!(
                "--mount=type=volume,src={source},dst={},volume-nocopy{mode}",
                mount.target
            ));
        }
        args.extend(
            [
                "--pull=never",
                "--init",
                "--network=none",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--pids-limit=4096",
                &format!("--cpus={}.{:03}", cpu / 1000, cpu % 1000),
                &format!("--memory={}m", policy.memory_mib),
                &format!("--memory-swap={}m", policy.memory_mib),
                &format!("--label={SANDBOX}={id}"),
                &format!("--label={UNTIL}={}", until.timestamp()),
                &format!("--name={container}"),
                &format!("--workdir={cwd}"),
                "--entrypoint=tail",
                image,
                "-f",
                "/dev/null",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        docker_with(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            Bytes::new(),
        )
        .await?;
        docker(["start", container]).await?;
        for (name, item) in workspace.startup.inputs.iter() {
            self.stage(container, name.as_str(), item).await?;
        }
        if let Some(argv) = &workspace.startup.setup {
            let child = exec(container, &Command::new(argv.clone()))?;
            let limits = Limits {
                time: self.setup,
                output: 1 << 16,
            };
            let output = run(child, b"", limits).await?;
            snafu::ensure!(
                output.exit == Exit::Code(0),
                SetupSnafu {
                    exit: output.exit,
                    stderr: text(&output.stderr)
                }
            );
        }
        Ok(())
    }

    /// Write one input below the working directory, a block at a time.
    async fn stage(&self, container: &str, name: &str, item: ItemRef) -> Result<(), Error> {
        let path = format!("./{name}");
        let shell = |script, input| {
            docker_with(
                ["exec", "-i", container, "sh", "-ec", script, "sh", &path],
                input,
            )
        };
        let create = r#"case "$1" in ./*/*) mkdir -p "${1%/*}";; esac; : > "$1""#;
        shell(create, Bytes::new()).await?;
        let mut contents = self.read(move |store| Contents::open(store, item)).await?;
        loop {
            let read = move |store: &S| Ok((contents.next(store), contents));
            let (block, rest) = self.read(read).await?;
            let Some(block) = block.context(InputSnafu { name })? else {
                return Ok(());
            };
            contents = rest;
            shell(r#"cat >> "$1""#, block).await?;
        }
    }
}

/// The unread contents of an input.
enum Contents {
    Block(Option<Bytes>),
    File(FileReader),
}

impl Contents {
    fn open(store: &impl Get, item: ItemRef) -> Result<Self, Error> {
        let link: Link = Item::load(store, item)?.data.into();
        if link.codec() == Codec::Raw.code() {
            let block = store.get_fact(&link.into()).map_err(crate::Error::from)?;
            let missing = crate::Error::Missing {
                field: "item data",
                link,
            };
            return Ok(Self::Block(Some(block.ok_or(missing)?.bytes().clone())));
        }
        let value =
            get_drisl(store, link.into(), DecodeProfile::Bdasl).map_err(crate::Error::from)?;
        let file = value.and_then(|value| ChunkedFile::from_value(value).ok());
        let file = file.context(UnsupportedSnafu {
            reason: "an input that is not a file",
        })?;
        Ok(Self::File(file.reader()))
    }

    fn next(&mut self, store: &impl Get) -> Result<Option<Bytes>, file::Error> {
        match self {
            Self::Block(block) => Ok(block.take()),
            Self::File(reader) => reader.next_block(store),
        }
    }
}

impl<S: Get + Send + Sync + 'static> SandboxProvider for Docker<S> {
    type Error = Error;

    async fn create(&self, id: SandboxId, until: Timestamp) -> Result<(), Error> {
        // The container gets its final name once it is ready. One that is
        // left from an interrupted attempt is not, so it is made again.
        let _creating = self.creating.lock().await;
        let ready = name(id);
        if state(&ready).await?.is_some() {
            return Ok(());
        }
        let load = move |store: &S| {
            let root = SandboxRoot::load(store, id)?;
            Ok(Workspace::load(store, root.environment)?)
        };
        let workspace = self.read(load).await?;
        let draft = format!("{ready}-draft");
        remove(&draft).await?;
        let prepared = async {
            self.prepare(&draft, id, until, &workspace).await?;
            docker(["rename", &draft, &ready]).await
        };
        if let Err(error) = prepared.await {
            // Report why it failed, whether or not this works. `destroy` and
            // the next `create` remove it too.
            let _ = remove(&draft).await;
            return Err(error);
        }
        Ok(())
    }

    async fn health(&self, id: SandboxId) -> Result<Health, Error> {
        Ok(match state(&name(id)).await?.as_deref() {
            None => Health::Missing,
            Some("running") => Health::Up,
            Some(_) => Health::Suspended,
        })
    }

    async fn destroy(&self, id: SandboxId) -> Result<(), Error> {
        let _creating = self.creating.lock().await;
        remove(&format!("{}-draft", name(id))).await?;
        remove(&name(id)).await
    }
}

impl<S: Get + Send + Sync + 'static> Exec for Docker<S> {
    type Child = DockerChild;
    async fn spawn(&self, id: SandboxId, command: Command) -> Result<DockerChild, Error> {
        exec(&name(id), &command)
    }
}

impl<S: Get + Send + Sync + 'static> Suspend for Docker<S> {
    fn continuity(&self) -> Continuity {
        Continuity::Files
    }
    async fn suspend(&self, id: SandboxId) -> Result<(), Error> {
        docker(["stop", "--time=5", &name(id)]).await.map(drop)
    }

    async fn resume(&self, id: SandboxId) -> Result<(), Error> {
        docker(["start", &name(id)]).await.map(drop)
    }
}

/// A process in a Docker sandbox.
///
/// `kill` finds the processes it started by a variable in their environment,
/// `COVALENCE_PROCESS`, so it also ends those that left the process group.
pub struct DockerChild {
    /// The `docker exec` command, which carries the pipes and the exit code.
    client: LocalChild,
    container: String,
    marker: String,
    ended: bool,
    /// The variables, until Docker has read them.
    _env: TempPath,
}

impl DockerChild {
    fn kill_args(&self) -> [&str; 7] {
        [
            "exec",
            &self.container,
            "sh",
            "-c",
            KILL,
            "sh",
            &self.marker,
        ]
    }
}

impl Child for DockerChild {
    type Stdin = <LocalChild as Child>::Stdin;
    type Stdout = <LocalChild as Child>::Stdout;
    type Stderr = <LocalChild as Child>::Stderr;

    fn pipes(&mut self) -> Option<Pipes<Self>> {
        let Pipes {
            stdin,
            stdout,
            stderr,
        } = self.client.pipes()?;
        Some(Pipes {
            stdin,
            stdout,
            stderr,
        })
    }

    async fn wait(&mut self) -> io::Result<Exit> {
        let exit = self.client.wait().await?;
        self.ended = true;
        Ok(exit)
    }

    async fn kill(&mut self) -> io::Result<()> {
        let give_up = Instant::now() + CONTROL.time;
        while !self.ended {
            // The process can be still starting, or already gone with its
            // container. The client's end settles both.
            let killed = docker(self.kill_args()).await;
            if timeout(Duration::from_millis(200), self.wait())
                .await
                .is_err()
            {
                killed.map_err(io::Error::other)?;
                if Instant::now() > give_up {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
        Ok(())
    }
}

impl Drop for DockerChild {
    fn drop(&mut self) {
        if !self.ended {
            // There is nowhere to report a failure, and Tokio reaps the
            // command if a runtime is still running.
            let mut kill = process::Command::new("docker");
            kill.args(self.kill_args());
            kill.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = kill.spawn();
            } else {
                let _ = kill.as_std_mut().spawn();
            }
        }
    }
}

/// Start a process in a container.
fn exec(container: &str, command: &Command) -> Result<DockerChild, Error> {
    let marker = format!("{PROCESS}={:032x}", covalence_lib_rand::random::<u128>());
    // Variables can be secret, so they go in a private file instead of the
    // arguments, which other users can read.
    let mut env = NamedTempFile::new()?;
    writeln!(env, "{marker}")?;
    for (key, value) in &command.env {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
        snafu::ensure!(
            !key.is_empty() && key.chars().all(plain) && !value.contains(['\n', '\r', '\0']),
            UnsupportedSnafu {
                reason: "a variable with an unusual name or a line break"
            }
        );
        writeln!(env, "{key}={value}")?;
    }
    let env = env.into_temp_path();
    let mut client = process::Command::new("docker");
    client
        .args(["exec", "--interactive", "--env-file"])
        .arg(&env);
    if let Some(cwd) = &command.cwd {
        client.args(["--workdir", cwd.as_str()]);
    }
    client
        .arg(container)
        .arg(command.argv.program())
        .args(command.argv.args());
    Ok(DockerChild {
        client: LocalChild::spawn_host(client)?,
        container: container.to_owned(),
        marker,
        ended: false,
        _env: env,
    })
}

fn name(id: SandboxId) -> String {
    format!("covalence-{id}")
}

/// Docker's word for the state of a container, or `None` if there is none.
async fn state(container: &str) -> Result<Option<String>, Error> {
    let filter = format!("name=^/{container}$");
    let state = docker(["ps", "-a", "--filter", &filter, "--format", "{{.State}}"]).await?;
    Ok(state.lines().next().map(str::to_owned))
}

async fn remove(container: &str) -> Result<(), Error> {
    if state(container).await?.is_some() {
        docker(["rm", "-f", "-v", container]).await?;
    }
    Ok(())
}

async fn docker<const N: usize>(args: [&str; N]) -> Result<String, Error> {
    docker_with(args, Bytes::new()).await
}

/// Run a `docker` command and return its output.
async fn docker_with<'a>(args: impl AsRef<[&'a str]>, input: Bytes) -> Result<String, Error> {
    let args = args.as_ref();
    let mut command = process::Command::new("docker");
    command.args(args);
    let output = run(LocalChild::spawn_host(command)?, &input, CONTROL).await?;
    let action = args[0];
    snafu::ensure!(
        output.exit == Exit::Code(0),
        DockerSnafu {
            action,
            stderr: text(&output.stderr)
        }
    );
    Ok(text(&output.stdout))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}
