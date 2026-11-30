// Shared with the Distribution tests so replay uses their real HTTP listener.
use std::{
    io::{Read as _, Write as _},
    time::Duration,
};

use super::{
    Auth, Body, BoxError, Connection, Digest, Fixture, RegistryServer, Response, TokenIssuer,
    Value, assert_code, body, json, json_body, media_type,
};

fn text<'a>(vector: &'a Value, key: &str) -> &'a str {
    vector[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}: {vector}"))
}

fn repo(id: u64) -> &'static str {
    match id {
        1 => "source",
        2 => "destination",
        3 => "warehouse",
        4 => "unknown",
        _ => panic!("unknown model repository {id}"),
    }
}

struct Rig {
    wire: Fixture,
    dir: tempfile::TempDir,
    issuer: TokenIssuer,
}

impl Rig {
    fn start() -> Result<Self, BoxError> {
        let dir = tempfile::tempdir()?;
        let issuer = TokenIssuer::new(
            b"test-only-key-with-at-least-32-bytes",
            "https://example.test/token",
            "fixture",
        )?;
        let wire = Fixture::start(RegistryServer::open(
            dir.path(),
            Auth::Bearer(issuer.clone()),
        )?)?;
        Ok(Self { wire, dir, issuer })
    }

    fn token(&self, scopes: &[String]) -> String {
        format!(
            "Bearer {}",
            self.issuer.issue(scopes, Duration::from_secs(60)).unwrap()
        )
    }

    fn auth(&self, grant: &str, repository: &str, action: &str) -> Option<String> {
        match grant {
            "anonymous" => None,
            "denied" => Some(self.token(&[])),
            "allowed" => Some(self.token(&[format!("repository:{repository}:{action}")])),
            _ => panic!("unknown grant {grant}"),
        }
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        headers: &[(&str, &str)],
        bytes: &[u8],
    ) -> Response<Body> {
        let mut headers = headers.to_vec();
        if let Some(auth) = auth {
            headers.push(("authorization", auth));
        }
        self.wire.call(method, path, &headers, bytes)
    }

    fn upload(&self, repository: &str, bytes: &[u8]) -> Digest {
        let token = self.auth("allowed", repository, "push").unwrap();
        self.wire
            .upload(repository, bytes, &[("authorization", &token)])
    }

    fn publish(&self, repository: &str, target: &str, bytes: &[u8]) -> Response<Body> {
        let token = self.auth("allowed", repository, "push").unwrap();
        self.call(
            "PUT",
            &format!("/v2/{repository}/manifests/{target}"),
            Some(&token),
            &[("content-type", media_type::OCI_MANIFEST)],
            bytes,
        )
    }

    fn member(&self, repository: &str, kind: &str, reference: &str) -> Response<Body> {
        let token = self.auth("allowed", repository, "pull").unwrap();
        self.call(
            "HEAD",
            &format!("/v2/{repository}/{kind}/{reference}"),
            Some(&token),
            &[],
            b"",
        )
    }

    fn authority(&self) -> Result<String, BoxError> {
        Ok(
            Connection::open(self.dir.path().join("refs.db"))?.query_one_with(
                "SELECT root FROM rosetta WHERE id=0",
                (),
                |row| row.column(0),
            )?,
        )
    }

    fn fact_count(&self) -> Result<u64, BoxError> {
        let count: i64 = Connection::open(self.dir.path().join("cas.db"))?.query_one_with(
            "SELECT COUNT(*) FROM blobs",
            (),
            |row| row.column(0),
        )?;
        Ok(count as u64)
    }
}

