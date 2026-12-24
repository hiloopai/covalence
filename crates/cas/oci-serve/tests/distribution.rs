use std::{
    io::{BufRead as _, BufReader, Write as _},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};

#[path = "vectors/serve_model.rs"]
mod serve_model;

use covalence_cas_oci_serve::{Auth, RegistryServer, TokenIssuer};
use covalence_lib_error::BoxError;
use covalence_lib_sqlite::Connection;
use covalence_oci_spec::{Digest, media_type};
use serde_json::{Value, json};
use ureq::{
    Agent, Body,
    http::{Request, Response},
};

struct Fixture {
    origin: String,
    agent: Agent,
    _runtime: tokio::runtime::Runtime,
}

impl Fixture {
    fn start(registry: RegistryServer) -> Result<Self, BoxError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let origin = format!("http://{}", listener.local_addr()?);
        runtime.spawn(Arc::new(registry).serve(listener));
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .new_agent();
        Ok(Self {
            origin,
            agent,
            _runtime: runtime,
        })
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Response<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.origin));
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        self.agent.run(req.body(body).unwrap()).unwrap()
    }

    fn pause_manifest(
        &self,
        path: &str,
        bytes: usize,
        authorization: Option<&str>,
    ) -> Result<BufReader<TcpStream>, BoxError> {
        let addr = self.origin.strip_prefix("http://").unwrap();
        let mut pending = TcpStream::connect(addr)?;
        pending.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(
            pending,
            "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {}\r\nContent-Length: {bytes}\r\nExpect: 100-continue\r\nConnection: close\r\n",
            media_type::OCI_MANIFEST
        )?;
        if let Some(value) = authorization {
            write!(pending, "Authorization: {value}\r\n")?;
        }
        pending.write_all(b"\r\n")?;
        let mut pending = BufReader::new(pending);
        let mut interim = String::new();
        pending.read_line(&mut interim)?;
        assert!(interim.starts_with("HTTP/1.1 100 "), "{interim}");
        interim.clear();
        pending.read_line(&mut interim)?;
        assert_eq!(interim, "\r\n");
        Ok(pending)
    }

    fn upload(&self, repo: &str, bytes: &[u8], auth: &[(&str, &str)]) -> Digest {
        let digest = Digest::sha256(bytes);
        let reply = self.call(
            "POST",
            &format!("/v2/{repo}/blobs/uploads/?digest={digest}"),
            auth,
            bytes,
        );
        assert_eq!(reply.status(), 201);
        assert_eq!(reply.headers()["docker-content-digest"], digest.as_str());
        digest
    }
}

fn location(reply: &Response<Body>) -> &str {
    reply.headers()["location"].to_str().unwrap()
}

fn body(mut reply: Response<Body>) -> Vec<u8> {
    reply.body_mut().read_to_vec().unwrap()
}

fn json_body(reply: Response<Body>) -> Value {
    serde_json::from_slice(&body(reply)).unwrap()
}

fn assert_code(reply: Response<Body>, status: u16, code: &str) {
    assert_eq!(reply.status(), status);
    assert_eq!(json_body(reply)["errors"][0]["code"], code);
}

