use std::time::Duration;

use crate::protocol;
pub use agent_client_protocol_http::HttpClient;
pub use covalence_lib_webtransport::{Error, Transport};

use covalence_lib_webtransport::{
    Connection, Endpoint, Selected,
    wtransport::endpoint::{ConnectOptions, endpoint_side},
};
use protocol::{Agent, ByteStreams, Channel, Client, ConnectTo, ConnectionDriver};
use tokio::time::timeout;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

/// How long a host can take to close a session that the client has left.
const GRACE: Duration = Duration::from_secs(1);

/// A selected transport ready to connect to the upstream ACP client.
///
/// `W` is the agent to use without WebTransport. [`connect`] uses the SDK's
/// WebSocket client. For any other, select with
/// [`covalence_lib_webtransport::connect`] and convert the result.
pub struct RemoteAgent<W = HttpClient>(Selected<W>);

impl<W> From<Selected<W>> for RemoteAgent<W> {
    fn from(selected: Selected<W>) -> Self {
        Self(selected)
    }
}

impl<W> RemoteAgent<W> {
    /// Transport selected for this conversation.
    pub fn transport(&self) -> Transport {
        self.0.transport()
    }
}

/// Close a session once the host had time to take the last messages.
async fn leave(session: Connection) {
    // Dropping the session discards what the host has not acknowledged. The
    // host closes it when the stream ends.
    let _ = timeout(GRACE, session.closed()).await;
}

impl<W: ConnectTo<Client>> ConnectTo<Client> for RemoteAgent<W> {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> protocol::Result<()> {
        match self.0 {
            Selected::WebTransport {
                session,
                send,
                receive,
            } => {
                let streams = ByteStreams::new(send.compat_write(), receive.compat());
                let result = ConnectTo::<Client>::connect_to(streams, client).await;
                leave(session).await;
                result
            }
            Selected::WebSocket(agent) => agent.connect_to(client).await,
        }
    }

    // The default would hide that the transport can finish what it accepted.
    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        match self.0 {
            Selected::WebTransport {
                session,
                send,
                receive,
            } => {
                let streams = ByteStreams::new(send.compat_write(), receive.compat());
                let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(streams);
                let kept = |driver: ConnectionDriver| {
                    driver.map_future(|connection| async {
                        let result = connection.await;
                        leave(session).await;
                        result
                    })
                };
                (channel, driver.map(kept))
            }
            Selected::WebSocket(agent) => agent.into_channel_and_future(),
        }
    }
}

/// Open a WebTransport session to an agent, or choose WebSocket if that is
/// unavailable.
///
/// WebTransport gets `patience` to open a session. The WebSocket is opened
/// once the agent is used, so its failures appear there. Pass `None` for a
/// transport that the server does not offer.
pub async fn connect(
    webtransport: Option<(&Endpoint<endpoint_side::Client>, ConnectOptions)>,
    websocket: Option<HttpClient>,
    patience: Duration,
) -> Result<RemoteAgent, Error> {
    covalence_lib_webtransport::connect(webtransport, websocket, patience)
        .await
        .map(RemoteAgent)
}
