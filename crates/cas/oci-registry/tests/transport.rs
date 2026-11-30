use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use covalence_cas_oci::{ImageError, Source};
use covalence_cas_oci_registry::{
    Anonymous, Credential, Credentials, Error, Registry, RegistryConfig, RegistryReference,
};
use covalence_lib_error::BoxError;
use covalence_oci_spec::{Descriptor, Digest, media_type};
use serde_json::json;

struct Wire {
    addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl Wire {
    fn start(f: impl Fn(&str, &str) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.is_empty() {
                    return;
                }
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    headers.push_str(&line.to_ascii_lowercase());
                }
                let reply = f(line.split(' ').nth(1).unwrap(), &headers);
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        Self {
            addr,
            thread: Some(thread),
        }
    }

    fn reference(&self) -> RegistryReference {
        format!("{}/team/demo:latest", self.addr).parse().unwrap()
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.addr));
        if let Err(panic) = self.thread.take().unwrap().join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

fn response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn descriptor(bytes: &[u8]) -> Descriptor {
    serde_json::from_value(json!({
        "mediaType":"application/octet-stream","size":bytes.len(),"digest":Digest::sha256(bytes)
    }))
    .unwrap()
}

struct BasicFixture;
impl Credentials for BasicFixture {
    fn get(&self, _host: &str) -> Result<Option<Credential>, Error> {
        Ok(Some(Credential::Basic {
            username: "fixture".into(),
            password: "fixture-password".into(),
        }))
    }
}

fn client(credentials: impl Credentials + 'static) -> Registry {
    Registry::new(
        RegistryConfig::default().insecure_http(true),
        Arc::new(credentials),
    )
}

fn read_source(
    client: &Registry,
    reference: &RegistryReference,
    descriptor: &Descriptor,
) -> Result<Vec<u8>, ImageError> {
    let mut source = client.source(reference);
    let mut body = source.open(descriptor)?;
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes)
        .map_err(|source| ImageError::Transfer {
            source: Box::new(source),
        })?;
    Ok(bytes)
}

#[test]
fn credentials_never_follow_blob_redirects_or_descriptor_urls() -> Result<(), BoxError> {
    let vectors: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../../../formal/models/RegistryOrigin/vectors/registry-origin.json"
    ))?;
    let credential_expected = |name: &str| {
        vectors
            .iter()
            .find(|vector| vector["name"] == name)
            .and_then(|vector| vector["result"]["credential"].as_bool())
            .expect("credential expectation for approved loopback destination")
    };
    let redirect_credential = credential_expected("explicit HTTP loopback fixture");
    let descriptor_credential = credential_expected("explicit HTTP loopback descriptor fixture");
    let received = Arc::new(AtomicUsize::new(0));
    let requests = received.clone();
    let external = Wire::start(move |path, headers| {
        let expected = if path.ends_with("/alternate") {
            descriptor_credential
        } else {
            redirect_credential
        };
        assert_eq!(headers.contains("authorization"), expected);
        requests.fetch_add(1, Ordering::Relaxed);
        response("200 OK", "", "contents")
    });
    let cdn = external.addr;
    let redirect = Wire::start(move |_, headers| {
        if headers.contains("authorization: basic ") {
            response(
                "307 Temporary Redirect",
                &format!("Location: http://{cdn}/blob\r\n"),
                "",
            )
        } else {
            response(
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"fixture\"\r\n",
                "",
            )
        }
    });
    let unconfigured = client(BasicFixture);
    let mut descriptor = descriptor(b"contents");
    assert!(read_source(&unconfigured, &redirect.reference(), &descriptor).is_err());
    assert_eq!(received.load(Ordering::Relaxed), 0);
    let config = RegistryConfig::default()
        .insecure_http(true)
        .trust_blob_redirect(redirect.reference().registry(), &format!("http://{cdn}"))?;
    let redirect_client = Registry::new(config.clone(), Arc::new(BasicFixture));
    assert_eq!(
        read_source(&redirect_client, &redirect.reference(), &descriptor)?,
        b"contents"
    );
    let missing = Wire::start(|_, headers| {
        if headers.contains("authorization: basic ") {
            response("404 Not Found", "", "")
        } else {
            response(
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"fixture\"\r\n",
                "",
            )
        }
    });
    descriptor.urls = vec![format!("http://{cdn}/alternate")];
    let config =
        config.trust_blob_redirect(missing.reference().registry(), &format!("http://{cdn}"))?;
    let redirect_only = Registry::new(config.clone(), Arc::new(BasicFixture));
    assert!(matches!(
        read_source(&redirect_only, &missing.reference(), &descriptor),
        Err(ImageError::NotFound { .. })
    ));
    assert_eq!(received.load(Ordering::Relaxed), 1);
    let client = Registry::new(
        config.trust_descriptor_url(missing.reference().registry(), &format!("http://{cdn}"))?,
        Arc::new(BasicFixture),
    );
    assert_eq!(
        read_source(&client, &missing.reference(), &descriptor)?,
        b"contents"
    );
    assert_eq!(received.load(Ordering::Relaxed), 2);
    let untrusted = Wire::start(move |_, _| {
        response(
            "401 Unauthorized",
            &format!(
                "WWW-Authenticate: Bearer realm=\"http://{cdn}/steal\",service=\"fixture\"\r\n"
            ),
            "",
        )
    });
    assert!(matches!(
        client.resolve(&untrusted.reference()),
        Err(Error::UntrustedLocation)
    ));
    assert_eq!(received.load(Ordering::Relaxed), 2);
    Ok(())
}

