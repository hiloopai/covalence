//! Real processes behind each transport.
#![cfg(all(unix, feature = "websocket", feature = "webtransport"))]

use std::{path::Path, time::Duration};

use axum::{Router, extract::WebSocketUpgrade, routing::get};
use covalence_app_relay::{End, Error, Limits, limit, messages, stream, websocket, webtransport};
use covalence_lib_process::local::{self, LocalChild};
use covalence_lib_process::{Argv, Command, Exit};
use covalence_lib_webtransport::{ClientConfig, Connection, Endpoint, Identity, ServerConfig};
use futures_util::{AsyncReadExt as _, SinkExt as _, StreamExt as _, io::sink};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message as WsMessage,
};
use tokio_util::compat::TokioAsyncReadCompatExt as _;

type Relayed = Result<End, Error>;

const SOON: Duration = Duration::from_secs(20);

fn limits() -> Limits {
    Limits {
        message: 1000.try_into().unwrap(),
        idle: Duration::from_millis(500),
    }
}

fn sh(script: &str) -> LocalChild {
    let mut command = Command::new(Argv::new(["sh", "-c", script]).unwrap());
    let path = std::env::var("PATH").unwrap();
    command.env.insert("PATH".into(), path);
    local::spawn(&command).unwrap()
}

/// A shell script that records its process ID, then does `then`.
fn recorded(directory: &Path, then: &str) -> LocalChild {
    let (new, pid) = (directory.join("new"), directory.join("pid"));
    let _ = std::fs::remove_file(&pid);
    let (from, to) = (new.display(), pid.display());
    let child = sh(&format!("echo $$ > {from}; mv {from} {to}; {then}"));
    while !pid.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    child
}

fn ended(directory: &Path) -> bool {
    let pid = std::fs::read_to_string(directory.join("pid")).unwrap();
    let pid = pid
        .trim()
        .parse()
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    rustix::process::test_kill_process(pid.unwrap()).is_err()
}

async fn soon<T>(future: impl Future<Output = T>) -> T {
    timeout(SOON, future).await.expect("timed out")
}

fn over_stream(child: LocalChild) -> (DuplexStream, JoinHandle<Relayed>) {
    let (client, host) = tokio::io::duplex(256);
    let (reader, writer) = host.compat().split();
    let relayed = tokio::spawn(stream(reader, writer, child, sink(), limits()));
    (client, relayed)
}

async fn over_websocket(
    child: LocalChild,
) -> (
    WebSocketStream<MaybeTlsStream<TcpStream>>,
    JoinHandle<Relayed>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    let (send, mut ends) = mpsc::unbounded_channel();
    let child = std::sync::Mutex::new(Some(child));
    let child = std::sync::Arc::new(child);
    let app = Router::new().route(
        "/",
        get(move |upgrade: WebSocketUpgrade| {
            let child = child.lock().unwrap().take().unwrap();
            let done = async move |socket| {
                send.send(websocket(socket, child, sink(), limits()).await)
                    .unwrap();
            };
            std::future::ready(limit(upgrade, limits()).on_upgrade(done))
        }),
    );
    tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    let (client, _) = connect_async(url).await.unwrap();
    (
        client,
        tokio::spawn(async move { ends.recv().await.unwrap() }),
    )
}

async fn over_webtransport(child: LocalChild) -> (Connection, JoinHandle<Relayed>) {
    let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
    let hash = identity.certificate_chain().as_slice()[0].hash();
    let address = "127.0.0.1:0".parse().unwrap();
    let config = ServerConfig::builder().with_bind_address(address);
    let server = Endpoint::server(config.with_identity(identity).build()).unwrap();
    let url = format!("https://{}/", server.local_addr().unwrap());
    let relayed = tokio::spawn(async move {
        let session = server.accept().await.await.unwrap().accept().await.unwrap();
        webtransport(session, child, sink(), limits()).await
    });
    let config = ClientConfig::builder().with_bind_address(address);
    let config = config.with_server_certificate_hashes([hash]).build();
    let client = Endpoint::client(config)
        .unwrap()
        .connect(url)
        .await
        .unwrap();
    (client, relayed)
}

