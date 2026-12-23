# WebTransport and WebSocket helpers

Use `Service` and `Transport` without default features in portable code.
`Transport` is an open set of names, so a descriptor can offer other transports.

- `webtransport` exposes native HTTP/3 endpoints, reliable streams, datagrams
  and pinned identities through [wtransport](https://docs.rs/wtransport).
  Use `Connection::send_datagram` and `Connection::receive_datagram` for
  lossy samples. A WebSocket fallback has no datagram channel.
- `connect` selects a transport once. The caller supplies the WebSocket
  client or dialer of any type. A refused session or an invalid request fails closed.
  No messages are retried.
- `websocket` exposes size-limited upgrades and text messages for Axum.
- `framing` reads and writes UTF-8 lines over runtime-neutral async pipes.

The two network features are on by default. Check caller identity, origin
and resource access before accepting any session.