#[test]
fn blobs_and_persistent_upload_sessions() -> Result<(), BoxError> {
    let dir = tempfile::tempdir()?;
    let registry = Fixture::start(RegistryServer::open(dir.path(), Auth::Anonymous)?)?;
    let ping = registry.call("GET", "/v2/", &[], b"");
    assert_eq!(ping.status(), 200);
    assert_eq!(
        ping.headers()["docker-distribution-api-version"],
        "registry/2.0"
    );

    let digest = registry.upload("a/src", b"hello world", &[]);
    let path = format!("/v2/a/src/blobs/{digest}");
    let get = registry.call("GET", &path, &[], b"");
    assert_eq!(get.status(), 200);
    assert_eq!(get.headers()["docker-content-digest"], digest.as_str());
    assert_eq!(get.headers()["content-length"], "11");
    assert_eq!(body(get), b"hello world");
    let head = registry.call("HEAD", &path, &[], b"");
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["docker-content-digest"], digest.as_str());
    assert_eq!(head.headers()["content-length"], "11");
    assert!(body(head).is_empty());
    for range in ["bytes=0-1", "bytes=123-456"] {
        let head = registry.call("HEAD", &path, &[("range", range)], b"");
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers()["content-length"], "11");
        assert_eq!(head.headers()["docker-content-digest"], digest.as_str());
        assert!(!head.headers().contains_key("content-range"));
        assert!(body(head).is_empty());
    }
    for (range, expected, content_range) in [
        ("bytes=1-4", &b"ello"[..], "bytes 1-4/11"),
        ("bytes=6-", &b"world"[..], "bytes 6-10/11"),
        ("bytes=-5", &b"world"[..], "bytes 6-10/11"),
    ] {
        let reply = registry.call("GET", &path, &[("range", range)], b"");
        assert_eq!(reply.status(), 206);
        assert_eq!(reply.headers()["content-range"], content_range);
        assert!(!reply.headers().contains_key("docker-content-digest"));
        assert_eq!(body(reply), expected);
    }
    let reply = registry.call("GET", &path, &[("range", "bytes=100-120")], b"");
    assert_eq!(reply.status(), 416);
    assert_eq!(reply.headers()["content-range"], "bytes */11");

    assert_code(
        registry.call("GET", &format!("/v2/a/dst/blobs/{digest}"), &[], b""),
        404,
        "BLOB_UNKNOWN",
    );
    let mount = registry.call(
        "POST",
        &format!("/v2/a/dst/blobs/uploads/?mount={digest}&from=a/src"),
        &[],
        b"",
    );
    assert_eq!(mount.status(), 201);
    assert_eq!(mount.headers()["docker-content-digest"], digest.as_str());
    assert_eq!(location(&mount), format!("/v2/a/dst/blobs/{digest}"));
    assert_eq!(registry.call("DELETE", &path, &[], b"").status(), 202);
    assert_eq!(registry.call("HEAD", &path, &[], b"").status(), 404);
    assert_code(
        registry.call("GET", &path, &[("range", "bytes=0-1")], b""),
        404,
        "BLOB_UNKNOWN",
    );
    assert_eq!(
        body(registry.call("GET", location(&mount), &[], b"")),
        b"hello world"
    );

    let reply = registry.call("POST", "/v2/a/src/blobs/uploads/", &[], b"");
    assert_eq!(reply.status(), 202);
    let upload = location(&reply).to_owned();
    let status = registry.call("GET", &upload, &[], b"");
    assert_eq!(status.status(), 204);
    let reply = registry.call("PATCH", &upload, &[("content-range", "0-2")], b"foo");
    assert_eq!(reply.status(), 202);
    assert_eq!(reply.headers()["range"], "0-2");
    let invalid = registry.call("PATCH", &upload, &[("content-range", "7-9")], b"bad");
    assert_eq!(invalid.status(), 416);
    assert_eq!(invalid.headers()["range"], "0-2");
    assert_code(
        registry.call("GET", &upload.replace("/a/src/", "/a/dst/"), &[], b""),
        404,
        "BLOB_UPLOAD_UNKNOWN",
    );
    drop(registry);

    let registry = Fixture::start(RegistryServer::open(dir.path(), Auth::Anonymous)?)?;
    let status = registry.call("GET", &upload, &[], b"");
    assert_eq!(status.status(), 204);
    assert_eq!(status.headers()["range"], "0-2");
    let wrong = format!("{upload}?digest={digest}");
    assert_code(
        registry.call("PUT", &wrong, &[("content-range", "3-5")], b"bar"),
        400,
        "DIGEST_INVALID",
    );
    let correct = Digest::sha256(b"foobar");
    let reply = registry.call(
        "PUT",
        &format!("{upload}?digest={correct}"),
        &[("content-range", "3-5")],
        b"bar",
    );
    assert_eq!(reply.status(), 201);
    assert_eq!(
        body(registry.call("GET", location(&reply), &[], b"")),
        b"foobar"
    );
    assert_code(
        registry.call("GET", &upload, &[], b""),
        404,
        "BLOB_UPLOAD_UNKNOWN",
    );

    let pending = registry.call(
        "POST",
        &format!("/v2/a/src/blobs/uploads/?mount={digest}"),
        &[],
        b"",
    );
    assert_eq!(pending.status(), 202);
    assert_eq!(
        registry
            .call("DELETE", location(&pending), &[], b"")
            .status(),
        204
    );
    assert_code(
        registry.call("DELETE", location(&pending), &[], b""),
        404,
        "BLOB_UPLOAD_UNKNOWN",
    );
    Ok(())
}