#[test]
fn retry_after_and_referrers_tag_fallback() -> Result<(), BoxError> {
    let subject = Digest::sha256(b"subject");
    let referrer = Digest::sha256(b"referrer");
    let index = json!({"schemaVersion":2,"mediaType":media_type::OCI_INDEX,
        "manifests":[{"digest":referrer,"size":8,"mediaType":media_type::OCI_MANIFEST,"artifactType":"test/type"}]}).to_string();
    let tag = format!("/v2/team/demo/manifests/sha256-{}", subject.encoded());
    let tries = Arc::new(AtomicUsize::new(0));
    let attempts = tries.clone();
    let registry = Wire::start(move |path, _| {
        if path == tag {
            return response(
                "200 OK",
                &format!("Content-Type: {}\r\n", media_type::OCI_INDEX),
                &index,
            );
        }
        assert!(path.starts_with("/v2/team/demo/referrers/"));
        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            return response("429 Too Many Requests", "Retry-After: 0\r\n", "");
        }
        response("404 Not Found", "", "")
    });
    let client = client(Anonymous);
    let refs = client.referrers(&registry.reference(), &subject, Some("test/type"))?;
    assert_eq!(refs[0].digest, referrer);
    assert_eq!(tries.load(Ordering::Relaxed), 2);
    assert!(
        client
            .referrers(&registry.reference(), &subject, Some("other"))?
            .is_empty()
    );
    Ok(())
}

#[test]
fn wrong_size_wrong_hash_and_truncated_stream_are_distinct() {
    let descriptor = descriptor(b"contents");
    let client = client(Anonymous);
    for (reply, expected) in [
        (response("200 OK", "", "short"), "size"),
        (response("200 OK", "", "wrong!!!"), "digest"),
        (
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 8\r\n\r\ncut".into(),
            "truncated",
        ),
    ] {
        let registry = Wire::start(move |_, _| reply.clone());
        let error = read_source(&client, &registry.reference(), &descriptor).unwrap_err();
        let ImageError::Transfer { source } = error else {
            panic!("{error}")
        };
        let reason = match *source.downcast::<Error>().unwrap() {
            Error::Size { .. } => "size",
            Error::Digest { .. } => "digest",
            Error::Truncated { .. } => "truncated",
            other => panic!("{other}"),
        };
        assert_eq!(reason, expected);
    }
}

