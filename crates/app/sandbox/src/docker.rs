use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    io::{self, Write as _},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use covalence_cas_client::{ChunkedFile, file::FileReader, get_drisl};
use covalence_cas_trait::{Get, GetExt as _};
use covalence_lib_cid::Codec;
use covalence_lib_dasl::DecodeProfile;
use covalence_lib_data::Bytes;
use covalence_lib_process::{Limits, local::LocalChild, run};
use tempfile::{NamedTempFile, TempPath};
use tokio::{
    process,
    sync::Mutex,
    task,
    time::{Instant, timeout, timeout_at},
};

use crate::{
    Item, ItemRef, Link, Record, Timestamp,
    capabilities::{Continuity, Exec},
    launch::{LaunchOption, Name, SandboxSpec},
    provider::{Error, Health, ProviderCapabilities, SandboxProvider, Status},
    sandbox::{Child, Command, Exit, Pipes, Startup},
};

/// The label that holds a sandbox's name.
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

/// The main process, held until the file `$1` exists and ended at `$2` in Unix
/// seconds, unless that is empty. The kernel spares the init process, which then
/// stops the container. Without the `KILL` capability, a main process that
/// changed user survives. The init process cannot signal it either, and gives up
/// when asked to, which also stops the container.
const MAIN: &str = r#"while [ ! -e "$1" ]; do sleep 0.1 || sleep 1; done
if [ "$2" ]; then
    (
        left=$(($2 - $(date +%s)))
        [ "$left" -le 0 ] || sleep "$left"
        kill -9 -1
        kill 1
    ) >/dev/null 2>&1 &
fi
shift 2
exec "$@""#;
/// The file that lets the main process start.
const GATE: &str = "/tmp/.covalence-ready";

/// The Linux capabilities that Docker gives a container by default.
const CAPABILITIES: [&str; 14] = [
    "AUDIT_WRITE",
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "MKNOD",
    "NET_BIND_SERVICE",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_CHROOT",
];

/// Runs each sandbox as a Docker container.
///
/// The front page lists what a container can do and what its image needs. Use
/// one `Docker` per Docker daemon: it does not guard against another one
/// launching the same sandbox at the same time.
#[derive(Default)]
pub struct Docker {
    inputs: Option<(Arc<dyn Get + Send + Sync>, Duration)>,
    network: Option<String>,
    volumes: BTreeMap<String, String>,
    secrets: BTreeMap<String, String>,
    cap_add: BTreeSet<String>,
    launching: Mutex<()>,
}

impl Docker {
    /// Launch isolated containers from local images. Nothing is pulled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow startup plans, whose inputs come from `store`. A setup command
    /// can run for at most `setup`.
    pub fn with_store(mut self, store: impl Get + Send + Sync + 'static, setup: Duration) -> Self {
        self.inputs = Some((Arc::new(store), setup));
        self
    }

    /// Allow internet access and exposed ports through this Docker network,
    /// such as `bridge`.
    ///
    /// The network can also reach this host and its neighbours, so set up one
    /// that suits the code you run. The networks `host` and `none` are errors.
    pub fn with_network(mut self, name: &str) -> Result<Self, Error> {
        docker_name(name)?;
        if ["host", "none"].contains(&name) {
            return Err(Error::Config {
                reason: "expected a network that isolates and connects containers",
            });
        }
        self.network = Some(name.to_owned());
        Ok(self)
    }

    /// Allow an alias to mount a named Docker volume. Grant only volumes the
    /// caller may write. Named volumes survive container destruction.
    pub fn grant_volume(mut self, alias: &str, name: &str) -> Result<Self, Error> {
        docker_name(name)?;
        self.volumes.insert(alias.to_owned(), name.to_owned());
        Ok(self)
    }

    /// Allow a spec to set a variable to this value by naming the secret.
    pub fn grant_secret(mut self, name: &str, value: &str) -> Self {
        self.secrets.insert(name.to_owned(), value.to_owned());
        self
    }

