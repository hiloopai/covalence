use std::future::pending;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use covalence_lib_process::Child;
use covalence_lib_webtransport::websocket as ws;
use futures_util::{AsyncWrite, SinkExt as _, Stream, StreamExt as _, stream};

use crate::{
    End, Error, Limits,
    relay::{Outgoing, client, relay},
};

/// Make an upgrade refuse messages past the limit before they are in memory.
pub fn limit<F>(upgrade: WebSocketUpgrade<F>, limits: Limits) -> WebSocketUpgrade<F> {
    ws::limit(upgrade, limits.message)
}

/// Relay a process over a WebSocket, with one message per text message.
///
/// The client leaves by closing the connection. The relay pings a quiet client
/// to learn whether it is still there. Diagnostics of the process go to `log`.
/// If the future is dropped, the process is killed.
pub async fn websocket(
    socket: WebSocket,
    child: impl Child,
    log: impl AsyncWrite + Send + Unpin,
    limits: Limits,
) -> Result<End, Error> {
    let (send, receive) = socket.split();
    let incoming = incoming(receive, limits);
    // Pings fail once the client is gone.
    relay(incoming, pending(), Socket(send), child, log, limits).await
}

fn incoming(
    receive: stream::SplitStream<WebSocket>,
    limits: Limits,
) -> impl Stream<Item = Result<String, Error>> + Send {
    ws::messages(receive, limits.message, limits.idle * 2).map(|frame| {
        frame.map_err(|e| match e.kind() {
            std::io::ErrorKind::TimedOut => Error::Idle,
            std::io::ErrorKind::InvalidData => Error::Refused,
            _ => client(e),
        })
    })
}

struct Socket(stream::SplitSink<WebSocket, Message>);

impl Outgoing for Socket {
    const PING: bool = true;

    async fn send(&mut self, message: String) -> Result<(), Error> {
        let message = Message::Text(message.into());
        self.0.send(message).await.map_err(client)
    }

    async fn ping(&mut self) -> Result<(), Error> {
        let ping = Message::Ping(Default::default());
        self.0.send(ping).await.map_err(client)
    }

    async fn close(&mut self) -> Result<(), Error> {
        self.0.close().await.map_err(client)
    }
}
