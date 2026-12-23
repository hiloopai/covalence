//! WebSocket framing for text protocols carried on a single line.

use std::{io, num::NonZeroUsize, time::Duration};

pub use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use futures_util::{Stream, StreamExt, stream};
use tokio::time::timeout;

/// Bound both frames and reassembled messages before upgrading.
pub fn limit<F>(upgrade: WebSocketUpgrade<F>, bytes: NonZeroUsize) -> WebSocketUpgrade<F> {
    upgrade
        .max_message_size(bytes.get())
        .max_frame_size(bytes.get())
}

/// Read one nonblank line per text message.
///
/// Reject binary and multiline messages. Control frames count as activity.
pub fn messages(
    receive: stream::SplitStream<WebSocket>,
    bytes: NonZeroUsize,
    idle: Duration,
) -> impl Stream<Item = io::Result<String>> + Send {
    stream::unfold(receive, move |mut receive| async move {
        loop {
            let frame = match timeout(idle, receive.next()).await {
                Err(_) => Err(io::ErrorKind::TimedOut.into()),
                Ok(None | Some(Ok(Message::Close(_)))) => return None,
                Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
                Ok(Some(Ok(Message::Text(text))))
                    if text.len() <= bytes.get() && !text.contains(['\r', '\n']) =>
                {
                    if text.trim_ascii().is_empty() {
                        continue;
                    }
                    Ok(text.to_string())
                }
                Ok(Some(Ok(_))) => Err(io::ErrorKind::InvalidData.into()),
                Ok(Some(Err(error))) => Err(io::Error::other(error)),
            };
            return Some((frame, receive));
        }
    })
}