#[test]
fn blob_ranges_clip_at_eof_and_reject_multiple_or_invalid_ranges() -> Result<(), BoxError> {
    let registry = Fixture::start(RegistryServer::memory(Auth::Anonymous)?)?;
    let digest = registry.upload("repo", b"abcde", &[]);
    let path = format!("/v2/repo/blobs/{digest}");
    for (range, expected, bounds) in [
        ("bytes=0-0", "a", "0-0"),
        ("bytes=4-", "e", "4-4"),
        ("bytes=3-99", "de", "3-4"),
        ("bytes=-99", "abcde", "0-4"),
    ] {
        let reply = registry.call("GET", &path, &[("range", range)], b"");
        assert_eq!(reply.status(), 206);
        assert_eq!(
            reply.headers()["content-range"],
            format!("bytes {bounds}/5")
        );
        assert_eq!(
            reply.headers()["content-length"],
            expected.len().to_string()
        );
        assert_eq!(reply.headers()["accept-ranges"], "bytes");
        assert!(!reply.headers().contains_key("docker-content-digest"));
        assert_eq!(body(reply), expected.as_bytes());
    }
    for range in [
        "bytes=0-1,3-4",
        "bytes=5-",
        "bytes=2-1",
        "bytes=-0",
        "bytes=-",
        "bytes=+1-2",
        "items=0-1",
    ] {
        let reply = registry.call("GET", &path, &[("range", range)], b"");
        assert_eq!(reply.headers()["content-range"], "bytes */5");
        assert_code(reply, 416, "RANGE_INVALID");
    }
    assert_code(
        registry.call(
            "GET",
            &path,
            &[("range", "bytes=0-1"), ("range", "bytes=3-4")],
            b"",
        ),
        416,
        "RANGE_INVALID",
    );
    let empty = registry.upload("repo", b"", &[]);
    let reply = registry.call(
        "GET",
        &format!("/v2/repo/blobs/{empty}"),
        &[("range", "bytes=0-")],
        b"",
    );
    assert_eq!(reply.headers()["content-range"], "bytes */0");
    assert_code(reply, 416, "RANGE_INVALID");
    Ok(())
}