fn read(rig: &Rig, vector: &Value) -> Result<(), BoxError> {
    let source = if vector["present"] == true {
        "source"
    } else {
        "warehouse"
    };
    let digest = rig.upload(source, b"hello");
    if vector["valid"] == false {
        let db = Connection::open(rig.dir.path().join("cas.db"))?;
        assert_eq!(
            db.execute_changed(
                "UPDATE blobs SET data=?1 WHERE data=?2",
                (b"yello", b"hello")
            )?,
            1
        );
    }
    let requested = repo(vector["repo"].as_u64().unwrap());
    let token = rig.auth(text(vector, "grant"), requested, "pull");
    let range = vector["range"]
        .as_array()
        .map(|bounds| format!("bytes={}-{}", bounds[0], bounds[1]));
    let headers: Vec<_> = range
        .as_deref()
        .map(|range| ("range", range))
        .into_iter()
        .collect();
    let method = if vector["head"] == true {
        "HEAD"
    } else {
        "GET"
    };
    let reply = rig.call(
        method,
        &format!("/v2/{requested}/blobs/{digest}"),
        token.as_deref(),
        &headers,
        b"",
    );
    let status = reply.status().as_u16();
    assert_eq!(json!(status), vector["status"], "{}", vector["name"]);
    assert_eq!(
        json!(reply.headers().contains_key("docker-content-digest")),
        vector["digestHeader"],
        "{}",
        vector["name"]
    );
    if reply.headers().contains_key("docker-content-digest") {
        assert_eq!(reply.headers()["docker-content-digest"], digest.as_str());
    }
    if matches!(status, 200 | 206) {
        assert_eq!(json!(body(reply)), vector["bytes"], "{}", vector["name"]);
    }
    Ok(())
}

fn mount(rig: &Rig, vector: &Value) -> Result<(), BoxError> {
    let digest = Digest::sha256(b"hello");
    if vector["member"] == true {
        rig.upload("source", b"hello");
    } else if vector["shared"] == true {
        rig.upload("warehouse", b"hello");
    }
    let mut scopes = Vec::new();
    if vector["push"] == "allowed" {
        scopes.push("repository:destination:push".into());
    }
    if vector["pull"] == "allowed" {
        scopes.push("repository:source:pull".into());
    }
    let token = (vector["push"] != "anonymous").then(|| rig.token(&scopes));
    let mut path = format!("/v2/destination/blobs/uploads/?mount={digest}");
    if let Some(source) = vector["source"].as_u64() {
        path.push_str(&format!("&from={}", repo(source)));
    }
    let before = rig.authority()?;
    let reply = rig.call("POST", &path, token.as_deref(), &[], b"");
    assert_eq!(
        json!(reply.status().as_u16()),
        vector["status"],
        "{}",
        vector["name"]
    );
    assert_eq!(
        reply.headers().contains_key("location"),
        matches!(reply.status().as_u16(), 201 | 202)
    );
    assert_eq!(
        reply.headers().contains_key("docker-content-digest"),
        reply.status() == 201
    );
    let member = rig.member("destination", "blobs", digest.as_str()).status() == 200;
    assert_eq!(json!(member), vector["destMember"], "{}", vector["name"]);
    let sessions: i64 = Connection::open(rig.dir.path().join("refs.db"))?.query_one_with(
        "SELECT COUNT(*) FROM uploads WHERE repo='destination'",
        (),
        |row| row.column(0),
    )?;
    assert_eq!(json!(sessions), vector["sessions"], "{}", vector["name"]);
    assert_eq!(rig.authority()?, before);
    Ok(())
}

fn upload(rig: &Rig, vector: &Value) -> Result<(), BoxError> {
    let before = (rig.authority()?, rig.fact_count()?);
    let digest = Digest::sha256(b"hello");
    let bytes = if vector["valid"] == true {
        b"hello"
    } else {
        b"yello"
    };
    let token = rig.auth(text(vector, "grant"), "source", "push");
    let reply = rig.call(
        "POST",
        &format!("/v2/source/blobs/uploads/?digest={digest}"),
        token.as_deref(),
        &[],
        bytes,
    );
    let status = reply.status().as_u16();
    assert_eq!(json!(status), vector["status"], "{}", vector["name"]);
    if status == 400 {
        assert_code(reply, 400, "DIGEST_INVALID");
    }
    let member = rig.member("source", "blobs", digest.as_str()).status() == 200;
    assert_eq!(json!(member), vector["published"], "{}", vector["name"]);
    assert_eq!(
        json!((rig.authority()?, rig.fact_count()?) == before),
        vector["factsUnchanged"],
        "{}",
        vector["name"]
    );
    Ok(())
}