    /// Give root in every container this Linux capability, such as `SETUID`.
    /// Without any, a container has none.
    ///
    /// An entrypoint that starts as root and changes user needs `SETUID` and
    /// `SETGID`. Such a process:
    ///
    /// - gets no `SIGTERM` when the sandbox is suspended, unless you also add
    ///   `KILL`.
    /// - outlives [`Child::kill`] if it was started with [`Exec`]. It ends with
    ///   the sandbox.
    ///
    /// Only the capabilities that Docker gives a container by default can be
    /// added, by their names in capitals without `CAP_`. Others, such as
    /// `SYS_ADMIN` or `ALL`, are errors.
    pub fn cap_add(mut self, capability: &str) -> Result<Self, Error> {
        if !CAPABILITIES.contains(&capability) {
            return Err(Error::Config {
                reason: "expected a Linux capability that Docker gives by default, such as SETUID",
            });
        }
        self.cap_add.insert(capability.to_owned());
        Ok(self)
    }

    /// Remove the sandboxes that expired before `now`, whoever launched them,
    /// and return their names.
    pub async fn remove_expired(&self, now: Timestamp) -> Result<Vec<Name>, Error> {
        let mut removed = Vec::new();
        for container in list(&format!("label={UNTIL}")).await? {
            if container.until.is_some_and(|until| until < now.timestamp()) {
                docker(["rm", "-f", "-v", &container.id]).await?;
                removed.push(container.sandbox);
            }
        }
        Ok(removed)
    }