#[test]
fn manifest_membership_tags_and_referrers_are_repository_scoped() -> Result<(), BoxError> {
    let registry = Fixture::start(RegistryServer::memory(Auth::Anonymous)?)?;
    let config = registry.upload("team/image", b"{}", &[]);
    assert_code(
        registry.call(
            "GET",
            "/v2/team/image/manifests/.INVALID_MANIFEST_NAME",
            &[],
            b"",
        ),
        404,
        "MANIFEST_UNKNOWN",
    );
    let pending = registry.call("GET", "/v2/team/image/tags/list", &[], b"");
    assert_eq!(pending.status(), 200);
    assert_eq!(json_body(pending)["tags"], json!([]));
    assert_code(
        registry.call("GET", "/v2/missing/tags/list", &[], b""),
        404,
        "NAME_UNKNOWN",
    );
    let manifest = format!(
        "{{ \"schemaVersion\":2, \"config\":{{\"mediaType\":\"application/vnd.oci.empty.v1+json\",\"size\":2,\"digest\":\"{config}\"}}, \"layers\":[] }}\n"
    );
    let put = |repo: &str, target: &str, bytes: &[u8], media: &str| {
        registry.call(
            "PUT",
            &format!("/v2/{repo}/manifests/{target}"),
            &[("content-type", media)],
            bytes,
        )
    };
    assert_code(
        put(
            "other/image",
            "z",
            manifest.as_bytes(),
            media_type::OCI_MANIFEST,
        ),
        400,
        "MANIFEST_BLOB_UNKNOWN",
    );
    let published = put(
        "team/image",
        "z",
        manifest.as_bytes(),
        media_type::OCI_MANIFEST,
    );
    assert_eq!(published.status(), 201);
    let digest = Digest::sha256(manifest.as_bytes());
    assert_eq!(
        published.headers()["docker-content-digest"],
        digest.as_str()
    );
    let original = location(&published);
    assert_eq!(original, format!("/v2/team/image/manifests/{digest}"));
    assert_eq!(
        put(
            "team/image",
            "a",
            manifest.as_bytes(),
            media_type::OCI_MANIFEST
        )
        .status(),
        201
    );
    let get = registry.call("GET", "/v2/team/image/manifests/z", &[], b"");
    assert_eq!(get.headers()["content-type"], media_type::OCI_MANIFEST);
    assert_eq!(get.headers()["docker-content-digest"], digest.as_str());
    assert_eq!(body(get), manifest.as_bytes());
    let head = registry.call("HEAD", original, &[], b"");
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], manifest.len().to_string());
    assert!(body(head).is_empty());
    let index = json!({"schemaVersion":2,"manifests":[{"mediaType":media_type::OCI_MANIFEST,"digest":digest,"size":manifest.len()}]}).to_string();
    assert_code(
        put(
            "other/image",
            "whole",
            index.as_bytes(),
            media_type::OCI_INDEX,
        ),
        400,
        "MANIFEST_BLOB_UNKNOWN",
    );
    assert_eq!(
        put(
            "team/image",
            "whole",
            index.as_bytes(),
            media_type::OCI_INDEX
        )
        .status(),
        201
    );

    let tags = registry.call("GET", "/v2/team/image/tags/list?n=1", &[], b"");
    assert!(tags.headers()["link"].to_str()?.contains("last=a"));
    assert_eq!(json_body(tags)["tags"], json!(["a"]));
    let tags = registry.call("GET", "/v2/team/image/tags/list?n=2&last=a", &[], b"");
    assert_eq!(json_body(tags)["tags"], json!(["whole", "z"]));

    let subject = Digest::sha256(b"not a member");
    let artifact = "application/example.sbom";
    let referrer = json!({
        "schemaVersion":2, "artifactType":artifact, "annotations":{"some":"value"},
        "subject":{"mediaType":media_type::OCI_MANIFEST,"size":12,"digest":subject},
        "config":{"mediaType":"application/vnd.oci.empty.v1+json","digest":config,"size":2},"layers":[]
    }).to_string();
    let posted = put(
        "team/image",
        "ref",
        referrer.as_bytes(),
        media_type::OCI_MANIFEST,
    );
    assert_eq!(posted.status(), 201);
    assert_eq!(posted.headers()["oci-subject"], subject.as_str());
    let referrer_index = json!({
        "schemaVersion":2,"artifactType":artifact,"manifests":[],
        "subject":{"mediaType":media_type::OCI_MANIFEST,"size":12,"digest":subject}
    })
    .to_string();
    assert_eq!(
        put(
            "team/image",
            "index-ref",
            referrer_index.as_bytes(),
            media_type::OCI_INDEX
        )
        .status(),
        201
    );
    let refs_path = format!("/v2/team/image/referrers/{subject}");
    let result = registry.call(
        "GET",
        &format!("{refs_path}?artifactType={artifact}&n=1"),
        &[],
        b"",
    );
    assert_eq!(result.status(), 200);
    assert_eq!(result.headers()["content-type"], media_type::OCI_INDEX);
    assert_eq!(result.headers()["oci-filters-applied"], "artifactType");
    let link = result.headers()["link"]
        .to_str()?
        .split_once('>')
        .unwrap()
        .0[1..]
        .to_owned();
    let first = json_body(result)["manifests"][0].clone();
    let other = json_body(registry.call("GET", &link, &[], b""))["manifests"][0].clone();
    assert_ne!(first["digest"], other["digest"]);
    assert_eq!(first["artifactType"], artifact);
    assert_eq!(other["artifactType"], artifact);
    let empty = registry.call(
        "GET",
        &format!("{refs_path}?artifactType=missing"),
        &[],
        b"",
    );
    assert_eq!(empty.status(), 200);
    assert_eq!(json_body(empty)["manifests"], json!([]));
    let empty = registry.call(
        "GET",
        &format!("/v2/other/image/referrers/{subject}"),
        &[],
        b"",
    );
    assert_eq!(empty.status(), 200);
    assert_eq!(json_body(empty)["manifests"], json!([]));
    assert_code(
        registry.call("GET", "/v2/other/image/referrers/invalid", &[], b""),
        400,
        "DIGEST_INVALID",
    );

    registry.upload("other/image", b"{}", &[]);
    assert_eq!(
        put(
            "other/image",
            "z",
            manifest.as_bytes(),
            media_type::OCI_MANIFEST
        )
        .status(),
        201
    );
    assert_eq!(
        registry
            .call("DELETE", "/v2/team/image/manifests/z", &[], b"")
            .status(),
        202
    );
    assert_code(
        registry.call("GET", "/v2/team/image/manifests/z", &[], b""),
        404,
        "MANIFEST_UNKNOWN",
    );
    assert_eq!(registry.call("GET", original, &[], b"").status(), 200);
    assert_eq!(registry.call("DELETE", original, &[], b"").status(), 202);
    assert_code(
        registry.call("GET", "/v2/team/image/manifests/a", &[], b""),
        404,
        "MANIFEST_UNKNOWN",
    );
    assert_eq!(
        registry
            .call("GET", "/v2/other/image/manifests/z", &[], b"")
            .status(),
        200
    );
    Ok(())
}

