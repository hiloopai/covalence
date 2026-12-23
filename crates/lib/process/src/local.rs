//! Ordinary processes on this machine, without isolation.

use std::{env, io, process::Stdio};

use crate::{Child, Command, Exit, Pipes};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// Start a process in its own process group, with only the environment that
/// the command sets.
///
/// The program can be a path, or a name to look up in the command's `PATH`,
/// or else in this process's own. Without a working directory it uses this
/// process's. A relative path starts from the working directory.
///
/// # Panics
///
/// Panics outside a Tokio runtime.
pub fn spawn(command: &Command) -> io::Result<LocalChild> {
    let cwd = match &command.cwd {
        Some(cwd) => cwd.as_str().into(),
        None => env::current_dir()?,
    };
    // The standard library would search an unspecified `PATH`, because the
    // environment is cleared.
    let path = command.env.get("PATH").map(Into::into);
    let path = path.or_else(|| env::var_os("PATH"));
    let program = which::which_in(command.argv.program(), path, &cwd)
        .map_err(|error| io::Error::new(io::ErrorKind::NotFound, error))?;
    let mut process = process::Command::new(program);
    process
        .current_dir(cwd)
        .args(command.argv.args())
        .env_clear()
        .envs(&command.env);
    LocalChild::spawn_host(process)
}

/// A process on this machine, the leader of its own process group.
pub struct LocalChild {
    child: process::Child,
    pipes: Option<Pipes<Self>>,
}

impl LocalChild {
    /// Supervise an operator-configured host command in a new process group.
    ///
    /// Keeps the caller’s environment settings on the Tokio command. Use
    /// [`spawn`] with explicit grants when launching a guest program.
    pub fn spawn_host(mut process: process::Command) -> io::Result<Self> {
        let mut child = process
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pipes = match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
            (Some(stdin), Some(stdout), Some(stderr)) => Some(Pipes {
                stdin: stdin.compat_write(),
                stdout: stdout.compat(),
                stderr: stderr.compat(),
            }),
            _ => None,
        };
        Ok(Self { child, pipes })
    }

    fn signal(&self) -> io::Result<()> {
        // The ID is gone once the process is reaped, so it cannot have passed
        // to another group.
        let Some(id) = self.child.id() else {
            return Ok(());
        };
        let group = i32::try_from(id).ok().and_then(Pid::from_raw);
        let group = group.ok_or_else(|| io::Error::other("invalid process ID"))?;
        match kill_process_group(group, Signal::KILL) {
            Err(error) if error != rustix::io::Errno::SRCH => Err(error.into()),
            _ => Ok(()),
        }
    }
}

impl Child for LocalChild {
    type Stdin = Compat<process::ChildStdin>;
    type Stdout = Compat<process::ChildStdout>;
    type Stderr = Compat<process::ChildStderr>;

    fn pipes(&mut self) -> Option<Pipes<Self>> {
        self.pipes.take()
    }

    async fn wait(&mut self) -> io::Result<Exit> {
        let status = self.child.wait().await?;
        Ok(status.code().map_or(Exit::Killed, Exit::Code))
    }

    async fn kill(&mut self) -> io::Result<()> {
        self.signal()?;
        self.child.wait().await.map(drop)
    }
}

impl Drop for LocalChild {
    fn drop(&mut self) {
        // There is nowhere to report a failure. Tokio reaps the process.
        let _ = self.signal();
    }
}
