use std::time::Duration;

use crate::{
    Connection, Endpoint, RecvStream, SendStream, Transport,
    wtransport::{
        endpoint::{ConnectOptions, endpoint_side},
        error::ConnectingError,
    },
};
use covalence_lib_error::snafu::Snafu;
use tokio::time::timeout;

/// Why [`connect`] could not select a connection.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The server refused the WebTransport session.
    #[snafu(display("the server refused the session"))]
    Refused,
    /// The WebTransport request is invalid.
    #[snafu(display("invalid WebTransport request: {source}"))]
    Request {
        /// What is wrong with it.
        source: ConnectingError,
    },
    /// WebTransport is unavailable, and there is no WebSocket to fall back to.
    #[snafu(display("WebTransport is unavailable: {reason}"))]
    Unavailable {
        /// What happened.
        reason: String,
    },
    /// There is neither a WebTransport request nor a WebSocket client.
    #[snafu(display("no transport to connect with"))]
    NoTransport,
}

/// The connection selected before any application data is sent.
pub enum Selected<W> {
    /// A reliable bidirectional stream. Keep the session alive during use.
    WebTransport {
        /// The session, also available for datagrams and additional streams.
        session: Connection,
        /// Write half.
        send: SendStream,
        /// Read half.
        receive: RecvStream,
    },
    /// The WebSocket client or dialer supplied by the caller.
    WebSocket(W),
}

impl<W> Selected<W> {
    /// Return the selected transport.
    pub fn transport(&self) -> Transport {
        match self {
            Self::WebTransport { .. } => Transport::WEB_TRANSPORT,
            Self::WebSocket(_) => Transport::WEB_SOCKET,
        }
    }
}

/// Prefer WebTransport, falling back only before a session is accepted.
///
/// Each of session establishment and opening the first stream gets up to
/// `patience`. An accepted session is never replaced by a second connection.
pub async fn connect<W>(
    webtransport: Option<(&Endpoint<endpoint_side::Client>, ConnectOptions)>,
    websocket: Option<W>,
    patience: Duration,
) -> Result<Selected<W>, Error> {
    let Some((endpoint, request)) = webtransport else {
        return websocket.map(Selected::WebSocket).ok_or(Error::NoTransport);
    };
    let unavailable = match timeout(patience, endpoint.connect(request)).await {
        Ok(Ok(session)) => {
            let stream = async {
                let opening = session.open_bi().await.map_err(|e| e.to_string())?;
                opening.await.map_err(|e| e.to_string())
            };
            let (send, receive) = timeout(patience, stream)
                .await
                .map_err(|e| Error::Unavailable {
                    reason: e.to_string(),
                })?
                .map_err(|reason| Error::Unavailable { reason })?;
            return Ok(Selected::WebTransport {
                session,
                send,
                receive,
            });
        }
        Ok(Err(ConnectingError::SessionRejected)) => return Err(Error::Refused),
        Ok(Err(
            source @ (ConnectingError::InvalidUrl(_)
            | ConnectingError::ReservedHeader(_)
            | ConnectingError::InvalidServerName(_)),
        )) => return Err(Error::Request { source }),
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };
    websocket
        .map(Selected::WebSocket)
        .ok_or(Error::Unavailable {
            reason: unavailable,
        })
}