#[test]
fn authorization_is_first_and_mounts_do_not_leak_source_membership() -> Result<(), BoxError> {
    let issuer = TokenIssuer::new(
        b"test-only-key-with-at-least-32-bytes",
        "https://example.test/token",
        "fixture",
    )?;
    let token = |scopes: &[&str]| {
        let scopes = scopes
            .iter()
            .map(|scope| scope.to_string())
            .collect::<Vec<_>>();
        format!(
            "Bearer {}",
            issuer.issue(&scopes, Duration::from_secs(300)).unwrap()
        )
    };
    let src = token(&["repository:src:push,pull"]);
    let dst = token(&["repository:dst:push,pull"]);
    let both = token(&["repository:dst:push,pull", "repository:src:pull"]);
    let expired = format!(
        "Bearer {}",
        issuer.issue(&["repository:src:pull".into()], Duration::ZERO)?
    );
    let dir = tempfile::tempdir()?;
    let registry = Fixture::start(RegistryServer::open(dir.path(), Auth::Bearer(issuer))?)?;
    let refs = Connection::open(dir.path().join("refs.db"))?;
    let digest = registry.upload("src", b"private", &[("authorization", &src)]);
    let range = |repo: &str, token: &str| {
        registry.call(
            "GET",
            &format!("/v2/{repo}/blobs/{digest}"),
            &[("authorization", token), ("range", "bytes=0-2")],
            b"",
        )
    };
    assert_eq!(body(range("src", &src)), b"pri");
    assert_code(range("src", &dst), 403, "DENIED");
    assert_code(range("dst", &dst), 404, "BLOB_UNKNOWN");
    for repo in ["src", "unknown"] {
        for digest in [digest.to_string(), "malformed".into()] {
            for path in [
                format!("/v2/{repo}/blobs/{digest}"),
                format!("/v2/{repo}/referrers/{digest}"),
                format!("/v2/{repo}/manifests/{digest}"),
                format!("/v2/{repo}/tags/list"),
            ] {
                let unauth = registry.call("GET", &path, &[], b"");
                assert!(
                    unauth.headers()["www-authenticate"]
                        .to_str()?
                        .starts_with("Bearer ")
                );
                assert_code(unauth, 401, "UNAUTHORIZED");
                assert_code(
                    registry.call("GET", &path, &[("authorization", &dst)], b""),
                    403,
                    "DENIED",
                );
            }
        }
    }
    assert_code(
        registry.call(
            "GET",
            &format!("/v2/src/blobs/{digest}"),
            &[("authorization", &expired)],
            b"",
        ),
        401,
        "UNAUTHORIZED",
    );
    let path = format!("/v2/dst/blobs/uploads/?mount={digest}&from=src");
    assert_code(
        registry.call("POST", &path, &[("authorization", &src)], b""),
        403,
        "DENIED",
    );
    let opened: i64 =
        refs.query_one_with("SELECT COUNT(*) FROM uploads", (), |row| row.column(0))?;
    assert_eq!(opened, 0);
    for source in [Some("src"), Some("missing"), None] {
        let from = source
            .map(|name| format!("&from={name}"))
            .unwrap_or_default();
        let reply = registry.call(
            "POST",
            &format!("/v2/dst/blobs/uploads/?mount={digest}{from}"),
            &[("authorization", &dst)],
            b"",
        );
        assert_eq!(reply.status(), 202);
        assert!(!reply.headers().contains_key("docker-content-digest"));
        assert_eq!(
            registry
                .call("GET", location(&reply), &[("authorization", &src)], b"")
                .status(),
            403
        );
    }
    assert_code(
        registry.call(
            "GET",
            &format!("/v2/dst/blobs/{digest}"),
            &[("authorization", &dst)],
            b"",
        ),
        404,
        "BLOB_UNKNOWN",
    );
    let reply = registry.call("POST", &path, &[("authorization", &both)], b"");
    assert_eq!(reply.status(), 201);
    assert_eq!(
        body(registry.call("GET", location(&reply), &[("authorization", &dst)], b"")),
        b"private"
    );
    assert_code(
        registry.call("DELETE", location(&reply), &[("authorization", &dst)], b""),
        403,
        "DENIED",
    );
    Ok(())
}

