use std::{io, time::Duration};

use crate::{Child, Exit, Pipes};
use futures_util::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::{Instant, timeout, timeout_at};

/// How long output is read after a process ends, in case another process
/// still holds its pipes.
const DRAIN: Duration = Duration::from_secs(1);

/// What a command run with [`run`] may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// How long the process can run before it is killed.
    pub time: Duration,
    /// How many bytes to keep of its output, and of its diagnostics.
    pub output: usize,
}

/// What a command run with [`run`] produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// How it ended.
    pub exit: Exit,
    /// The start of its output.
    pub stdout: Vec<u8>,
    /// The start of its diagnostics.
    pub stderr: Vec<u8>,
    /// Whether there was more of either than the limit.
    pub truncated: bool,
}

/// Give a process its input, and collect its output until it ends.
///
/// Output past the limit is read and dropped, so the process is not blocked.
/// A process that stops reading its input early is not an error.
///
/// Fails with [`io::ErrorKind::TimedOut`] if the time runs out, once the
/// process has been killed.
pub async fn run(mut child: impl Child, input: &[u8], limits: Limits) -> io::Result<Output> {
    let deadline = Instant::now() + limits.time;
    let Some(Pipes {
        mut stdin,
        stdout,
        stderr,
    }) = child.pipes()
    else {
        return Err(io::Error::other("the pipes of the process are taken"));
    };
    let (mut out, mut err) = (Kept::default(), Kept::default());
    let exit = {
        let feed = async move {
            // It can exit, or close its input, without reading everything.
            if stdin.write_all(input).await.is_ok() {
                let _ = stdin.close().await;
            }
        };
        let read = async {
            tokio::try_join!(
                out.read(stdout, limits.output),
                err.read(stderr, limits.output),
            )
        };
        tokio::pin!(feed, read);
        let (mut fed, mut done) = (false, false);
        let exit = timeout_at(deadline, async {
            loop {
                tokio::select! {
                    exit = child.wait() => return exit,
                    () = &mut feed, if !fed => fed = true,
                    result = &mut read, if !done => {
                        result?;
                        done = true;
                    }
                }
            }
        })
        .await;
        if !done
            && matches!(exit, Ok(Ok(_)))
            && let Ok(result) = timeout(DRAIN, read).await
        {
            result?;
        }
        exit
    };
    let Ok(exit) = exit else {
        child.kill().await?;
        return Err(io::ErrorKind::TimedOut.into());
    };
    Ok(Output {
        exit: exit?,
        truncated: out.truncated || err.truncated,
        stdout: out.bytes,
        stderr: err.bytes,
    })
}

#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Kept {
    async fn read(&mut self, mut from: impl AsyncRead + Unpin, limit: usize) -> io::Result<()> {
        let mut chunk = vec![0; 8192];
        loop {
            let read = match from.read(&mut chunk).await? {
                0 => return Ok(()),
                read => &chunk[..read],
            };
            let keep = read.len().min(limit - self.bytes.len());
            self.bytes.extend_from_slice(&read[..keep]);
            self.truncated |= keep < read.len();
        }
    }
}
