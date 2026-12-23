#![cfg(feature = "webtransport")]

use std::{io::Cursor, sync::Arc, time::Duration};

use covalence_lib_webtransport::{ClientConfig, Endpoint, Identity, ServerConfig, wtransport};
use wtransport::tls::{Sha256Digest, rustls};

fn pinned_client(hash: Sha256Digest) -> Endpoint<wtransport::endpoint::endpoint_side::Client> {
    Endpoint::client(
        ClientConfig::builder()
            .with_bind_address("127.0.0.1:0".parse().unwrap())
            .with_server_certificate_hashes([hash])
            .build(),
    )
    .unwrap()
}

fn server(identity: Identity) -> Endpoint<wtransport::endpoint::endpoint_side::Server> {
    Endpoint::server(
        ServerConfig::builder()
            .with_bind_address("127.0.0.1:0".parse().unwrap())
            .with_identity(identity)
            .build(),
    )
    .unwrap()
}

#[tokio::test]
async fn pinned_webtransport_preserves_http_path_and_transfers_bytes() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let identity = Identity::self_signed(["localhost", "127.0.0.1"]).unwrap();
        let client = pinned_client(identity.certificate_chain().as_slice()[0].hash());
        let server = server(identity);
        let authority = server.local_addr().unwrap().to_string();
        let (accepted, connected) = tokio::join!(
            async {
                let request = server.accept().await.await.unwrap();
                assert_eq!(request.authority(), authority);
                assert_eq!(request.path(), "/session");
                request.accept().await.unwrap()
            },
            client.connect(format!("https://{authority}/session"))
        );
        let connected = connected.unwrap();
        connected.send_datagram(b"sample").unwrap();
        assert_eq!(
            accepted.receive_datagram().await.unwrap().as_ref(),
            b"sample"
        );
        tokio::join!(
            async {
                let (mut send, mut recv) = accepted.accept_bi().await.unwrap();
                let mut request = [0; 4];
                recv.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"ping");
                send.write_all(b"pong").await.unwrap();
                send.finish().await.unwrap();
            },
            async {
                let (mut send, mut recv) = connected.open_bi().await.unwrap().await.unwrap();
                send.write_all(b"ping").await.unwrap();
                send.finish().await.unwrap();
                let mut reply = [0; 4];
                recv.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply, b"pong");
            }
        );
    })
    .await
    .expect("WebTransport exchange timed out");
}

#[tokio::test]
async fn webtransport_rejects_another_identitys_pin() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let server = server(Identity::self_signed(["localhost"]).unwrap());
        let other = Identity::self_signed(["localhost"]).unwrap();
        let client = pinned_client(other.certificate_chain().as_slice()[0].hash());
        let (incoming, outgoing) = tokio::join!(
            async { server.accept().await.await },
            client.connect(format!("https://{}/session", server.local_addr().unwrap()))
        );
        assert!(incoming.is_err());
        assert!(outgoing.is_err());
    })
    .await
    .expect("certificate rejection timed out");
}

fn https_handshake(identity: &Identity, name: &'static str) -> Result<(), rustls::Error> {
    let mut config = wtransport::tls::server::build_default_tls_config(identity.clone_identity());
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut server = rustls::ServerConnection::new(Arc::new(config)).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(
            identity.certificate_chain().as_slice()[0]
                .der()
                .to_vec()
                .into(),
        )
        .unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let mut client = rustls::ClientConnection::new(Arc::new(config), name.try_into().unwrap())?;
    for _ in 0..8 {
        let mut bytes = Vec::new();
        client.write_tls(&mut bytes).unwrap();
        server.read_tls(&mut Cursor::new(bytes)).unwrap();
        server.process_new_packets()?;
        let mut bytes = Vec::new();
        server.write_tls(&mut bytes).unwrap();
        client.read_tls(&mut Cursor::new(bytes)).unwrap();
        client.process_new_packets()?;
        if !client.is_handshaking() && !server.is_handshaking() {
            assert_eq!(client.alpn_protocol(), Some(b"h2".as_slice()));
            return Ok(());
        }
    }
    panic!("TLS handshake did not complete");
}

#[test]
fn identity_can_be_reused_for_https_with_hostname_verification() {
    let identity = Identity::self_signed(["localhost"]).unwrap();
    https_handshake(&identity, "localhost").unwrap();
    assert!(matches!(
        https_handshake(&identity, "unrelated.example"),
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::NotValidForNameContext { .. }
        ))
    ));
}