#[test]
fn corrupt_cas_bytes_never_leave_on_full_head_or_range_reads() -> Result<(), BoxError> {
    let dir = tempfile::tempdir()?;
    let registry = Fixture::start(RegistryServer::open(dir.path(), Auth::Anonymous)?)?;
    let digest = registry.upload("repo", b"correct content", &[]);
    let db = Connection::open(dir.path().join("cas.db"))?;
    assert_eq!(
        db.execute_changed(
            "UPDATE blobs SET data=?1 WHERE data=?2",
            (b"corrupt content", b"correct content")
        )?,
        1
    );
    let path = format!("/v2/repo/blobs/{digest}");
    assert_code(registry.call("GET", &path, &[], b""), 500, "UNKNOWN");
    // Verification precedes range selection even for an unsatisfiable range.
    for range in ["bytes=0-2", "bytes=99-"] {
        assert_code(
            registry.call("GET", &path, &[("range", range)], b""),
            500,
            "UNKNOWN",
        );
    }
    assert_eq!(registry.call("HEAD", &path, &[], b"").status(), 500);

    // A failed verification must not poison the cache. Repair, then corrupt
    // the source again: only ranges may reuse the original checked bytes.
    db.execute(
        "UPDATE blobs SET data=?1 WHERE data=?2",
        (b"correct content", b"corrupt content"),
    )?;
    let range = |text: &str| registry.call("GET", &path, &[("range", text)], b"");
    assert_eq!(body(range("bytes=0-2")), b"cor");
    db.execute(
        "UPDATE blobs SET data=?1 WHERE data=?2",
        (b"corrupt content", b"correct content"),
    )?;
    let reply = range("bytes=4-6");
    assert_eq!(reply.status(), 206);
    assert_eq!(body(reply), b"ect");
    assert_code(registry.call("GET", &path, &[], b""), 500, "UNKNOWN");
    assert_eq!(registry.call("HEAD", &path, &[], b"").status(), 500);
    Ok(())
}

#[test]
fn concurrent_chunks_do_not_overwrite_each_other() -> Result<(), BoxError> {
    let registry = Fixture::start(RegistryServer::memory(Auth::Anonymous)?)?;
    let start = registry.call("POST", "/v2/race/blobs/uploads/", &[], b"");
    let path = location(&start);
    let mut statuses = std::thread::scope(|scope| {
        let left = scope.spawn(|| {
            registry
                .call("PATCH", path, &[("content-range", "0-2")], b"one")
                .status()
        });
        let right = scope.spawn(|| {
            registry
                .call("PATCH", path, &[("content-range", "0-2")], b"two")
                .status()
        });
        [
            left.join().unwrap().as_u16(),
            right.join().unwrap().as_u16(),
        ]
    });
    statuses.sort_unstable();
    assert_eq!(statuses, [202, 416]);
    let status = registry.call("GET", path, &[], b"");
    assert_eq!(status.headers()["range"], "0-2");
    let first = registry.call(
        "PUT",
        &format!("{path}?digest={}", Digest::sha256(b"one")),
        &[],
        b"",
    );
    if first.status() == 400 {
        assert_eq!(
            registry
                .call(
                    "PUT",
                    &format!("{path}?digest={}", Digest::sha256(b"two")),
                    &[],
                    b""
                )
                .status(),
            201
        );
    } else {
        assert_eq!(first.status(), 201);
    }
    Ok(())
}

