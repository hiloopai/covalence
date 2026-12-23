use std::{future::pending, io, num::NonZeroUsize, time::Duration};

use covalence_lib_error::{BoxError, snafu::Snafu};
use covalence_lib_process::{Child, Exit, Pipes};
use futures_util::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, Stream, StreamExt as _,
};
use tokio::{
    pin, select,
    time::{Instant, interval_at, timeout},
};

use crate::stream::{lines, write_line};

/// How much a relay holds, and how long it waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The longest message in bytes, in either direction. The default is
    /// 16 MiB.
    pub message: NonZeroUsize,
    /// How long a client can take to accept one message, and a process to exit
    /// after closing its output. A WebSocket client that answers nothing for
    /// twice as long is gone. The default is 30 seconds.
    pub idle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            message: const { NonZeroUsize::new(16 << 20).unwrap() },
            idle: Duration::from_secs(30),
        }
    }
}

/// Which side ended the relay in an orderly way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The client left. The process was killed if it was still running.
    Client,
    /// The process closed its output, and the client got all of it. A process
    /// that did not then exit in time was killed.
    Process(Exit),
}

/// Why a relay was cut off. The process has been killed.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The client's connection broke. A WebSocket client that disconnects
    /// without a closing handshake also ends this way.
    #[snafu(display("the client connection failed: {source}"))]
    Client {
        /// The transport's error.
        source: BoxError,
    },
    /// The client sent a message past [`Limits::message`], or not in text.
    #[snafu(display("the client sent a message that is too long or not text"))]
    Refused,
    /// The client stopped reading or answering for too long.
    #[snafu(display("the client stopped responding"))]
    Idle,
    /// The process wrote a message past [`Limits::message`].
    #[snafu(display("the process wrote a message that is too long"))]
    TooLong,
    /// The process could not be read, awaited or killed.
    #[snafu(display("the process failed: {source}"))]
    Process {
        /// The provider's error.
        source: io::Error,
    },
}

pub(crate) fn client(error: impl Into<BoxError>) -> Error {
    Error::Client {
        source: error.into(),
    }
}

pub(crate) fn process(source: io::Error) -> Error {
    Error::Process { source }
}

/// The client's receiving side.
pub(crate) trait Outgoing: Send {
    /// How often to call `ping`, if at all.
    const PING: bool;
    fn send(&mut self, message: String) -> impl Future<Output = Result<(), Error>> + Send;
    fn ping(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
    /// Deliver what was sent, and say there is no more.
    fn close(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Relay until one side ends, then make sure that the process has too.
///
/// `gone` ends when the client is known to have left. It matters while the
/// process reads nothing, because `incoming` is not read then either.
pub(crate) async fn relay(
    incoming: impl Stream<Item = Result<String, Error>> + Send,
    gone: impl Future<Output = Result<(), Error>> + Send,
    outgoing: impl Outgoing,
    mut child: impl Child,
    log: impl AsyncWrite + Send + Unpin,
    limits: Limits,
) -> Result<End, Error> {
    let Some(Pipes {
        stdin,
        stdout,
        stderr,
    }) = child.pipes()
    else {
        return Err(process(io::Error::other("the pipes are taken")));
    };
    let ended = {
        let talk = async {
            select! {
                // Leaving can also break a read or a write.
                biased;
                left = gone => left.map(|()| End::Client),
                left = forward(incoming, stdin) => left.map(|()| End::Client),
                done = deliver(stdout, outgoing, limits) => {
                    done?;
                    match timeout(limits.idle, child.wait()).await {
                        Ok(exit) => exit.map(End::Process).map_err(process),
                        Err(_) => Ok(End::Process(Exit::Killed)),
                    }
                }
            }
        };
        let log = async {
            drain(stderr, log).await;
            pending().await
        };
        select! {
            ended = talk => ended,
            never = log => never,
        }
    };
    // This does nothing if the process has ended.
    child.kill().await.map_err(process)?;
    ended
}

/// Pass the client's messages to the process until the client leaves.
async fn forward(
    incoming: impl Stream<Item = Result<String, Error>>,
    stdin: impl AsyncWrite + Unpin,
) -> Result<(), Error> {
    pin!(incoming);
    let mut stdin = Some(stdin);
    while let Some(message) = incoming.next().await {
        let message = message?;
        // A process can close its input and still have more to say.
        if let Some(open) = &mut stdin
            && write_line(open, message).await.is_err()
        {
            stdin = None;
        }
    }
    Ok(())
}

/// Pass the process's messages to the client until it closes its output.
async fn deliver<O: Outgoing>(
    stdout: impl AsyncRead + Unpin,
    mut outgoing: O,
    limits: Limits,
) -> Result<(), Error> {
    let messages = lines(stdout, limits, |error| match error {
        None => Error::TooLong,
        Some(error) => process(error),
    });
    pin!(messages);
    let mut ping = interval_at(Instant::now() + limits.idle, limits.idle);
    loop {
        let sent = select! {
            message = messages.next() => match message {
                Some(message) => timeout(limits.idle, outgoing.send(message?)).await,
                None => break,
            },
            _ = ping.tick(), if O::PING => {
                timeout(limits.idle, outgoing.ping()).await
            }
        };
        sent.map_err(|_| Error::Idle)??;
    }
    let closed = timeout(limits.idle, outgoing.close()).await;
    closed.map_err(|_| Error::Idle)?
}

/// Copy diagnostics to the log, and keep reading them if the log fails.
async fn drain(mut stderr: impl AsyncRead + Unpin, mut log: impl AsyncWrite + Unpin) {
    let mut chunk = vec![0; 8192];
    let mut logging = true;
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        if logging {
            let written = log.write_all(&chunk[..read]).await;
            logging = written.is_ok() && log.flush().await.is_ok();
        }
    }
}