fn manifest(config: &Digest, edition: &str, subject: Option<&Digest>) -> String {
    let mut doc = json!({
        "schemaVersion":2,"annotations":{"edition":edition},
        "config":{"mediaType":"application/vnd.oci.empty.v1+json","size":2,"digest":config},"layers":[]
    });
    if let Some(subject) = subject {
        doc["subject"] = json!({"mediaType":media_type::OCI_MANIFEST,"digest":subject,"size":5});
        doc["artifactType"] = json!("application/example.statement");
    }
    doc.to_string()
}

fn tag(rig: &Rig, vector: &Value) -> Result<(), BoxError> {
    let repository = if vector["child"] == true {
        "source"
    } else {
        "destination"
    };
    let config = rig.upload(repository, b"{}");
    let losing = manifest(&config, "new", None);
    let winning = manifest(&config, "old", None);
    let losing_digest = Digest::sha256(losing.as_bytes());
    let winning_digest = Digest::sha256(winning.as_bytes());
    let race = vector["race"].as_u64().unwrap();
    let before;
    let status = if race == 0 {
        before = rig.authority()?;
        let reply = rig.publish("source", "live", losing.as_bytes());
        if reply.status() == 400 {
            assert_code(reply, 400, "MANIFEST_BLOB_UNKNOWN");
            400
        } else {
            reply.status().as_u16()
        }
    } else {
        let token = rig.auth("allowed", "source", "push").unwrap();
        let mut pending =
            rig.wire
                .pause_manifest("/v2/source/manifests/live", losing.len(), Some(&token))?;
        assert_eq!(
            rig.publish("source", "live", winning.as_bytes()).status(),
            201
        );
        if race == 2 {
            let token = rig.auth("allowed", "source", "delete").unwrap();
            assert_eq!(
                rig.call(
                    "DELETE",
                    "/v2/source/manifests/live",
                    Some(&token),
                    &[],
                    b""
                )
                .status(),
                202
            );
        }
        before = rig.authority()?;
        pending.get_mut().write_all(losing.as_bytes())?;
        let mut reply = String::new();
        pending.read_to_string(&mut reply)?;
        assert!(reply.contains("TAG_CONFLICT"), "{reply}");
        reply.split_ascii_whitespace().nth(1).unwrap().parse()?
    };
    assert_eq!(json!(status), vector["status"], "{}", vector["name"]);
    let member = rig
        .member("source", "manifests", losing_digest.as_str())
        .status()
        == 200;
    assert_eq!(json!(member), vector["published"], "{}", vector["name"]);
    let tag = rig.member("source", "manifests", "live");
    let actual = tag.headers().get("docker-content-digest").map(|digest| {
        if digest == winning_digest.as_str() {
            3
        } else {
            assert_eq!(digest, losing_digest.as_str());
            4
        }
    });
    assert_eq!(json!(actual), vector["tagDigest"], "{}", vector["name"]);
    assert_eq!(
        json!(rig.authority()? == before),
        vector["factsUnchanged"],
        "{}",
        vector["name"]
    );
    Ok(())
}