#[test]
fn resumes_a_truncated_blob_and_checks_the_assembled_digest() -> Result<(), BoxError> {
    let registry = Wire::start(|_, headers| {
        if headers.contains("range: bytes=3-") {
            return response(
                "206 Partial Content",
                "Content-Range: bytes 3-7/8\r\n",
                "tents",
            );
        }
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 8\r\n\r\ncon".into()
    });
    assert_eq!(
        read_source(
            &client(Anonymous),
            &registry.reference(),
            &descriptor(b"contents")
        )?,
        b"contents"
    );
    Ok(())
}

#[test]
fn an_approved_https_origin_cannot_connect_to_loopback() -> Result<(), BoxError> {
    let outbound = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = outbound.local_addr()?;
    outbound.set_nonblocking(true)?;
    let registry = Wire::start(move |_, _| {
        response(
            "307 Redirect",
            &format!("Location: https://localhost:{}/blob\r\n", addr.port()),
            "",
        )
    });
    let config = RegistryConfig::default()
        .insecure_http(true)
        .trust_blob_redirect(
            registry.reference().registry(),
            &format!("https://localhost:{}", addr.port()),
        )?;
    let client = Registry::new(config, Arc::new(Anonymous));
    let result = read_source(&client, &registry.reference(), &descriptor(b"contents"));
    assert!(
        matches!(result, Err(ImageError::Transfer { source }) if matches!(source.downcast_ref::<Error>(), Some(Error::UntrustedLocation)))
    );
    assert_eq!(
        outbound.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn token_exchange_requires_the_pinned_realm_and_service() -> Result<(), BoxError> {
    let called = Arc::new(AtomicUsize::new(0));
    let attempts = called.clone();
    let realm = Wire::start(move |path, headers| {
        assert!(path.starts_with("/token?"));
        assert!(path.contains("service=correct"));
        assert!(path.contains("scope=repository%3Ateam%2Fdemo%3Apull"));
        assert!(headers.contains("authorization: basic "));
        attempts.fetch_add(1, Ordering::Relaxed);
        response(
            "200 OK",
            "",
            r#"{"token":"fixture-token","expires_in":300}"#,
        )
    });
    let addr = realm.addr;
    for (path, service, allowed) in [
        ("/steal", "correct", false),
        ("/token", "wrong", false),
        ("/token", "correct", true),
    ] {
        let publisher = Wire::start(move |_, headers| {
            if headers.contains("authorization: bearer fixture-token") {
                return response("200 OK", "", "contents");
            }
            response(
                "401 Unauthorized",
                &format!(
                    "WWW-Authenticate: Bearer realm=\"http://{addr}{path}\",service=\"{service}\"\r\n"
                ),
                "",
            )
        });
        let config = RegistryConfig::default().insecure_http(true).trust_realm(
            publisher.reference().registry(),
            &format!("http://{addr}/token"),
            "correct",
        )?;
        let client = Registry::new(config, Arc::new(BasicFixture));
        let desc = descriptor(b"contents");
        if allowed {
            assert_eq!(
                read_source(&client, &publisher.reference(), &desc)?,
                b"contents"
            );
            assert_eq!(
                read_source(&client, &publisher.reference(), &desc)?,
                b"contents"
            );
            assert_eq!(called.load(Ordering::Relaxed), 1);
        } else {
            assert!(read_source(&client, &publisher.reference(), &desc).is_err());
            assert_eq!(called.load(Ordering::Relaxed), 0);
        }
    }
    Ok(())
}

#[test]
fn an_alternate_canonical_digest_does_not_replace_descriptor_verification() -> Result<(), BoxError>
{
    let alternate = Digest::of(covalence_oci_spec::Algorithm::Sha512, b"contents");
    let registry = Wire::start(move |_, _| {
        response(
            "200 OK",
            &format!("Docker-Content-Digest: {alternate}\r\n"),
            "contents",
        )
    });
    let client = client(Anonymous);
    assert_eq!(
        read_source(&client, &registry.reference(), &descriptor(b"contents"))?,
        b"contents"
    );
    assert!(read_source(&client, &registry.reference(), &descriptor(b"wrong!!!")).is_err());
    Ok(())
}
