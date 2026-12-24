//! [`VersionedS3`] end to end against a local S3 server such as MinIO.
//!
//! Skipped unless `COVALENCE_TEST_S3_ENDPOINT`, `COVALENCE_TEST_S3_ACCESS_KEY`
//! and `COVALENCE_TEST_S3_SECRET_KEY` are set. The endpoint must be a
//! loopback or private HTTP address, or HTTPS. The server must support
//! versioning and SSE-S3 (`AES256`); for MinIO, set `MINIO_KMS_SECRET_KEY`.
//! The test creates and removes its own bucket.
//!
//! ```sh
//! MINIO_ROOT_USER=synthetic-user MINIO_ROOT_PASSWORD=synthetic-password \
//! MINIO_KMS_SECRET_KEY=test-key:$(head -c32 /dev/urandom | base64) \
//!   minio server "$(mktemp -d)" --address 127.0.0.1:19000 &
//! COVALENCE_TEST_S3_ENDPOINT=http://127.0.0.1:19000 \
//! COVALENCE_TEST_S3_ACCESS_KEY=synthetic-user \
//! COVALENCE_TEST_S3_SECRET_KEY=synthetic-password \
//!   cargo test -p covalence-kv-s3 --test minio
//! ```

use std::{
    collections::BTreeSet,
    env,
    time::{Duration, SystemTime},
};

use covalence_kv_s3::{
    Credentials, Error, VersionedS3,
    versioned::{Identity, Lease, Presign, PutOptions, PutOutcome, Versioning},
};
use covalence_lib_data::Bytes;
use futures_util::StreamExt;

struct Server {
    s3: VersionedS3,
    lease: Lease,
    http: reqwest::Client,
}

impl Server {
    /// Send a presigned request with `headers` (all of them signed) and `body`.
    async fn presigned(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> reqwest::Response {
        let length = body.len().to_string();
        let mut signed = headers.to_vec();
        if method == "PUT" || method == "POST" {
            signed.push(("content-length", &length));
        }
        let request = Presign {
            method,
            key,
            query,
            signed_headers: &signed,
        };
        let url = self
            .s3
            .presign(
                &self.lease,
                &request,
                SystemTime::now(),
                Duration::from_secs(300),
            )
            .unwrap();
        let mut request = self.http.request(method.parse().unwrap(), url);
        for (name, value) in signed {
            request = request.header(name, value);
        }
        request.body(body).send().await.unwrap()
    }

    async fn read(&self, key: &str, version: Option<&str>) -> Option<Vec<u8>> {
        let object = self.s3.get(key, version, None).await.unwrap()?;
        let mut body = object.body;
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        Some(bytes)
    }
}

#[tokio::test]
async fn versioned_s3_end_to_end() {
    let (Ok(endpoint), Ok(key), Ok(secret)) = (
        env::var("COVALENCE_TEST_S3_ENDPOINT"),
        env::var("COVALENCE_TEST_S3_ACCESS_KEY"),
        env::var("COVALENCE_TEST_S3_SECRET_KEY"),
    ) else {
        eprintln!("skipped: COVALENCE_TEST_S3_ENDPOINT and its credentials are not set");
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let bucket = format!("covalence-test-{nanos}");
    let s3 = VersionedS3::at(
        &bucket,
        "us-east-1",
        &endpoint.parse().unwrap(),
        Identity::Static(Credentials::new(key, secret)),
    )
    .unwrap();
    let lease = s3.lease().await.unwrap();
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let server = Server { s3, lease, http };
    let s3 = &server.s3;

    // Bucket setup through presigned bucket requests.
    let created = server.presigned("PUT", "", &[], &[], Vec::new()).await;
    assert_eq!(created.status(), 200);
    assert_eq!(
        s3.bucket_versioning().await.unwrap(),
        Versioning::Unversioned
    );
    assert!(s3.bucket_default_encryption().await.unwrap().is_empty());
    let enable = "<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                  <Status>Enabled</Status></VersioningConfiguration>";
    let response = server
        .presigned("PUT", "", &[("versioning", "")], &[], enable.into())
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(s3.bucket_versioning().await.unwrap(), Versioning::Enabled);
    let encryption = "<ServerSideEncryptionConfiguration \
                      xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Rule>\
                      <ApplyServerSideEncryptionByDefault><SSEAlgorithm>AES256</SSEAlgorithm>\
                      </ApplyServerSideEncryptionByDefault></Rule>\
                      </ServerSideEncryptionConfiguration>";
    let response = server
        .presigned("PUT", "", &[("encryption", "")], &[], encryption.into())
        .await;
    assert_eq!(response.status(), 200, "{:?}", response.text().await);
    let rules = s3.bucket_default_encryption().await.unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].algorithm, "AES256");

