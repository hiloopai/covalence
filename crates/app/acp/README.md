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

## Coding-agent sessions

An agent is anything that implements [`harness::Harness`]: a stable name and a
launch command. Use it with [`harness::open`], which starts or restores
exactly one session. Nothing here lists the agents that can be used.

- Describe a program that speaks ACP with [`harness::Installed`], in code or in
  a settings file. The [ACP registry](https://agentclientprotocol.com/get-started/registry)
  lists agents with the ID and arguments to use.
- Implement the trait for an agent whose command needs more logic.

```rust
use std::collections::BTreeMap;

use covalence_app_acp::harness::{Harness, Installed};
use covalence_lib_process::{AbsolutePath, Argv, Command, Error};

/// An agent that takes its working directory as an argument.
struct InHouse;

impl Harness for InHouse {
    fn id(&self) -> &str {
        "example.com/in-house"
    }

    fn command(&self, cwd: AbsolutePath) -> Result<Command, Error> {
        Ok(Command::new(Argv::new(["in-house", "--root", cwd.as_str()])?))
    }
}

let offered: [Box<dyn Harness>; 3] = [
    Box::new(Installed::codex()),
    Box::new(Installed::new("goose", "goose", ["acp"])),
    Box::new(InHouse),
];
// Look an agent up by the name in a saved session.
let offered: BTreeMap<_, _> = offered.iter().map(|h| (h.id(), h)).collect();
assert_eq!(offered["goose"].command("/work".parse()?)?.argv.program(), "goose");
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Installed` has presets for four agents. This library never downloads an
agent or grants tools permission.

| Preset | Registry ID | Program in the guest |
| --- | --- | --- |
| `codex` | `codex-acp` | [codex-acp](https://github.com/agentclientprotocol/codex-acp) |
| `claude` | `claude-acp` | [claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp) |
| `pi` | `pi-acp` | [pi-acp](https://github.com/svkozak/pi-acp#prerequisites) and the separate `pi` executable |
| `opencode` | `opencode` | [opencode acp](https://opencode.ai/docs/acp/) |

Add only the authorized environment to the command and run it with the
provider's piped execution interface. Wrap that child in [`Process`] or use a
remote ACP connection. Replace the process when its grants change. A
replacement needs the agent's conversation files as well as the saved session
ID.

Persist the returned [`harness::Saved`] within the task. Treat corrupt or
missing saved state as an error when resuming. The SDK owns the handshake,
authentication, prompts, cancellation, tool and usage notifications,
permission requests and the terminal response. Support for optional features
depends on the agent. Loaded history can arrive before a new prompt. Handle it
separately.

For a local session, enable `host` on `covalence-lib-process`. Supply a
trusted executable search path and a private home directory.

```rust,no_run
# #[cfg(unix)]
# async fn example(path: String, home: String) -> Result<(), Box<dyn std::error::Error>> {
use covalence_app_acp::{
    Process,
    harness::{Harness, Installed, open},
    protocol::{
        Client,
        schema::ProtocolVersion,
        v1::schema::{Implementation, InitializeRequest, NewSessionRequest},
    },
};
use covalence_lib_process::local;

let harness = Installed::opencode();
let mut command = harness.command("/work".parse()?)?;
command.env.insert("PATH".into(), path);
command.env.insert("HOME".into(), home);
let process = Process(local::spawn(&command)?);
Client.v1().connect_with(process, async move |cx| {
    let hello = InitializeRequest::new(ProtocolVersion::V1)
        .client_info(Implementation::new("my-client", "1.0"));
    let agent = cx.send_request(hello).block_task().await?;
    let opened = open(&harness, &cx, &agent, NewSessionRequest::new("/work"), None).await?;
    // Persist opened.saved with the task before sending a prompt.
    assert_eq!(&opened.saved.id, opened.session.session_id());
    Ok(())
}).await?;
# Ok(())
# }
```