#[test]
fn stale_tag_writer_cannot_publish_membership_or_replace_the_winner() -> Result<(), BoxError> {
    use std::io::Read as _;

    let dir = tempfile::tempdir()?;
    let registry = Fixture::start(RegistryServer::open(dir.path(), Auth::Anonymous)?)?;
    let config = registry.upload("race", b"{}", &[]);
    let manifest = |edition| {
        json!({
            "schemaVersion":2,
            "annotations":{"edition":edition},
            "config":{"mediaType":"application/vnd.oci.empty.v1+json","size":2,"digest":config},
            "layers":[]
        })
        .to_string()
    };
    let losing = manifest("loser");
    let winning = manifest("winner");
    let losing_digest = Digest::sha256(losing.as_bytes());
    let winning_digest = Digest::sha256(winning.as_bytes());
    let mut pending = registry.pause_manifest("/v2/race/manifests/live", losing.len(), None)?;

    let winner = registry.call(
        "PUT",
        "/v2/race/manifests/live",
        &[("content-type", media_type::OCI_MANIFEST)],
        winning.as_bytes(),
    );
    assert_eq!(winner.status(), 201);
    let db = Connection::open(dir.path().join("refs.db"))?;
    let authority = || {
        db.query_one_with("SELECT root FROM rosetta WHERE id=0", (), |row| {
            row.column::<String>(0)
        })
    };
    let root = authority()?;
    pending.get_mut().write_all(losing.as_bytes())?;
    let mut rejected = String::new();
    pending.read_to_string(&mut rejected)?;
    assert!(rejected.starts_with("HTTP/1.1 409 "), "{rejected}");
    assert!(rejected.contains("TAG_CONFLICT"));
    assert_eq!(authority()?, root);
    let tag = registry.call("GET", "/v2/race/manifests/live", &[], b"");
    assert_eq!(
        tag.headers()["docker-content-digest"],
        winning_digest.as_str()
    );
    assert_code(
        registry.call(
            "GET",
            &format!("/v2/race/manifests/{losing_digest}"),
            &[],
            b"",
        ),
        404,
        "MANIFEST_UNKNOWN",
    );
    Ok(())
}

#[test]
fn tag_pages_use_case_folded_order_and_keep_case_aliases() -> Result<(), BoxError> {
    let registry = Fixture::start(RegistryServer::memory(Auth::Anonymous)?)?;
    let config = registry.upload("tags", b"{}", &[]);
    let manifest = json!({
        "schemaVersion":2,
        "config":{"mediaType":"application/vnd.oci.empty.v1+json","size":2,"digest":config},
        "layers":[]
    })
    .to_string();
    for tag in ["a", "aa", "b", "Z", "A", "B"] {
        assert_eq!(
            registry
                .call(
                    "PUT",
                    &format!("/v2/tags/manifests/{tag}"),
                    &[("content-type", media_type::OCI_MANIFEST)],
                    manifest.as_bytes()
                )
                .status(),
            201
        );
    }
    let mut next = Some("/v2/tags/tags/list?n=1".to_owned());
    let mut tags = Vec::new();
    while let Some(path) = next.take() {
        assert!(tags.len() < 7);
        let page = registry.call("GET", &path, &[], b"");
        assert_eq!(page.status(), 200);
        next = page
            .headers()
            .get("link")
            .map(|link| link.to_str().unwrap().split_once('>').unwrap().0[1..].to_owned());
        tags.push(json_body(page)["tags"][0].as_str().unwrap().to_owned());
    }
    assert_eq!(tags, ["A", "a", "aa", "B", "b", "Z"]);
    Ok(())
}
