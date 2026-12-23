//! A whole ACP turn with a child process, through the relay, on each
//! transport.
#![cfg(all(unix, feature = "remote"))]

mod fixture;
use fixture::agent;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Client, ConnectTo, on_receive_notification,
    schema::ProtocolVersion,
    v1::schema::{
        ContentBlock, InitializeRequest, NewSessionRequest, PromptRequest, SessionNotification,
        SessionUpdate, StopReason, TextContent,
    },
};
use agent_client_protocol_http::HttpClient;
use axum::{Router, extract::WebSocketUpgrade, routing::get};
use covalence_app_acp::{Error, Process, RemoteAgent, connect};
use covalence_app_relay::{self as relay, End, Limits, limit, websocket, webtransport};
use covalence_lib_webtransport::Transport;
use covalence_lib_webtransport::{
    ClientConfig, Endpoint, Identity, ServerConfig,
    wtransport::{
        endpoint::{ConnectOptions, endpoint_side},
        tls::{Sha256Digest, server::build_default_tls_config},
    },
};
use futures_util::io::sink;
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(5);
type Relayed = Result<End, relay::Error>;

const TOKEN: &str = "Bearer secret";

/// A host with an agent behind a WebSocket. It reports how each relay ended.
struct WebSocketHost {
    address: String,
    started: Arc<AtomicUsize>,
    ends: mpsc::UnboundedReceiver<Relayed>,
}

async fn websocket_host() -> WebSocketHost {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (send, ends) = mpsc::unbounded_channel();
    let started = Arc::new(AtomicUsize::new(0));
    let count = started.clone();
    let upgrade = move |upgrade: WebSocketUpgrade| {
        count.fetch_add(1, Ordering::Relaxed);
        let limits = Limits::default();
        std::future::ready(limit(upgrade, limits).on_upgrade(async move |socket| {
            let end = websocket(socket, agent(), sink(), limits).await;
            send.send(end).unwrap();
        }))
    };
    let app = Router::new().route("/acp", get(upgrade));
    tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    WebSocketHost {
        address,
        started,
        ends,
    }
}

impl WebSocketHost {
    fn client(&self) -> HttpClient {
        let url = format!("ws://{}/acp", self.address);
        let builder = HttpClient::builder_with_endpoint(url);
        builder
            .configure_http(|http| http.no_proxy())
            .build()
            .unwrap()
    }
}

/// A host with an agent behind WebTransport, for requests that have the token.
fn webtransport_host(identity: Identity) -> (String, mpsc::UnboundedReceiver<Relayed>) {
    let config = ServerConfig::builder().with_bind_address("127.0.0.1:0".parse().unwrap());
    let server = Endpoint::server(config.with_identity(identity).build()).unwrap();
    let url = format!("https://{}/acp", server.local_addr().unwrap());
    let (send, ends) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let request = server.accept().await.await.unwrap();
            if request
                .headers()
                .get("authorization")
                .is_none_or(|token| token != TOKEN)
            {
                request.forbidden().await;
                continue;
            }
            let session = request.accept().await.unwrap();
            let end = webtransport(session, agent(), sink(), Limits::default()).await;
            send.send(end).unwrap();
        }
    });
    (url, ends)
}

fn pinned(hash: Sha256Digest) -> Endpoint<endpoint_side::Client> {
    let config = ClientConfig::builder().with_bind_address("127.0.0.1:0".parse().unwrap());
    let config = config.with_server_certificate_hashes([hash]);
    Endpoint::client(config.build()).unwrap()
}

fn request(url: &str) -> ConnectOptions {
    ConnectOptions::builder(url)
        .add_header("authorization", TOKEN)
        .build()
}

/// Hold a conversation and return the text of the updates.
async fn converse(agent: impl ConnectTo<Client>) -> String {
    let (send, mut updates) = mpsc::unbounded_channel();
    let turn = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _| {
                send.send(notification.update).unwrap();
                Ok(())
            },
            on_receive_notification!(),
        )
        .connect_with(agent, async |connection| {
            let hello = InitializeRequest::new(ProtocolVersion::V1);
            connection.send_request(hello).block_task().await?;
            let session = NewSessionRequest::new("/");
            let session = connection.send_request(session).block_task().await?;
            let prompt = vec![ContentBlock::Text(TextContent::new("hi"))];
            let prompt = PromptRequest::new(session.session_id, prompt);
            let reply = connection.send_request(prompt).block_task().await?;
            assert_eq!(reply.stop_reason, StopReason::EndTurn);
            Ok(())
        });
    timeout(Duration::from_secs(30), turn)
        .await
        .expect("timed out")
        .unwrap();
    let mut text = String::new();
    while let Some(update) = updates.recv().await {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                ContentBlock::Text(content) => text += &content.text,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }
    text
}

