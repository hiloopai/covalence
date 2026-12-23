use std::{future::pending, time::Duration};

use crate::protocol::{
    self, Agent, ByteStreams, Channel, Client, ConnectTo, ConnectionDriver, Error,
};
use covalence_lib_process::{Child, Pipes};
use futures_util::io::{AsyncRead, copy, sink};
use tokio::{select, time::timeout};

/// How long an agent can take to exit once its input is closed. The SDK's own
/// launcher waits as long.
const GRACE: Duration = Duration::from_secs(1);

/// Connect an SDK client to a supervised child.
///
/// Diagnostics are drained and discarded. When the client is done, the agent
/// gets its last messages, its input is closed and it has a second to save
/// its work. Then the process is ended. Any sandbox and saved conversation
/// stay in place. Dropping the connection ends the process at once.
pub struct Process<C: Child>(pub C);

impl<C: Child + 'static> Process<C> {
    #[allow(clippy::type_complexity)]
    fn open(mut self) -> protocol::Result<(ByteStreams<C::Stdin, C::Stdout>, C::Stderr, C)> {
        let Pipes {
            stdin,
            stdout,
            stderr,
        } = self
            .0
            .pipes()
            .ok_or_else(|| Error::internal_error().data("missing pipes"))?;
        Ok((ByteStreams::new(stdin, stdout), stderr, self.0))
    }
}

/// Drive a connection that owns the child's input and output, then end the
/// child.
async fn supervise(
    mut child: impl Child,
    stderr: impl AsyncRead + Unpin,
    connection: impl Future<Output = protocol::Result<()>>,
) -> protocol::Result<()> {
    let served = async {
        // This drops the pipes, which closes the agent's input.
        let result = connection.await;
        let _ = timeout(GRACE, child.wait()).await;
        result
    };
    let drain = async {
        // Losing diagnostics is no reason to end the conversation.
        let _ = copy(stderr, &mut sink()).await;
        pending().await
    };
    let result = select! {
        result = served => result,
        never = drain => never,
    };
    child
        .kill()
        .await
        .map_err(|_| Error::internal_error().data("could not stop adapter"))?;
    result
}

impl<C: Child + 'static> ConnectTo<Client> for Process<C> {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> protocol::Result<()> {
        let (streams, stderr, child) = self.open()?;
        let connection = ConnectTo::<Client>::connect_to(streams, client);
        supervise(child, stderr, connection).await
    }

    // The default would hide that the streams can finish what they accepted.
    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        match self.open() {
            Ok((streams, stderr, child)) => {
                let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(streams);
                let supervised = |driver: ConnectionDriver| {
                    driver.map_future(|connection| supervise(child, stderr, connection))
                };
                (channel, driver.map(supervised))
            }
            Err(error) => {
                let (channel, peer) = Channel::duplex();
                let failed = async {
                    drop(peer);
                    Err(error)
                };
                (channel, Some(ConnectionDriver::new(failed)))
            }
        }
    }
}
