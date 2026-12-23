use covalence_lib_process::Child;
use covalence_lib_webtransport::{Connection, SendStream, wtransport::error::ConnectionError};
use futures_util::AsyncWrite;
use tokio::time::timeout;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::{
    End, Error, Limits,
    relay::{Outgoing, client, process, relay},
    stream::{incoming, write_line},
};

/// Relay a process over the first bidirectional stream that the client opens
/// in an accepted WebTransport session, with one message per line.
///
/// The client leaves by finishing its side of the stream or by closing the
/// session. The session is closed at the end. Diagnostics of the process go to
/// `log`. If the future is dropped, the process is killed.
pub async fn webtransport(
    session: Connection,
    mut child: impl Child,
    log: impl AsyncWrite + Send + Unpin,
    limits: Limits,
) -> Result<End, Error> {
    let opened = timeout(limits.idle, session.accept_bi()).await;
    let opened = opened.map_err(|_| Error::Idle);
    let (send, receive) = match opened.and_then(|opened| opened.map_err(client)) {
        Ok(streams) => streams,
        Err(error) => {
            child.kill().await.map_err(process)?;
            return Err(error);
        }
    };
    let gone = async {
        match session.closed().await {
            ConnectionError::TimedOut => Err(Error::Idle),
            _ => Ok(()),
        }
    };
    let incoming = incoming(receive.compat(), limits);
    relay(incoming, gone, Session(send), child, log, limits).await
}

struct Session(SendStream);

impl Outgoing for Session {
    // QUIC has its own keep-alive and idle timeout.
    const PING: bool = false;

    async fn send(&mut self, message: String) -> Result<(), Error> {
        let mut writer = (&mut self.0).compat_write();
        write_line(&mut writer, message).await.map_err(client)
    }

    async fn ping(&mut self) -> Result<(), Error> {
        Ok(())
    }

    async fn close(&mut self) -> Result<(), Error> {
        // Closing the session drops what the client has not acknowledged.
        self.0.finish().await.map_err(client)
    }
}