fn delete(rig: &Rig, vector: &Value) -> Result<(), BoxError> {
    let (kind, digest) = if vector["manifest"] == true {
        let config = rig.upload("source", b"{}");
        rig.upload("destination", b"{}");
        let bytes = manifest(&config, "shared", None);
        let digest = Digest::sha256(bytes.as_bytes());
        for name in ["source", "destination"] {
            assert_eq!(
                rig.publish(name, digest.as_str(), bytes.as_bytes())
                    .status(),
                201
            );
        }
        ("manifests", digest)
    } else {
        let digest = rig.upload("source", b"hello");
        rig.upload("destination", b"hello");
        ("blobs", digest)
    };
    let before = (rig.authority()?, rig.fact_count()?);
    let token = rig.auth(text(vector, "grant"), "source", "delete");
    let reply = rig.call(
        "DELETE",
        &format!("/v2/source/{kind}/{digest}"),
        token.as_deref(),
        &[],
        b"",
    );
    assert_eq!(
        json!(reply.status().as_u16()),
        vector["status"],
        "{}",
        vector["name"]
    );
    let remaining: Vec<_> = [1, 2]
        .into_iter()
        .filter(|id| rig.member(repo(*id), kind, digest.as_str()).status() == 200)
        .collect();
    assert_eq!(json!(remaining), vector["members"], "{}", vector["name"]);
    assert_eq!(
        json!((rig.authority()?, rig.fact_count()?) == before),
        vector["factsUnchanged"],
        "{}",
        vector["name"]
    );
    Ok(())
}

fn discover(rig: &Rig, vector: &Value) {
    let subject = rig.upload("destination", b"hello");
    let mut artifact_digests = Vec::new();
    for name in ["source", "warehouse"] {
        let config = rig.upload(name, b"{}");
        let raw = manifest(&config, name, Some(&subject));
        let reply = rig.publish(name, "attachment", raw.as_bytes());
        assert_eq!(reply.status(), 201);
        artifact_digests.push(Digest::sha256(raw.as_bytes()));
    }
    let repository = repo(vector["repo"].as_u64().unwrap());
    let token = rig.auth(text(vector, "grant"), repository, "pull");
    let kind = text(vector, "kind");
    let mut path = if kind == "tags" {
        format!("/v2/{repository}/tags/list")
    } else {
        let subject = if vector["subject"].is_null() {
            "invalid"
        } else {
            subject.as_str()
        };
        format!("/v2/{repository}/referrers/{subject}")
    };
    if let Some(artifact) = vector["artifact"].as_u64() {
        let media = if artifact == 5 {
            "application/example.statement"
        } else {
            "application/example.other"
        };
        path.push_str(&format!("?artifactType={media}"));
    }
    let reply = rig.call("GET", &path, token.as_deref(), &[], b"");
    assert_eq!(
        json!(reply.status().as_u16()),
        vector["status"],
        "{}",
        vector["name"]
    );
    if reply.status() == 200 {
        let found = if kind == "tags" {
            json_body(reply)["tags"].clone()
        } else {
            assert_eq!(reply.headers()["content-type"], media_type::OCI_INDEX);
            if !vector["artifact"].is_null() {
                assert_eq!(reply.headers()["oci-filters-applied"], "artifactType");
            }
            let payload = json_body(reply);
            json!(
                payload["manifests"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|descriptor| {
                        artifact_digests
                            .iter()
                            .position(|digest| {
                                descriptor["digest"].as_str() == Some(digest.as_str())
                            })
                            .expect("known artifact digest")
                            + 3
                    })
                    .collect::<Vec<_>>()
            )
        };
        assert_eq!(found, vector["found"], "{}", vector["name"]);
    }
}

#[test]
fn lean_serve_vectors_replay_against_the_distribution_server() -> Result<(), BoxError> {
    let vectors: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../formal/models/RegistryServe/vectors/registry-serve.json"
    ))?;
    for vector in vectors {
        let rig = Rig::start()?;
        match text(&vector, "kind") {
            "read" => read(&rig, &vector)?,
            "mount" => mount(&rig, &vector)?,
            "upload" => upload(&rig, &vector)?,
            "tag" => tag(&rig, &vector)?,
            "delete" => delete(&rig, &vector)?,
            "referrers" | "tags" => discover(&rig, &vector),
            _ => panic!("unknown vector: {}", vector["name"]),
        }
    }
    Ok(())
}