#[tokio::test]
async fn any_message_channel_can_be_a_transport() {
    use tokio_util::codec::{Framed, LinesCodec};

    for (sent, expected) in [("two", Ok(End::Client)), ("two\rthree", Err(()))] {
        let directory = tempfile::tempdir().unwrap();
        let child = recorded(directory.path(), "exec cat");
        let (client, host) = tokio::io::duplex(256);
        let (send, receive) = Framed::new(host, LinesCodec::new()).split::<String>();
        let relayed = tokio::spawn(messages(receive, send, child, sink(), limits()));
        let mut client = Framed::new(client, LinesCodec::new());
        client.send("one").await.unwrap();
        client.send(" ").await.unwrap();
        assert_eq!(soon(client.next()).await.unwrap().unwrap(), "one");
        client.send(sent).await.unwrap();
        if expected.is_ok() {
            assert_eq!(soon(client.next()).await.unwrap().unwrap(), sent);
        }
        drop(client);
        assert_eq!(soon(relayed).await.unwrap().map_err(drop), expected);
        assert!(ended(directory.path()));
    }
}

#[tokio::test]
async fn each_transport_carries_messages_both_ways_until_the_client_leaves() {
    let directory = tempfile::tempdir().unwrap();
    let echo = || recorded(directory.path(), "echo noise >&2; exec cat");

    let (client, relayed) = over_stream(echo());
    let (reader, mut writer) = tokio::io::split(client);
    writer.write_all(b"one\r\n\n  \ntwo\n").await.unwrap();
    let mut lines = BufReader::new(reader).lines();
    assert_eq!(soon(lines.next_line()).await.unwrap().unwrap(), "one");
    assert_eq!(soon(lines.next_line()).await.unwrap().unwrap(), "two");
    writer.shutdown().await.unwrap();
    assert_eq!(soon(relayed).await.unwrap().unwrap(), End::Client);
    assert!(ended(directory.path()));

    let (mut client, relayed) = over_websocket(echo()).await;
    client.send("{\"id\": 1}".into()).await.unwrap();
    assert_eq!(
        soon(client.next()).await.unwrap().unwrap(),
        "{\"id\": 1}".into()
    );
    client.close(None).await.unwrap();
    assert_eq!(soon(relayed).await.unwrap().unwrap(), End::Client);
    assert!(ended(directory.path()));

    let (client, relayed) = over_webtransport(echo()).await;
    let (mut send, receive) = client.open_bi().await.unwrap().await.unwrap();
    send.write_all(b"one\n").await.unwrap();
    let mut lines = BufReader::new(receive).lines();
    assert_eq!(soon(lines.next_line()).await.unwrap().unwrap(), "one");
    send.finish().await.unwrap();
    assert_eq!(soon(relayed).await.unwrap().unwrap(), End::Client);
    assert!(ended(directory.path()));
}

#[tokio::test]
async fn the_last_messages_arrive_when_the_process_ends() {
    let script = "i=0; while [ $i -lt 500 ]; do i=$((i + 1)); echo $i; done; printf last; exit 3";
    let expected = || (1..=500).map(|i| i.to_string()).chain(["last".into()]);
    let end = End::Process(Exit::Code(3));

    let (mut client, relayed) = over_stream(sh(script));
    let mut text = String::new();
    soon(client.read_to_string(&mut text)).await.unwrap();
    assert!(text.lines().eq(expected()));
    assert_eq!(soon(relayed).await.unwrap().unwrap(), end);

    let (mut client, relayed) = over_websocket(sh(script)).await;
    let mut texts = Vec::new();
    while let Some(message) = soon(client.next()).await {
        match message.unwrap() {
            WsMessage::Text(text) => texts.push(text.to_string()),
            WsMessage::Close(_) => break,
            other => panic!("{other:?}"),
        }
    }
    assert!(texts.into_iter().eq(expected()));
    assert_eq!(soon(relayed).await.unwrap().unwrap(), end);

    let (client, relayed) = over_webtransport(sh(script)).await;
    let (_send, mut receive) = client.open_bi().await.unwrap().await.unwrap();
    let mut text = String::new();
    soon(tokio::io::AsyncReadExt::read_to_string(
        &mut receive,
        &mut text,
    ))
    .await
    .unwrap();
    assert!(text.lines().eq(expected()));
    assert_eq!(soon(relayed).await.unwrap().unwrap(), end);
}

