use std::{
    future::{pending, ready},
    io,
};

use covalence_lib_error::BoxError;
use covalence_lib_process::Child;
use covalence_lib_webtransport::framing::{self, LinesCodecError};
pub(crate) use framing::write_line;
use futures_util::{
    AsyncRead, AsyncWrite, AsyncWriteExt as _, Sink, SinkExt as _, Stream, StreamExt as _,
};

use crate::{
    End, Error, Limits,
    relay::{Outgoing, client, relay},
};

/// Relay a process over a reader and a writer, with one message per line.
///
/// The client leaves by closing its side of `reader`. While the process takes
/// no input, that goes unnoticed until the process writes something.
/// Diagnostics of the process go to `log`. If the future is dropped, the
/// process is killed.
pub async fn stream(
    reader: impl AsyncRead + Send + Unpin,
    writer: impl AsyncWrite + Send + Unpin,
    child: impl Child,
    log: impl AsyncWrite + Send + Unpin,
    limits: Limits,
) -> Result<End, Error> {
    let incoming = incoming(reader, limits);
    relay(incoming, pending(), Lines(writer), child, log, limits).await
}

/// Relay a process over any channel that carries whole messages, such as a
/// WebRTC data channel or a transport from another crate.
///
/// The client leaves when `incoming` ends, so the channel must notice a lost
/// client itself. Messages that contain a line break, or are longer than the
/// limit, are refused. Diagnostics of the process go to `log`. If the future
/// is dropped, the process is killed.
pub async fn messages<E: Into<BoxError>>(
    incoming: impl Stream<Item = Result<String, E>> + Send,
    outgoing: impl Sink<String, Error: Into<BoxError>> + Send + Unpin,
    child: impl Child,
    log: impl AsyncWrite + Send + Unpin,
    limits: Limits,
) -> Result<End, Error> {
    let incoming = incoming.filter_map(move |message| {
        ready(match message {
            Ok(text) if text.len() > limits.message.get() || text.contains(['\r', '\n']) => {
                Some(Err(Error::Refused))
            }
            Ok(text) if text.trim_ascii().is_empty() => None,
            Ok(text) => Some(Ok(text)),
            Err(error) => Some(Err(client(error))),
        })
    });
    relay(incoming, pending(), Messages(outgoing), child, log, limits).await
}

/// A client's messages, one per line.
pub(crate) fn incoming(
    reader: impl AsyncRead + Send + Unpin,
    limits: Limits,
) -> impl Stream<Item = Result<String, Error>> + Send {
    lines(reader, limits, |error| error.map_or(Error::Refused, client))
}

/// Split into nonblank lines. `error` turns a failed read, or `None` for a
/// line that is too long, into an error.
pub(crate) fn lines<R: AsyncRead>(
    reader: R,
    limits: Limits,
    error: impl Fn(Option<io::Error>) -> Error,
) -> impl Stream<Item = Result<String, Error>> {
    framing::lines(reader, limits.message).map(move |line| {
        line.map_err(|e| match e {
            LinesCodecError::MaxLineLengthExceeded => error(None),
            LinesCodecError::Io(source) => error(Some(source)),
        })
    })
}

struct Lines<W>(W);

impl<W: AsyncWrite + Send + Unpin> Outgoing for Lines<W> {
    const PING: bool = false;

    async fn send(&mut self, message: String) -> Result<(), Error> {
        write_line(&mut self.0, message).await.map_err(client)
    }

    async fn ping(&mut self) -> Result<(), Error> {
        Ok(())
    }

    async fn close(&mut self) -> Result<(), Error> {
        self.0.close().await.map_err(client)
    }
}

struct Messages<S>(S);

impl<S: Sink<String, Error: Into<BoxError>> + Send + Unpin> Outgoing for Messages<S> {
    const PING: bool = false;

    async fn send(&mut self, message: String) -> Result<(), Error> {
        self.0.send(message).await.map_err(client)
    }

    async fn ping(&mut self) -> Result<(), Error> {
        Ok(())
    }

    async fn close(&mut self) -> Result<(), Error> {
        self.0.close().await.map_err(client)
    }
}
