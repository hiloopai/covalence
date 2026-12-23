# Connect to an agent

Use the [Agent Client Protocol](https://agentclientprotocol.com/) (ACP)
over process pipes or a network session. Both connectors implement the
[upstream SDK](https://docs.rs/agent-client-protocol/) interface. The SDK
owns JSON-RPC, session messages and permissions.

- [`Process`] takes a supervised child from `covalence-lib-process`.
  A local launcher and a sandbox provider can both supply that interface.
  Disable default features for a pipe client without HTTP or QUIC.
- The default `remote` feature includes `connect` and `RemoteAgent`.
  It can reach an agent behind `covalence-app-relay`.
- For any other transport, implement the SDK's
  [`ConnectTo<Client>`](https://docs.rs/agent-client-protocol/latest/agent_client_protocol/trait.ConnectTo.html).
  Nothing here needs to know about it.

## Remote connections

`connect` prefers [WebTransport](https://www.w3.org/TR/webtransport/) and falls
back to WebSocket:

- It falls back if the host name does not resolve, or no session opens in
  time. Networks that block UDP look like this.
- It does not fall back if the server refuses the session. Asking again
  another way would not change who is asking.
- It chooses before the conversation starts. A connection that breaks later is
  an error, and no prompt or approval is sent twice.

```rust,no_run
# #[cfg(feature = "remote")]
# async fn example(token: &str) -> Result<(), Box<dyn std::error::Error>> {
use std::time::Duration;

use covalence_app_acp::protocol::{Client, schema::ProtocolVersion, v1::schema::InitializeRequest};
use covalence_app_acp::HttpClient;
use covalence_app_acp::connect;
use covalence_lib_webtransport::{ClientConfig, Endpoint, wtransport::endpoint::ConnectOptions};

let config = ClientConfig::builder()
    .with_bind_default()
    .with_native_certs()
    .keep_alive_interval(Some(Duration::from_secs(10)))
    .build();
let endpoint = Endpoint::client(config)?;
let request = ConnectOptions::builder("https://host.example/acp")
    .add_header("authorization", format!("Bearer {token}"))
    .build();
let mut headers = reqwest::header::HeaderMap::new();
headers.insert("authorization", format!("Bearer {token}").parse()?);
let websocket = HttpClient::builder_with_endpoint("wss://host.example/acp")
    .configure_http(|http| http.default_headers(headers))
    .build()?;

let agent = connect(Some((&endpoint, request)), Some(websocket), Duration::from_secs(3)).await?;
Client
    .v1()
    .connect_with(agent, async |connection| {
        let hello = InitializeRequest::new(ProtocolVersion::V1);
        connection.send_request(hello).block_task().await?;
        Ok(())
    })
    .await?;
# Ok(())
# }
```

Set a keep-alive interval, as here, so that a quiet conversation outlasts
QUIC's idle timeout. Credentials for the WebSocket go in
`HttpClientBuilder::configure_http`.

ACP does not define a WebTransport mapping. This one is one bidirectional
stream opened by the client. Like ACP over stdio, it carries one JSON-RPC
message per line.