    // Conditional, digest-checked, encrypted writes.
    let key = "dir/a b+c%d~é";
    let first = Bytes::from_static(b"first value");
    let first_md5 = md5_of(&first);
    let options = PutOptions {
        if_none_match: true,
        content_md5: Some(first_md5),
        sse_aes256: true,
        content_type: Some("application/octet-stream".into()),
    };
    let PutOutcome::Stored {
        version: Some(v1),
        etag: Some(etag),
    } = s3.put(key, first.clone(), &options).await.unwrap()
    else {
        panic!("expected a stored version");
    };
    assert_ne!(v1, "null");
    assert_eq!(
        etag,
        format!("\"{}\"", data_encoding::HEXLOWER.encode(&first_md5))
    );
    let again = s3.put(key, first.clone(), &options).await.unwrap();
    assert_eq!(again, PutOutcome::Exists);
    let wrong = PutOptions {
        content_md5: Some([0; 16]),
        ..PutOptions::default()
    };
    let error = s3.put(key, first.clone(), &wrong).await.unwrap_err();
    assert!(
        matches!(&error, Error::Status { status: 400, code } if code.as_deref() == Some("BadDigest")),
        "{error:?}"
    );
    let second = Bytes::from_static(b"second value!");
    let PutOutcome::Stored {
        version: Some(v2), ..
    } = s3
        .put(key, second.clone(), &PutOptions::default())
        .await
        .unwrap()
    else {
        panic!("expected a stored version");
    };
    assert_ne!(v1, v2);

