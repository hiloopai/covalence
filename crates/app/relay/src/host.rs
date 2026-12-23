//! A single-agent WebSocket host with an operator-selected backend.

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    routing::get,
};
use covalence_lib_error::BoxError;
use covalence_lib_process::Child;
#[cfg(unix)]
use covalence_lib_process::Command;
use covalence_lib_webtransport::websocket::{Message, WebSocket, WebSocketUpgrade, messages};
use futures_util::{SinkExt, StreamExt, io::sink};
use std::{io, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::{
    sync::Semaphore,
    time::{interval, timeout},
};
use tokio_tungstenite::{
    Connector, connect_async_tls_with_config,
    tungstenite::{Message as Frame, client::IntoClientRequest, protocol::WebSocketConfig},
};

use crate::{Limits, limit, websocket};

/// Handle an already authorized stream. No client chooses a command or target.
pub trait Backend: Send + Sync + 'static {
    /// Serve one connection, releasing session resources when it ends.
    fn serve(
        &self,
        client: WebSocket,
        limits: Limits,
    ) -> impl Future<Output = Result<(), BoxError>> + Send;
}

#[cfg(unix)]
impl Backend for Command {
    async fn serve(&self, client: WebSocket, limits: Limits) -> Result<(), BoxError> {
        websocket(
            client,
            covalence_lib_process::local::spawn(self)?,
            sink(),
            limits,
        )
        .await?;
        Ok(())
    }
}

/// Start a supervised child after a client has been admitted.
///
/// Capture the operator-selected provider, identity and command in the
/// factory. The remote client cannot supply launch arguments.
pub struct Spawn<F>(pub F);

impl<F, Fut, C, E> Backend for Spawn<F>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C, E>> + Send,
    C: Child,
    E: Into<BoxError>,
{
    async fn serve(&self, client: WebSocket, limits: Limits) -> Result<(), BoxError> {
        let child = (self.0)().await.map_err(Into::into)?;
        websocket(client, child, sink(), limits).await?;
        Ok(())
    }
}

fn bearer(token: &str) -> Result<HeaderValue, BoxError> {
    let token = token.trim_end_matches(['\n', '\r']);
    if token.len() < 32 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(
            io::Error::other("expected a random token of at least 32 ASCII characters").into(),
        );
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
    value.set_sensitive(true);
    Ok(value)
}

/// Admit one native client at a time on `/agent`.
///
/// Reject browser origins and require a bearer token before upgrade. The
/// caller supplies a random per-task token and provides TLS at the ingress.
pub fn router(backend: impl Backend, token: &str, limits: Limits) -> Result<Router, BoxError> {
    let expected = bearer(token)?;
    let backend = Arc::new(backend);
    let slots = Arc::new(Semaphore::new(1));
    Ok(Router::new().route(
        "/agent",
        get(
            move |headers: HeaderMap, upgrade: WebSocketUpgrade| async move {
                if headers.contains_key(header::ORIGIN) {
                    return Err(StatusCode::FORBIDDEN);
                }
                let mut credentials = headers.get_all(header::AUTHORIZATION).iter();
                if !credentials
                    .next()
                    .is_some_and(|v| bool::from(v.as_bytes().ct_eq(expected.as_bytes())))
                    || credentials.next().is_some()
                {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let slot = slots
                    .try_acquire_owned()
                    .map_err(|_| StatusCode::CONFLICT)?;
                Ok(limit(upgrade, limits).on_upgrade(move |socket| async move {
                    let _slot = slot;
                    if backend.serve(socket, limits).await.is_err() {
                        // Upstream errors may contain private URLs or command arguments.
                        eprintln!("agent relay disconnected");
                    }
                }))
            },
        ),
    ))
}

/// A second relay reached through an encrypted port or private loopback.
///
/// The same protocol works behind Modal encrypted ports, a Kubernetes ingress
/// or a local port forward. The upstream token is independent of client auth.
pub struct Tunnel {
    uri: Uri,
    credential: HeaderValue,
    tls: Arc<rustls::ClientConfig>,
}

impl Tunnel {
    /// Fix an operator-supplied upstream. Cleartext is limited to loopback IPs.
    pub fn new(url: &str, token: &str) -> Result<Self, BoxError> {
        let uri: Uri = url.parse()?;
        let loopback = matches!(uri.host(), Some("127.0.0.1" | "[::1]"));
        if !(uri.scheme_str() == Some("wss") || uri.scheme_str() == Some("ws") && loopback)
            || uri.authority().is_none_or(|a| a.as_str().contains('@'))
            || uri.query().is_some()
        {
            return Err(io::Error::other("expected a private relay endpoint").into());
        }
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            uri,
            credential: bearer(token)?,
            tls: Arc::new(tls),
        })
    }
}

impl Backend for Tunnel {
    async fn serve(&self, client: WebSocket, limits: Limits) -> Result<(), BoxError> {
        let mut request = self.uri.clone().into_client_request()?;
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, self.credential.clone());
        let size = Some(limits.message.get());
        let config = WebSocketConfig::default()
            .max_message_size(size)
            .max_frame_size(size);
        let (remote, _) = timeout(
            limits.idle,
            connect_async_tls_with_config(
                request,
                Some(config),
                true,
                Some(Connector::Rustls(self.tls.clone())),
            ),
        )
        .await??;
        let (mut up, mut replies) = remote.split();
        let (mut down, recv) = client.split();
        let incoming = messages(recv, limits.message, limits.idle * 2);
        tokio::pin!(incoming);
        let upload = async {
            let mut ping = interval(limits.idle);
            ping.tick().await;
            loop {
                let frame = tokio::select! {
                    text=incoming.next()=>match text {
                        Some(text)=>Frame::Text(text?.into()),
                        None=> break
                    },
                    _=ping.tick()=>Frame::Ping(Default::default()),
                };
                timeout(limits.idle, up.send(frame)).await??;
            }
            timeout(limits.idle, up.close()).await??;
            Ok(())
        };
        let download = async {
            let mut ping = interval(limits.idle);
            ping.tick().await;
            let mut last = tokio::time::Instant::now();
            loop {
                let frame = tokio::select! {
                    reply=replies.next()=> {
                        last=tokio::time::Instant::now();
                        match reply.transpose()? {
                            Some(Frame::Text(text)) if !text.contains(['\r','\n'])=>Message::Text(text.to_string().into()),
                            Some(Frame::Ping(_) | Frame::Pong(_))=>continue,
                            Some(Frame::Close(_)) | None => break,
                            _=>return Err(io::Error::other("invalid relay frame").into()),
                        }
                    },
                    _=ping.tick()=> {
                        if last.elapsed()>=limits.idle*2 { return Err(crate::Error::Idle.into()); }
                        Message::Ping(Default::default())
                    }
                };
                timeout(limits.idle, down.send(frame)).await??;
            }
            timeout(limits.idle, down.close()).await??;
            Ok(())
        };
        tokio::select! { result=upload=>result, result=download=>result }
    }
}