    async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn Get) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let Some((store, _)) = &self.inputs else {
            return Err(Error::refused("no store was granted"));
        };
        let store = store.clone();
        let read = task::spawn_blocking(move || read(&*store)).await;
        read.map_err(Error::unavailable)?
    }

    /// The arguments that create the container of a sandbox.
    fn create_args(
        &self,
        container: &str,
        name: &Name,
        spec: &SandboxSpec,
    ) -> Result<Vec<String>, Error> {
        let policy = &spec.policy;
        let mut args = vec!["create".to_owned()];
        for mount in &policy.requirements.mounts {
            let source = self.volumes.get(&mount.volume);
            let source = source.ok_or_else(|| Error::refused("a volume was not granted"))?;
            if mount.target.as_str().contains([',', '"']) {
                return Err(Error::refused("invalid Docker mount target"));
            }
            let mode = if mount.read_only { ",readonly" } else { "" };
            args.push(format!(
                "--mount=type=volume,src={source},dst={},volume-nocopy{mode}",
                mount.target
            ));
        }
        for (key, value) in &spec.labels {
            if key.starts_with("covalence.") {
                return Err(Error::refused("a label is reserved"));
            }
            args.push(format!("--label={key}={value}"));
        }
        let network = if policy.requirements.internet {
            self.network.as_deref().unwrap_or("none")
        } else {
            "none"
        };
        if network == "none" && !spec.ports.is_empty() {
            return Err(Error::refused("exposed ports need internet access"));
        }
        for port in &spec.ports {
            args.push(format!("--publish=127.0.0.1::{port}"));
        }
        if let Some(cwd) = spec.cwd() {
            args.push(format!("--workdir={cwd}"));
        }
        let now = Timestamp::from(SystemTime::now()).timestamp();
        let until = spec
            .lifetime_seconds
            .map(|lifetime| now.saturating_add(lifetime.get().into()).to_string());
        if let Some(until) = &until {
            args.push(format!("--label={UNTIL}={until}"));
        }
        for capability in &self.cap_add {
            args.push(format!("--cap-add={capability}"));
        }
        let cpu = policy.cpu_millis.get();
        args.extend([
            "--pull=never".into(),
            "--init".into(),
            format!("--network={network}"),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--pids-limit=4096".into(),
            format!("--cpus={}.{:03}", cpu / 1000, cpu % 1000),
            format!("--memory={}m", policy.memory_mib),
            format!("--memory-swap={}m", policy.memory_mib),
            format!("--label={SANDBOX}={name}"),
            format!("--name={container}"),
            "--entrypoint=sh".into(),
            spec.image.clone(),
            "-c".into(),
            MAIN.into(),
            "sh".into(),
            GATE.into(),
            until.unwrap_or_default(),
            spec.command.argv.program().to_owned(),
        ]);
        args.extend_from_slice(spec.command.argv.args());
        Ok(args)
    }

    /// Start a container whose main process waits.
    async fn start(&self, container: &str, name: &Name, spec: &SandboxSpec) -> Result<(), Error> {
        let mut args = self.create_args(container, name, spec)?;
        let mut env = spec.command.env.clone();
        env.extend(spec.secret_env.clone());
        for (key, secret) in &spec.secrets {
            let value = self.secrets.get(secret);
            let value = value.ok_or_else(|| Error::refused("a secret was not granted"))?;
            env.insert(key.clone(), value.clone());
        }
        let env = env_file(&env)?;
        args.insert(1, format!("--env-file={}", env.display()));
        let created = docker_with(args, Bytes::new()).await;
        created.map_err(|error| match error {
            Error::Unavailable { source } if source.to_string().contains("No such image") => {
                Error::refused("the image is not on this host")
            }
            error => error,
        })?;
        docker(["start", container]).await.map(drop)
    }

    /// Do everything that comes before the main process.
    async fn prepare(&self, container: &str, spec: &SandboxSpec) -> Result<(), Error> {
        let Some(Startup { setup, inputs, .. }) = &spec.startup else {
            return Ok(());
        };
        for (name, item) in inputs.iter() {
            self.stage(container, name.as_str(), item).await?;
        }
        if let (Some(argv), Some((_, time))) = (setup, &self.inputs) {
            let child = exec(container, &Command::new(argv.clone()))?;
            let limits = Limits {
                time: *time,
                output: 1 << 16,
            };
            let output = run(child, b"", limits).await;
            let output = output.map_err(|error| match error.kind() {
                io::ErrorKind::TimedOut => Error::refused("the setup command ran out of time"),
                _ => Error::unavailable(error),
            })?;
            if output.exit != Exit::Code(0) {
                let stderr = text(&output.stderr);
                return Err(Error::refused(format!(
                    "the setup command ended with {:?}: {stderr}",
                    output.exit
                )));
            }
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
            let read = move |store: &dyn Get| Ok((contents.next(store)?, contents));
            let (block, rest) = self.read(read).await?;
            let Some(block) = block else {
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
    fn open(store: &dyn Get, item: ItemRef) -> Result<Self, Error> {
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
        let file = file.ok_or_else(|| Error::refused("an input is not a file"))?;
        Ok(Self::File(file.reader()))
    }

    fn next(&mut self, store: &dyn Get) -> Result<Option<Bytes>, Error> {
        match self {
            Self::Block(block) => Ok(block.take()),
            Self::File(reader) => reader.next_block(store).map_err(Error::unavailable),
        }
    }
}

#[async_trait]
impl SandboxProvider for Docker {
    fn capabilities(&self) -> ProviderCapabilities {
        use LaunchOption::*;
        let mut options = BTreeSet::from([
            Cwd,
            DenyEgress,
            Labels,
            LifetimeSeconds,
            SecretEnv,
            StartupSeconds,
            Unbounded,
        ]);
        if !self.volumes.is_empty() {
            options.insert(Mounts);
        }
        if !self.secrets.is_empty() {
            options.insert(Secrets);
        }
        if self.inputs.is_some() {
            options.insert(Startup);
        }
        if self.network.is_some() {
            options.extend([Internet, Ports]);
        }
        ProviderCapabilities::new(options).with_suspend(Continuity::Files)
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        spec.check(&self.capabilities())?;
        // The container gets its final name once it is ready. One that is
        // left from an interrupted attempt is not, so it is made again.
        let _launching = self.launching.lock().await;
        let ready = Phase::Ready.container(name);
        match find(name).await? {
            None => {}
            Some(found) if found.phase == Phase::Draft => remove(&found.id).await?,
            Some(found) => {
                // An interrupted launch may have left the main process waiting.
                if found.health() == Health::Up {
                    docker(["exec", &ready, "touch", GATE]).await?;
                }
                return found.status().await;
            }
        }
        let draft = Phase::Draft.container(name);
        let prepared = async {
            let limit = spec.startup_seconds.map(|limit| limit.get().into());
            let deadline = limit.map(|limit| Instant::now() + Duration::from_secs(limit));
            self.start(&draft, name, spec).await?;
            let prepare = self.prepare(&draft, spec);
            if let Some(deadline) = deadline {
                let prepared = timeout_at(deadline, prepare).await.ok();
                prepared
                    .filter(|_| Instant::now() < deadline)
                    .ok_or_else(|| Error::refused("the sandbox took too long to start"))??;
            } else {
                prepare.await?;
            }
            docker(["rename", &draft, &ready]).await
        };
        if let Err(error) = prepared.await {
            // Report why it failed, whether or not this works. `stop` and the
            // next `launch` remove it too.
            let _ = remove(&draft).await;
            return Err(error);
        }
        docker(["exec", &ready, "touch", GATE]).await?;
        self.status(name).await
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        match find(name).await? {
            Some(found) => found.status().await,
            None => Ok(Health::Missing.into()),
        }
    }

    async fn stop(&self, name: &Name) -> Result<(), Error> {
        let _launching = self.launching.lock().await;
        match find(name).await? {
            Some(found) => remove(&found.id).await,
            None => Ok(()),
        }
    }

    async fn suspend(&self, name: &Name) -> Result<Status, Error> {
        let _launching = self.launching.lock().await;
        let suspended = Phase::Suspended.container(name);
        match find(name).await?.map(|found| found.health()) {
            // The new name tells a suspended container from one that ended.
            Some(Health::Up) => {
                docker(["rename", &Phase::Ready.container(name), &suspended]).await?;
            }
            // An interrupted call left it running.
            Some(Health::Suspending) => {}
            _ => return self.status(name).await,
        }
        docker(["stop", "--time=5", &suspended]).await?;
        self.status(name).await
    }

    async fn resume(&self, name: &Name) -> Result<Status, Error> {
        let _launching = self.launching.lock().await;
        if let Some(found) = find(name).await?
            && found.phase == Phase::Suspended
        {
            docker(["start", &found.id]).await?;
            docker(["rename", &found.id, &Phase::Ready.container(name)]).await?;
        }
        self.status(name).await
    }
}

impl Exec for Docker {
    type Child = DockerChild;
    async fn spawn(&self, name: &Name, command: Command) -> Result<DockerChild, Error> {
        exec(&Phase::Ready.container(name), &command)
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

/// Write variables where only this user can read them.
///
/// They can be secret, and other users can read the arguments of a process.
fn env_file(env: &BTreeMap<String, String>) -> Result<TempPath, Error> {
    let mut file = NamedTempFile::new().map_err(Error::unavailable)?;
    for (key, value) in env {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if key.is_empty() || !key.chars().all(plain) || value.contains(['\n', '\r', '\0']) {
            return Err(Error::refused(
                "a variable has an unusual name or a line break",
            ));
        }
        writeln!(file, "{key}={value}").map_err(Error::unavailable)?;
    }
    Ok(file.into_temp_path())
}

/// Start a process in a container.
fn exec(container: &str, command: &Command) -> Result<DockerChild, Error> {
    let id = format!("{:032x}", covalence_lib_rand::random::<u128>());
    let mut env = command.env.clone();
    env.insert(PROCESS.into(), id.clone());
    let env = env_file(&env)?;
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
        client: LocalChild::spawn_host(client).map_err(Error::unavailable)?,
        container: container.to_owned(),
        marker: format!("{PROCESS}={id}"),
        ended: false,
        _env: env,
    })
}

fn docker_name(name: &str) -> Result<(), Error> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    if name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.bytes().all(plain) {
        Ok(())
    } else {
        Err(Error::Config {
            reason: "expected the name of a Docker volume or network",
        })
    }
}

/// How far a container has come, kept in its name. A sandbox's name has no
/// dot, so the names of two sandboxes never meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Being prepared.
    Draft,
    /// Prepared once.
    Ready,
    /// Asleep, or on its way there or back.
    Suspended,
}

