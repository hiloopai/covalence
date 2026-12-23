#![cfg(all(unix, feature = "host"))]

use std::time::Duration;

use covalence_app_relay::{
    Limits,
    host::{Backend, Tunnel, router},
};
use covalence_lib_process::{Argv, Command};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error, client::IntoClientRequest},
};

async fn listen(backend: impl Backend, token: &str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/agent", listener.local_addr().unwrap());
    let app = router(backend, token, Limits::default()).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn a_private_tunnel_uses_separate_credentials_and_admits_one_native_client() {
    let guest = "G".repeat(32);
    let client = "C".repeat(32);
    assert!(Tunnel::new("ws://example.org/agent", &guest).is_err());
    let echo = Command::new(Argv::new(["cat"]).unwrap());
    let url = listen(echo, &guest).await;
    let host = listen(Tunnel::new(&url, &guest).unwrap(), &client).await;
    let request = |token: &str| {
        let mut request = host.as_str().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    };
    let mut browser = request(&client);
    browser
        .headers_mut()
        .insert("origin", "https://example.org".parse().unwrap());
    for (req, status) in [(browser, 403), (request(&guest), 401)] {
        assert!(
            matches!(connect_async(req).await,Err(Error::Http(e)) if e.status().as_u16()==status)
        );
    }
    let (mut socket, _) = connect_async(request(&client)).await.unwrap();
    assert!(
        matches!(connect_async(request(&client)).await,Err(Error::Http(e)) if e.status().as_u16()==409)
    );
    socket.send("test".into()).await.unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .unwrap();
    assert_eq!(echoed.unwrap().unwrap().into_text().unwrap(), "test");
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn the_host_only_starts_authorized_children() {
    use covalence_app_relay::host::Spawn;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let count = Arc::new(AtomicUsize::new(0));
    let launches = count.clone();
    let backend = Spawn(move || {
        let launches = launches.clone();
        async move {
            launches.fetch_add(1, Ordering::SeqCst);
            covalence_lib_process::local::spawn(&Command::new(Argv::new(["cat"]).unwrap()))
        }
    });
    let token = "X".repeat(32);
    let url = listen(backend, &token).await;
    assert!(matches!(connect_async(&url).await, Err(Error::Http(e)) if e.status()==401));
    assert_eq!(count.load(Ordering::SeqCst), 0);

    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    socket.send("authorized".into()).await.unwrap();
    let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message.into_text().unwrap(), "authorized");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    socket.close(None).await.unwrap();
}