#[tokio::test]
async fn long_or_binary_messages_end_the_relay() {
    let directory = tempfile::tempdir().unwrap();
    let long = "x".repeat(1001);

    let (mut client, relayed) = over_stream(recorded(directory.path(), "cat"));
    let _ = client.write_all(long.as_bytes()).await;
    assert!(matches!(soon(relayed).await.unwrap(), Err(Error::Refused)));
    assert!(ended(directory.path()));

    // The WebSocket library refuses it first, and names no reason.
    let (mut client, relayed) = over_websocket(recorded(directory.path(), "cat")).await;
    client.send(long.as_str().into()).await.unwrap();
    assert!(matches!(
        soon(relayed).await.unwrap(),
        Err(Error::Client { .. })
    ));
    assert!(ended(directory.path()));

    let (mut client, relayed) = over_websocket(recorded(directory.path(), "cat")).await;
    client
        .send(WsMessage::Binary(vec![1].into()))
        .await
        .unwrap();
    assert!(matches!(soon(relayed).await.unwrap(), Err(Error::Refused)));
    assert!(ended(directory.path()));

    let (_client, relayed) = over_stream(recorded(directory.path(), &format!("echo {long}; cat")));
    assert!(matches!(soon(relayed).await.unwrap(), Err(Error::TooLong)));
    assert!(ended(directory.path()));
}

#[tokio::test]
async fn a_client_that_stops_reading_holds_little_and_is_dropped() {
    let directory = tempfile::tempdir().unwrap();
    let count = directory.path().join("count");
    let flood = format!("while :; do echo line; echo >> {}; done", count.display());
    let (_client, relayed) = over_stream(recorded(directory.path(), &flood));
    assert!(matches!(soon(relayed).await.unwrap(), Err(Error::Idle)));
    assert!(ended(directory.path()));
    // A pipe holds 64 KiB, and the relay's reader and the client a little.
    let written = std::fs::metadata(count).unwrap().len() * 5;
    assert!(written < 100_000, "the process wrote {written} bytes");
}

#[tokio::test]
async fn a_websocket_client_is_dropped_only_if_it_stops_answering() {
    // Reading answers pings.
    let (mut client, mut relayed) = over_websocket(sh("exec cat")).await;
    let reading = async { while !matches!(client.next().await, Some(Ok(WsMessage::Text(_)))) {} };
    assert!(timeout(Duration::from_secs(3), reading).await.is_err());
    assert!(!relayed.is_finished());
    drop(client);
    soon(&mut relayed).await.unwrap().ok();

    let (_client, relayed) = over_websocket(sh("exec cat")).await;
    assert!(matches!(soon(relayed).await.unwrap(), Err(Error::Idle)));
}

#[tokio::test]
async fn a_lost_client_is_noticed_while_the_process_reads_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let (client, relayed) = over_webtransport(recorded(directory.path(), "exec sleep 300")).await;
    let (mut send, _receive) = client.open_bi().await.unwrap().await.unwrap();
    // More than the pipe to the process holds, less than QUIC's window.
    let line = [b"x".repeat(999), b"\n".to_vec()].concat();
    for _ in 0..200 {
        send.write_all(&line).await.unwrap();
    }
    sleep(Duration::from_millis(300)).await;
    client.close(0_u32.into(), b"");
    assert_eq!(soon(relayed).await.unwrap().unwrap(), End::Client);
    assert!(ended(directory.path()));
}

#[tokio::test]
async fn dropping_the_relay_ends_the_process() {
    let directory = tempfile::tempdir().unwrap();
    let (_client, relayed) = over_stream(recorded(directory.path(), "echo ready; exec sleep 300"));
    sleep(Duration::from_millis(300)).await;
    assert!(!ended(directory.path()));
    relayed.abort();
    soon(async {
        while !ended(directory.path()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}