impl Phase {
    const ALL: [Self; 3] = [Self::Draft, Self::Ready, Self::Suspended];

    fn container(self, name: &Name) -> String {
        match self {
            Self::Draft => format!("covalence.draft-{name}"),
            Self::Ready => format!("covalence-{name}"),
            Self::Suspended => format!("covalence.suspended-{name}"),
        }
    }
}

/// A sandbox's container, as Docker lists it.
struct Container {
    id: String,
    sandbox: Name,
    phase: Phase,
    state: String,
    until: Option<i64>,
}

impl Container {
    fn health(&self) -> Health {
        match (self.phase, self.state.as_str()) {
            (Phase::Draft, _) | (Phase::Ready, "created" | "restarting") => Health::Starting,
            (Phase::Ready, "running") => Health::Up,
            (Phase::Ready, "paused") => Health::Suspended,
            (Phase::Ready, _) => Health::Ended,
            (Phase::Suspended, "running") => Health::Suspending,
            (Phase::Suspended, _) => Health::Suspended,
        }
    }

    async fn status(&self) -> Result<Status, Error> {
        let mut status = Status::from(self.health());
        if status.health == Health::Up {
            // One line for each port, as in `8080/tcp -> 127.0.0.1:49153`.
            for line in docker(["port", &self.id]).await?.lines() {
                if let Some((port, address)) = line.split_once("/tcp -> ")
                    && let Ok(port) = port.parse()
                {
                    status.endpoints.insert(port, format!("tcp://{address}"));
                }
            }
        }
        Ok(status)
    }
}