#[tokio::test]
async fn webtransport_is_preferred_and_carries_a_turn() {
    let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
    let endpoint = pinned(identity.certificate_chain().as_slice()[0].hash());
    let (url, mut ends) = webtransport_host(identity);
    let other = websocket_host().await;
    let agent = connect(
        Some((&endpoint, request(&url))),
        Some(other.client()),
        PATIENCE,
    );
    let agent = agent.await.unwrap();
    assert_eq!(agent.transport(), Transport::WEB_TRANSPORT);
    assert_eq!(converse(agent).await, "hello");
    assert!(matches!(ends.recv().await, Some(Ok(End::Client))));
    assert_eq!(other.started.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn websocket_carries_a_turn_when_udp_goes_nowhere() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/acp", silent.local_addr().unwrap());
    let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
    let endpoint = pinned(identity.certificate_chain().as_slice()[0].hash());
    let mut host = websocket_host().await;
    let patience = Duration::from_millis(300);
    let agent = connect(
        Some((&endpoint, request(&url))),
        Some(host.client()),
        patience,
    );
    let agent = agent.await.unwrap();
    assert_eq!(agent.transport(), Transport::WEB_SOCKET);
    assert_eq!(converse(agent).await, "hello");
    let end = host.ends.recv().await;
    assert!(matches!(end, Some(Ok(End::Client))), "{end:?}");

    let agent = connect(Some((&endpoint, request(&url))), None, patience).await;
    assert!(matches!(agent.err(), Some(Error::Unavailable { .. })));
}

#[tokio::test]
async fn any_sdk_agent_can_replace_the_websocket() {
    let fallback = Process(agent());
    let selected = covalence_lib_webtransport::connect(None, Some(fallback), PATIENCE);
    let agent = RemoteAgent::from(selected.await.unwrap());
    assert_eq!(converse(agent).await, "hello");
}

#[tokio::test]
async fn a_refusal_or_a_bad_request_does_not_fall_back() {
    let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
    let endpoint = pinned(identity.certificate_chain().as_slice()[0].hash());
    let (url, _ends) = webtransport_host(identity);
    let host = websocket_host().await;
    let anonymous = ConnectOptions::builder(&url).build();
    let refused = connect(Some((&endpoint, anonymous)), Some(host.client()), PATIENCE).await;
    assert!(matches!(refused.err(), Some(Error::Refused)));
    let invalid = request("not a URL");
    let invalid = connect(Some((&endpoint, invalid)), Some(host.client()), PATIENCE).await;
    assert!(matches!(invalid.err(), Some(Error::Request { .. })));
    assert_eq!(host.started.load(Ordering::Relaxed), 0);
    assert!(matches!(
        connect(None, None, PATIENCE).await.err(),
        Some(Error::NoTransport)
    ));
}

#[tokio::test]
async fn websocket_works_over_tls_beside_webtransport() {
    let mut host = websocket_host().await;
    let identity = Identity::self_signed(["localhost"]).unwrap();
    let certificate = identity.certificate_chain().as_slice()[0].der().to_vec();
    let mut tls = build_default_tls_config(identity);
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inner = host.address.clone();
    tokio::spawn(async move {
        let (outside, _) = listener.accept().await.unwrap();
        let mut outside = acceptor.accept(outside).await.unwrap();
        let mut inside = TcpStream::connect(inner).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut outside, &mut inside).await;
    });
    let certificate = reqwest::Certificate::from_der(&certificate).unwrap();
    let client = HttpClient::builder_with_endpoint(format!("wss://localhost:{port}/acp"))
        .configure_http(|http| http.no_proxy().tls_certs_only([certificate]))
        .build()
        .unwrap();
    let agent = connect(None, Some(client), PATIENCE).await.unwrap();
    assert_eq!(converse(agent).await, "hello");
    let end = host.ends.recv().await;
    assert!(matches!(end, Some(Ok(End::Client))), "{end:?}");
}