    // Metadata and pinned reads.
    let head = s3.head(key).await.unwrap().unwrap();
    assert_eq!(head.version.as_deref(), Some(v2.as_str()));
    assert_eq!(head.length, second.len() as u64);
    assert_eq!(head.sse.as_deref(), Some("AES256"));
    let object = s3.get(key, Some(&v1), None).await.unwrap().unwrap();
    assert_eq!(object.head.version.as_deref(), Some(v1.as_str()));
    assert_eq!(object.head.sse.as_deref(), Some("AES256"));
    assert_eq!(object.content_range, None);
    assert_eq!(server.read(key, Some(&v1)).await.unwrap(), first);
    assert_eq!(server.read(key, None).await.unwrap(), second);
    let object = s3.get(key, Some(&v1), Some(2..7)).await.unwrap().unwrap();
    assert_eq!(object.content_range, Some((2, 6, first.len() as u64)));
    assert_eq!(object.content_length, 5);
    assert_eq!(object.head.length, first.len() as u64);
    let mut body = object.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes, &first[2..7]);
    // The server clips a range past the end: not the requested bytes.
    let error = s3.get(key, Some(&v1), Some(5..100)).await.unwrap_err();
    assert!(matches!(error, Error::RangeResponse), "{error:?}");
    let error = s3.get(key, Some(&v1), Some(100..200)).await.unwrap_err();
    assert!(
        matches!(error, Error::Status { status: 416, .. }),
        "{error:?}"
    );
    assert!(s3.get("missing", None, None).await.unwrap().is_none());
    assert!(s3.head("missing").await.unwrap().is_none());
    let unknown = "00000000-0000-0000-0000-000000000000";
    assert!(s3.get(key, Some(unknown), None).await.unwrap().is_none());

    // Presigned reads pin the version.
    let response = server
        .presigned("GET", key, &[("versionId", &v1)], &[], Vec::new())
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap(), first);

    // Listings page through versions and keep delete markers apart.
    for (name, count) in [("list/a", 2), ("list/b b", 1), ("list/c+", 1)] {
        for index in 0..count {
            let body = Bytes::from(format!("{name} {index}"));
            s3.put(name, body, &PutOptions::default()).await.unwrap();
        }
    }
    let deleted = server
        .presigned("DELETE", "list/b b", &[], &[], Vec::new())
        .await;
    assert_eq!(deleted.status(), 204);
    let mut versions = Vec::new();
    let mut markers = Vec::new();
    let mut after = None;
    let mut pages = 0;
    loop {
        let page = s3.list_versions("list/", after.as_ref(), 2).await.unwrap();
        assert!(page.versions.len() + page.delete_markers.len() <= 2);
        pages += 1;
        versions.extend(page.versions);
        markers.extend(page.delete_markers);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert!(pages >= 3, "{pages} pages");
    let keys: Vec<_> = versions.iter().map(|v| v.key.as_str()).collect();
    assert_eq!(keys, ["list/a", "list/a", "list/b b", "list/c+"]);
    assert_eq!(versions.iter().filter(|v| v.is_latest).count(), 2);
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].key, "list/b b");
    assert!(markers[0].is_latest);
    let ids: BTreeSet<_> = versions.iter().map(|v| v.version.as_str()).collect();
    assert_eq!(ids.len(), 4);

    // Permanent deletion of one version and of the delete marker.
    let oldest = versions[1].clone();
    s3.delete_version(&oldest.key, &oldest.version)
        .await
        .unwrap();
    s3.delete_version(&markers[0].key, &markers[0].version)
        .await
        .unwrap();
    let page = s3.list_versions("list/", None, 1000).await.unwrap();
    assert_eq!(page.versions.len(), 3);
    assert!(page.delete_markers.is_empty());
    assert!(s3.head("list/b b").await.unwrap().is_some());

    // Erasing removes a key's versions and markers, and no other key's.
    for name in ["list/a", "list/a.zst"] {
        let body = Bytes::from_static(b"newest");
        s3.put(name, body, &PutOptions::default()).await.unwrap();
        let deleted = server.presigned("DELETE", name, &[], &[], Vec::new()).await;
        assert_eq!(deleted.status(), 204);
    }
    for _ in 0..2 {
        s3.erase("list/a").await.unwrap();
        let page = s3.list_versions("list/a", None, 1000).await.unwrap();
        let keys = page.versions.iter().map(|v| &v.key);
        let keys: Vec<_> = keys
            .chain(page.delete_markers.iter().map(|m| &m.key))
            .collect();
        assert_eq!(keys, ["list/a.zst"; 2]);
    }

    // A presigned single PUT binds its signed headers.
    let response = server
        .presigned(
            "PUT",
            "single",
            &[],
            &[("content-type", "text/plain")],
            b"hello".to_vec(),
        )
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(server.read("single", None).await.unwrap(), b"hello");
    let url = s3
        .presign(
            &server.lease,
            &Presign {
                method: "PUT",
                key: "single",
                query: &[],
                signed_headers: &[("content-type", "text/plain"), ("content-length", "5")],
            },
            SystemTime::now(),
            Duration::from_secs(60),
        )
        .unwrap();
    let tampered = server
        .http
        .put(url)
        .header("content-type", "text/html")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(tampered.status(), 403);

    // A multipart upload through presigned parts and an unsigned-payload
    // completion with no other headers.
    let key = "multi/part object";
    let upload = s3
        .create_multipart(key, "application/octet-stream", true)
        .await
        .unwrap();
    let part_one = vec![b'a'; 5 << 20];
    let part_two = b"tail".to_vec();
    let mut etags = Vec::new();
    for (number, part) in [("1", &part_one), ("2", &part_two)] {
        let response = server
            .presigned(
                "PUT",
                key,
                &[("partNumber", number), ("uploadId", &upload)],
                &[],
                part.clone(),
            )
            .await;
        assert_eq!(response.status(), 200);
        etags.push(response.headers()["etag"].to_str().unwrap().to_owned());
    }
    let complete = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part>\
         <Part><PartNumber>2</PartNumber><ETag>{}</ETag></Part></CompleteMultipartUpload>",
        etags[0], etags[1]
    );
    let url = s3
        .presign(
            &server.lease,
            &Presign {
                method: "POST",
                key,
                query: &[("uploadId", &upload)],
                signed_headers: &[],
            },
            SystemTime::now(),
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        url.query_pairs()
            .find(|(name, _)| name == "X-Amz-SignedHeaders")
            .unwrap()
            .1,
        "host"
    );
    let response = server.http.post(url).body(complete).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("CompleteMultipartUploadResult"), "{text}");
    let head = s3.head(key).await.unwrap().unwrap();
    assert_eq!(head.length, (5 << 20) + 4);
    assert_eq!(head.sse.as_deref(), Some("AES256"));
    assert!(head.version.is_some_and(|version| version != "null"));
    let object = s3
        .get(key, None, Some((5 << 20) - 2..(5 << 20) + 4))
        .await
        .unwrap()
        .unwrap();
    let mut body = object.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes, b"aatail");

    // Aborting twice: the second finds no upload.
    let upload = s3
        .create_multipart("multi/aborted", "text/plain", false)
        .await
        .unwrap();
    s3.abort_multipart("multi/aborted", &upload).await.unwrap();
    s3.abort_multipart("multi/aborted", &upload).await.unwrap();

    // Remove every version, then the bucket.
    loop {
        let page = s3.list_versions("", None, 1000).await.unwrap();
        for version in &page.versions {
            s3.delete_version(&version.key, &version.version)
                .await
                .unwrap();
        }
        for marker in &page.delete_markers {
            s3.delete_version(&marker.key, &marker.version)
                .await
                .unwrap();
        }
        if page.next.is_none() {
            break;
        }
    }
    let removed = server.presigned("DELETE", "", &[], &[], Vec::new()).await;
    assert_eq!(removed.status(), 204);
}

/// MD5, for the `Content-MD5` header.
fn md5_of(bytes: &[u8]) -> [u8; 16] {
    use md5::Digest;
    md5::Md5::digest(bytes).into()
}