async fn find(name: &Name) -> Result<Option<Container>, Error> {
    let found = list(&format!("label={SANDBOX}={name}")).await?;
    Ok(found.into_iter().next())
}

/// The containers of sandboxes that match a filter.
async fn list(filter: &str) -> Result<Vec<Container>, Error> {
    let format = format!(
        r#"{{{{.ID}}}} {{{{.Names}}}} {{{{.State}}}} {{{{.Label "{SANDBOX}"}}}} {{{{.Label "{UNTIL}"}}}}"#
    );
    let args = [
        "ps",
        "-a",
        "--no-trunc",
        "--filter",
        filter,
        "--format",
        &format,
    ];
    let listed = docker(args).await?;
    let container = |line: &str| {
        let mut fields = line.split(' ');
        let (id, name, state) = (fields.next()?, fields.next()?, fields.next()?);
        let sandbox: Name = fields.next()?.parse().ok()?;
        let phase = Phase::ALL
            .into_iter()
            .find(|phase| phase.container(&sandbox) == name)?;
        Some(Container {
            id: id.to_owned(),
            sandbox,
            phase,
            state: state.to_owned(),
            // Empty, or trimmed from the last line, without a lifetime.
            until: fields.next().and_then(|until| until.parse().ok()),
        })
    };
    Ok(listed.lines().filter_map(container).collect())
}

/// Remove a container and its unnamed volumes. Absence is success.
async fn remove(container: &str) -> Result<(), Error> {
    docker(["rm", "-f", "-v", container]).await.map(drop)
}

async fn docker<const N: usize>(args: [&str; N]) -> Result<String, Error> {
    docker_with(args, Bytes::new()).await
}

/// Run a `docker` command and return its output.
async fn docker_with(
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    input: Bytes,
) -> Result<String, Error> {
    let mut command = process::Command::new("docker");
    command.args(args);
    let child = LocalChild::spawn_host(command).map_err(Error::unavailable)?;
    let output = run(child, &input, CONTROL).await;
    let output = output.map_err(Error::unavailable)?;
    if output.exit != Exit::Code(0) {
        return Err(Error::unavailable(text(&output.stderr)));
    }
    Ok(text(&output.stdout))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::{
        capabilities::Requirements,
        sandbox::{Argv, Policy},
    };

    #[test]
    fn a_container_has_only_the_capabilities_that_were_added() {
        let policy = Policy {
            requirements: Requirements::default(),
            cpu_millis: 500.try_into().unwrap(),
            memory_mib: 64.try_into().unwrap(),
            https_hosts: Default::default(),
        };
        let command = Command::new(Argv::new(["true"]).unwrap());
        let spec = SandboxSpec::new("image", command, policy, NonZeroU32::new(60));
        let capabilities = |docker: Docker| {
            let args = docker.create_args("container", &"run-1".parse().unwrap(), &spec);
            let mut args = args.unwrap();
            args.retain(|arg| arg.starts_with("--cap-") || arg.starts_with("--security-opt"));
            args.sort();
            args
        };
        let least = ["--cap-drop=ALL", "--security-opt=no-new-privileges"];
        assert_eq!(capabilities(Docker::new()), least);

        let docker = ["SETUID", "SETGID", "SETUID"]
            .into_iter()
            .try_fold(Docker::new(), Docker::cap_add);
        let added = ["--cap-add=SETGID", "--cap-add=SETUID"];
        assert_eq!(capabilities(docker.unwrap()), [added, least].concat());
    }
}
