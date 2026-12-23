# Relay a process to a client

Connect a client to a process that reads and writes one message per line, such
as an agent that speaks the
[Agent Client Protocol](https://agentclientprotocol.com/) (ACP) or a language
tool with JSON-RPC over stdio. The process is any
`covalence_lib_process::Child`, so a provider needs no public port.

| Function | Carries | One message is |
| --- | --- | --- |
| `webtransport` | the first bidirectional stream of a session | one line |
| `websocket` | an axum WebSocket | one text message |
| `stream` | any reader and writer, such as stdio or a Unix socket | one line |
| `messages` | any `Stream` and `Sink` of text, such as a WebRTC data channel | one item |

Use `stream` or `messages` for a transport this crate does not know. The
relay forwards messages without parsing application payloads. Disable
default features for byte streams alone. Enable `webtransport`, `websocket`
or `host` to add the transports and service you need.

```rust
use covalence_app_relay::{End, Limits, stream};
use covalence_lib_process::local;
use covalence_lib_process::{Argv, Command};
use futures_util::{AsyncReadExt, io::sink};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt};
use tokio_util::compat::TokioAsyncReadCompatExt;

# tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
let (mut client, host) = tokio::io::duplex(1024);
let (reader, writer) = host.compat().split();
let child = local::spawn(&Command::new(Argv::new(["cat"])?))?;
let relayed = tokio::spawn(stream(reader, writer, child, sink(), Limits::default()));

client.write_all(b"hello\n").await?;
let mut reply = [0; 6];
client.read_exact(&mut reply).await?;
assert_eq!(&reply, b"hello\n");

drop(client);
assert_eq!(relayed.await??, End::Client);
# Ok::<(), Box<dyn std::error::Error>>(())
# })?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Rules

- **Memory is bounded.** The relay holds about one message in each direction.
  A slow reader slows the writer down. A client that takes nothing for
  `Limits::idle` is disconnected.
- **The process ends with the client.** When the client leaves, sends a
  message that is too long or stops reading, the process is killed. The
  sandbox stays as it is.
- **The last messages arrive.** When the process ends first, the client gets
  what it wrote before the connection closes.
- **Nothing is repeated.** After a broken connection, the client decides what
  to send again.
- **Diagnostics are always read.** They go to the log you pass, never to the
  client.

Blank lines are dropped. Malformed UTF-8, binary and multiline WebSocket
messages are refused.

## What the host does first

Before calling the relay, a host must:

- authenticate the request, and check that the caller can use this sandbox;
- check the `Origin` header. Browsers let any page open a WebSocket or a
  WebTransport session to any host;
- allow one client at a time, if the process expects one;
- pass the WebSocket upgrade through `limit`, so that a message that is too
  long is refused before it is held in memory;
- keep QUIC's idle timeout on, with a keep-alive interval below it, so that a
  lost WebTransport client is noticed and a quiet one is not.

## Host and guest

The default `host` feature includes `covalence-relay` and an Axum
router. It admits a single native WebSocket client on `/agent` and rejects
browser origins. Give each hop a different random bearer in a private file.
Use a trusted TLS ingress for any listener exposed beyond loopback.

- In a Unix guest, run `covalence-relay --bind 0.0.0.0:8080 --token-file
  /run/guest-token exec -- agent`. Replace `agent` with the installed
  program. The process starts with an empty environment. For explicit
  environment grants, construct a `Command` in Rust.
- For a [Modal sandbox tunnel](https://modal.com/docs/guide/sandbox-networking),
  create the sandbox with `encrypted_ports=[8080]`. Obtain the HTTPS
  endpoint from `sandbox.tunnels()[8080].url`. Use its authority with the
  `wss` scheme and the `/agent` path. Restrict access to the ingress.
- On the host run `covalence-relay --token-file /run/client-token tunnel
  wss://guest.example/agent --upstream-token-file /run/guest-token`,
  substituting the authorized endpoint. The client connects to
  `ws://127.0.0.1:8080/agent`.

The host does not need cloud credentials. Any provider exposing the same
WebSocket protocol can replace the guest. Rust hosts can also use
`host::Spawn` with a closure returning a supervised child, or supply a
`host::Backend` for another protocol. A sandbox host can capture an
authorized provider, sandbox ID and command in the closure and call the
provider’s `Exec::spawn`. The relay never needs the provider’s storage
or cloud API.
The binary discards process diagnostics and does not reconnect or replay
requests. Use the library functions for custom logging or WebTransport.
