//! [`VersionedS3`] requests and responses, checked byte for byte against
//! local fake servers. No request leaves the machine.

mod support;

use std::{
    future::Future,
    net::TcpListener,
    time::{Duration, SystemTime},
};

use covalence_kv_s3::{
    Credentials, Error, FailureKind, S3Kv, TransportKind, VersionedS3,
    versioned::{Identity, Lease, Presign, PutOptions, PutOutcome, VersionMarker, Versioning},
};
use covalence_kv_trait::Kv;
use covalence_lib_data::Bytes;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use support::{fake, header, response, signed_headers};

const SECRET: &str = "SYNTHETIC-SECRET-a1b2c3";
const TOKEN: &str = "SYNTHETIC-TOKEN-d4e5f6";

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn client(endpoint: &str) -> VersionedS3 {
    let credentials = Credentials::new_with_token("SYNTHETICKEY", SECRET, TOKEN);
    VersionedS3::at(
        "bucket",
        "us-east-1",
        &endpoint.parse().unwrap(),
        Identity::Static(credentials),
    )
    .unwrap()
}

fn request_line(request: &str) -> &str {
    request.lines().next().unwrap()
}

fn request_body(request: &str) -> &str {
    request.split_once("\r\n\r\n").unwrap().1
}

fn status(error: &Error) -> (u16, Option<&str>) {
    match error {
        Error::Status { status, code } => (*status, code.as_deref()),
        error => panic!("{error:?}"),
    }
}

async fn collect(object: covalence_kv_s3::versioned::Object) -> Result<Vec<u8>, Error> {
    let mut body = object.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    Ok(bytes)
}

#[test]
fn put_sends_conditions_digests_and_encryption() {
    let (endpoint, server) = fake(vec![
        response("200 OK", &["x-amz-version-id: v1", "ETag: \"abc\""], ""),
        response("412 Precondition Failed", &[], ""),
        response(
            "412 Precondition Failed",
            &[],
            "<Error><Code>PreconditionFailed</Code></Error>",
        ),
        response(
            "412 Precondition Failed",
            &[],
            "<Error><Code>Other</Code></Error>",
        ),
        response(
            "409 Conflict",
            &[],
            "<Error><Code>ConditionalRequestConflict</Code></Error>",
        ),
        response("200 OK", &[], ""),
        response("412 Precondition Failed", &[], ""),
    ]);
    let s3 = client(&endpoint);
    let options = PutOptions {
        if_none_match: true,
        content_md5: Some(md5_hello()),
        sse_aes256: true,
        content_type: Some("application/octet-stream".into()),
    };
    let body = Bytes::from_static(b"hello");
    run(async {
        let stored = s3.put("a b/c+d", body.clone(), &options).await.unwrap();
        assert_eq!(
            stored,
            PutOutcome::Stored {
                version: Some("v1".into()),
                etag: Some("\"abc\"".into()),
            }
        );
        for _ in 0..2 {
            let outcome = s3.put("k", body.clone(), &options).await.unwrap();
            assert_eq!(outcome, PutOutcome::Exists);
        }
        let error = s3.put("k", body.clone(), &options).await.unwrap_err();
        assert_eq!(status(&error), (412, Some("Other")));
        let error = s3.put("k", body.clone(), &options).await.unwrap_err();
        assert_eq!(status(&error), (409, Some("ConditionalRequestConflict")));
        let plain = s3.put("k", body.clone(), &PutOptions::default()).await;
        assert_eq!(
            plain.unwrap(),
            PutOutcome::Stored {
                version: None,
                etag: None
            }
        );
        let error = s3.put("k", body, &PutOptions::default()).await.unwrap_err();
        assert_eq!(status(&error), (412, None));
    });
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 7);
    let first = &requests[0];
    assert_eq!(request_line(first), "PUT /bucket/a%20b/c%2Bd HTTP/1.1");
    assert_eq!(
        header(first, "content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        header(first, "content-md5"),
        Some("XUFAKrxLKna5cZ2REBfFkg==")
    );
    assert_eq!(
        header(first, "x-amz-server-side-encryption"),
        Some("AES256")
    );
    assert_eq!(header(first, "if-none-match"), Some("*"));
    assert_eq!(header(first, "content-length"), Some("5"));
    assert_eq!(
        first
            .to_ascii_lowercase()
            .matches("content-length:")
            .count(),
        1
    );
    assert_eq!(header(first, "x-amz-security-token"), Some(TOKEN));
    let hash = data_encoding::HEXLOWER.encode(&Sha256::digest(b"hello"));
    assert_eq!(header(first, "x-amz-content-sha256"), Some(hash.as_str()));
    assert_eq!(
        signed_headers(first),
        "content-md5;content-type;host;if-none-match;x-amz-content-sha256;x-amz-date;\
         x-amz-security-token;x-amz-server-side-encryption"
    );
    assert!(
        header(first, "authorization")
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=SYNTHETICKEY/")
    );
    assert_eq!(request_body(first), "hello");
    for request in &requests {
        assert!(!request.to_ascii_lowercase().contains("x-amz-checksum"));
    }
    let plain = &requests[5];
    assert_eq!(request_line(plain), "PUT /bucket/k HTTP/1.1");
    assert_eq!(
        signed_headers(plain),
        "host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
    );
}

fn md5_hello() -> [u8; 16] {
    // MD5("hello"), the Content-MD5 the fake expects.
    let hex = "5d41402abc4b2a76b9719d911017c592";
    let bytes = data_encoding::HEXLOWER.decode(hex.as_bytes()).unwrap();
    bytes.try_into().unwrap()
}

#[test]
fn head_reads_metadata_and_absence() {
    let (endpoint, server) = fake(vec![
        response(
            "200 OK",
            &[
                "x-amz-version-id: null",
                "ETag: \"e\"",
                "x-amz-server-side-encryption: AES256",
            ],
            "hello",
        ),
        response("404 Not Found", &[], ""),
        response("404 Not Found", &["x-amz-error-code: NoSuchKey"], ""),
        response("404 Not Found", &["x-amz-error-code: NoSuchBucket"], ""),
        response("403 Forbidden", &[], ""),
    ]);
    let s3 = client(&endpoint);
    run(async {
        let head = s3.head("dir/key").await.unwrap().unwrap();
        assert_eq!(head.version.as_deref(), Some("null"));
        assert_eq!(head.etag.as_deref(), Some("\"e\""));
        assert_eq!(head.length, 5);
        assert_eq!(head.sse.as_deref(), Some("AES256"));
        assert_eq!(s3.head("k").await.unwrap(), None);
        assert_eq!(s3.head("k").await.unwrap(), None);
        let error = s3.head("k").await.unwrap_err();
        assert_eq!(status(&error), (404, Some("NoSuchBucket")));
        let error = s3.head("k").await.unwrap_err();
        assert_eq!(FailureKind::of(&error), Some(FailureKind::Denied));
    });
    let requests = server.join().unwrap();
    assert_eq!(request_line(&requests[0]), "HEAD /bucket/dir/key HTTP/1.1");
    assert_eq!(
        header(&requests[0], "x-amz-content-sha256"),
        Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
}

#[test]
fn get_pins_versions_and_streams_exact_bodies() {
    let (endpoint, server) = fake(vec![
        response(
            "200 OK",
            &[
                "x-amz-version-id: v+/=",
                "x-amz-server-side-encryption: AES256",
            ],
            "abc",
        ),
        response(
            "206 Partial Content",
            &["x-amz-version-id: v1", "Content-Range: bytes 5-9/20"],
            "56789",
        ),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchVersion</Code></Error>",
        ),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchKey</Code></Error>",
        ),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchBucket</Code></Error>",
        ),
        response("404 Not Found", &[], "not found"),
        // Announces 3 bytes, sends 2 and closes.
        "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nab".into(),
    ]);
    let s3 = client(&endpoint);
    run(async {
        let object = s3.get("k", Some("v+/="), None).await.unwrap().unwrap();
        assert_eq!(object.head.version.as_deref(), Some("v+/="));
        assert_eq!(object.head.sse.as_deref(), Some("AES256"));
        assert_eq!((object.head.length, object.content_length), (3, 3));
        assert_eq!(object.content_range, None);
        assert_eq!(collect(object).await.unwrap(), b"abc");

        let object = s3.get("k", Some("v1"), Some(5..10)).await.unwrap().unwrap();
        assert_eq!(object.content_range, Some((5, 9, 20)));
        assert_eq!((object.head.length, object.content_length), (20, 5));
        assert_eq!(collect(object).await.unwrap(), b"56789");

        assert!(s3.get("k", Some("v2"), None).await.unwrap().is_none());
        assert!(s3.get("k", None, None).await.unwrap().is_none());
        let error = s3.get("k", None, None).await.unwrap_err();
        assert_eq!(status(&error), (404, Some("NoSuchBucket")));
        let error = s3.get("k", None, None).await.unwrap_err();
        assert_eq!(status(&error), (404, None));

        let object = s3.get("k", None, None).await.unwrap().unwrap();
        let error = collect(object).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::BodyLength { expected: 3 }
                    | Error::Transport {
                        kind: TransportKind::Body,
                        ..
                    }
            ),
            "{error:?}"
        );
    });
    let requests = server.join().unwrap();
    assert_eq!(
        request_line(&requests[0]),
        "GET /bucket/k?versionId=v%2B%2F%3D HTTP/1.1"
    );
    assert_eq!(header(&requests[0], "range"), None);
    assert_eq!(
        request_line(&requests[1]),
        "GET /bucket/k?versionId=v1 HTTP/1.1"
    );
    assert_eq!(header(&requests[1], "range"), Some("bytes=5-9"));
    assert!(signed_headers(&requests[1]).starts_with("host;range;"));
    assert_eq!(request_line(&requests[3]), "GET /bucket/k HTTP/1.1");
}

#[test]
fn get_refuses_replies_that_do_not_match_the_range() {
    let partial = |range: &str, body: &str| {
        let range = format!("Content-Range: {range}");
        response("206 Partial Content", &[range.as_str()], body)
    };
    let replies = vec![
        // A whole object in reply to a range request.
        response("200 OK", &[], "0123456789"),
        // A 200 status, even with the right Content-Range.
        response("200 OK", &["Content-Range: bytes 5-9/20"], "56789"),
        partial("bytes 4-8/20", "45678"),
        partial("bytes 5-8/20", "5678"),
        partial("bytes 5-10/20", "567890"),
        partial("bytes 5-9/9", "56789"),
        partial("bytes 5-9/*", "56789"),
        response("206 Partial Content", &[], "56789"),
        // Content-Length disagrees with Content-Range.
        partial("bytes 5-9/20", "5678"),
    ];
    let count = replies.len();
    let (endpoint, server) = fake(replies);
    let s3 = client(&endpoint);
    run(async {
        for _ in 0..count {
            let error = s3.get("k", Some("v"), Some(5..10)).await.unwrap_err();
            assert!(matches!(error, Error::RangeResponse), "{error:?}");
        }
    });
    assert_eq!(server.join().unwrap().len(), count);

    let (endpoint, server) = fake(vec![
        response(
            "206 Partial Content",
            &["Content-Range: bytes 0-2/3"],
            "abc",
        ),
        response("200 OK", &["Content-Range: bytes 0-2/3"], "abc"),
    ]);
    let s3 = client(&endpoint);
    run(async {
        for _ in 0..2 {
            let error = s3.get("k", None, None).await.unwrap_err();
            assert!(matches!(error, Error::RangeResponse), "{error:?}");
        }
        #[allow(clippy::reversed_empty_ranges)]
        for range in [5..5, 6..5] {
            let error = s3.get("k", None, Some(range)).await.unwrap_err();
            assert!(matches!(error, Error::Argument { .. }), "{error:?}");
        }
        let error = s3.get("k", Some(""), None).await.unwrap_err();
        assert!(matches!(error, Error::Argument { .. }), "{error:?}");
        for key in ["", ".", "a/../b"] {
            let error = s3.get(key, None, None).await.unwrap_err();
            assert!(matches!(error, Error::Key { .. }), "{error:?}");
        }
    });
    assert_eq!(server.join().unwrap().len(), 2);
}

const NS: &str = "xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"";

fn listing(prefix: &str, truncated: bool, next: &str, entries: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListVersionsResult {NS}>\
         <Name>bucket</Name><Prefix>{prefix}</Prefix><MaxKeys>3</MaxKeys>\
         <EncodingType>url</EncodingType><IsTruncated>{truncated}</IsTruncated>{next}{entries}\
         </ListVersionsResult>"
    )
}

fn version(key: &str, id: &str, latest: bool) -> String {
    format!(
        "<Version><Key>{key}</Key><VersionId>{id}</VersionId><IsLatest>{latest}</IsLatest>\
         <ETag>&quot;e&quot;</ETag><Size>7</Size></Version>"
    )
}

fn marker(key: &str, id: &str) -> String {
    format!(
        "<DeleteMarker><Key>{key}</Key><VersionId>{id}</VersionId><IsLatest>true</IsLatest>\
         </DeleteMarker>"
    )
}

#[test]
fn version_listings_page_and_separate_delete_markers() {
    let first = listing(
        "p%2F",
        true,
        "<NextKeyMarker>p%2Fa+b%2Bc</NextKeyMarker><NextVersionIdMarker>v2</NextVersionIdMarker>",
        &format!(
            "{}{}{}",
            version("p%2Fa", "v1", true),
            marker("p%2Fa+b%2Bc", "m1"),
            version("p%2Fa+b%2Bc", "v2", false)
        ),
    );
    let last = listing(
        "p%2F",
        true,
        "<NextKeyMarker>p%2Fz</NextKeyMarker><NextVersionIdMarker></NextVersionIdMarker>",
        &version("p%2Fz", "null", true),
    );
    let done = listing("p%2F", false, "", "");
    let (endpoint, server) = fake(vec![
        response("200 OK", &[], &first),
        response("200 OK", &[], &last),
        response("200 OK", &[], &done),
    ]);
    let s3 = client(&endpoint);
    run(async {
        let page = s3.list_versions("p/", None, 3).await.unwrap();
        let keys: Vec<_> = page.versions.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, ["p/a", "p/a b+c"]);
        assert_eq!(page.versions[0].version, "v1");
        assert_eq!(page.versions[0].etag.as_deref(), Some("\"e\""));
        assert_eq!(page.versions[0].size, 7);
        assert!(page.versions[0].is_latest && !page.versions[1].is_latest);
        assert_eq!(page.delete_markers.len(), 1);
        assert_eq!(page.delete_markers[0].key, "p/a b+c");
        assert_eq!(page.delete_markers[0].version, "m1");
        let next = page.next.unwrap();
        assert_eq!(
            next,
            VersionMarker {
                key: "p/a b+c".into(),
                version: Some("v2".into())
            }
        );
        let page = s3.list_versions("p/", Some(&next), 3).await.unwrap();
        assert_eq!(page.versions[0].version, "null");
        let next = page.next.unwrap();
        assert_eq!(next.version, None);
        let page = s3.list_versions("p/", Some(&next), 3).await.unwrap();
        assert!(page.versions.is_empty() && page.next.is_none());
    });
    let requests = server.join().unwrap();
    assert_eq!(
        request_line(&requests[0]),
        "GET /bucket?versions&encoding-type=url&max-keys=3&prefix=p%2F HTTP/1.1"
    );
    assert_eq!(
        request_line(&requests[1]),
        "GET /bucket?versions&encoding-type=url&max-keys=3&prefix=p%2F\
         &key-marker=p%2Fa%20b%2Bc&version-id-marker=v2 HTTP/1.1"
    );
    assert_eq!(
        request_line(&requests[2]),
        "GET /bucket?versions&encoding-type=url&max-keys=3&prefix=p%2F&key-marker=p%2Fz HTTP/1.1"
    );
}

#[test]
fn malformed_version_listings_fail() {
    let next = "<NextKeyMarker>p%2Fa</NextKeyMarker><NextVersionIdMarker>v1</NextVersionIdMarker>";
    let cases = [
        // Too many entries for max-keys 3.
        listing(
            "p%2F",
            false,
            "",
            &format!(
                "{}{}{}{}",
                version("p%2Fa", "1", true),
                version("p%2Fb", "1", true),
                marker("p%2Fc", "1"),
                version("p%2Fd", "1", true)
            ),
        ),
        listing("p%2F", false, "", &version("q%2Fa", "1", true)),
        listing("q%2F", false, "", ""),
        listing("p%2F", true, "", ""),
        // The same marker again.
        listing("p%2F", true, next, ""),
        listing(
            "p%2F",
            false,
            "",
            &version("p%2Fa", "", true).replace("<VersionId></VersionId>", ""),
        ),
        listing(
            "p%2F",
            false,
            "",
            &version("p%2Fa", "1", true).replace("<Size>7</Size>", "<Size>-1</Size>"),
        ),
        "<Other/>".into(),
        "not xml".into(),
    ];
    let count = cases.len();
    let (endpoint, server) = fake(
        cases
            .iter()
            .map(|body| response("200 OK", &[], body))
            .collect(),
    );
    let s3 = client(&endpoint);
    let after = VersionMarker {
        key: "p/a".into(),
        version: Some("v1".into()),
    };
    run(async {
        for _ in 0..count {
            let error = s3.list_versions("p/", Some(&after), 3).await.unwrap_err();
            assert!(matches!(error, Error::Listing { .. }), "{error:?}");
        }
        for max in [0, 1001] {
            let error = s3.list_versions("p/", None, max).await.unwrap_err();
            assert!(matches!(error, Error::Argument { .. }), "{error:?}");
        }
    });
    assert_eq!(server.join().unwrap().len(), count);
}

#[test]
fn bucket_settings_and_version_deletion() {
    let versioning = |status: &str| {
        response(
            "200 OK",
            &[],
            &format!("<VersioningConfiguration {NS}>{status}</VersioningConfiguration>"),
        )
    };
    let encryption = format!(
        "<ServerSideEncryptionConfiguration {NS}><Rule><ApplyServerSideEncryptionByDefault>\
         <SSEAlgorithm>AES256</SSEAlgorithm></ApplyServerSideEncryptionByDefault>\
         <BucketKeyEnabled>false</BucketKeyEnabled></Rule><Rule>\
         <ApplyServerSideEncryptionByDefault><SSEAlgorithm>aws:kms</SSEAlgorithm>\
         <KMSMasterKeyID>arn:key</KMSMasterKeyID></ApplyServerSideEncryptionByDefault>\
         <BucketKeyEnabled>true</BucketKeyEnabled></Rule></ServerSideEncryptionConfiguration>"
    );
    let (endpoint, server) = fake(vec![
        versioning("<Status>Enabled</Status>"),
        versioning("<Status>Suspended</Status>"),
        versioning(""),
        versioning("<Status>Maybe</Status>"),
        response("200 OK", &[], &encryption),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>ServerSideEncryptionConfigurationNotFoundError</Code></Error>",
        ),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchBucket</Code></Error>",
        ),
        response("204 No Content", &[], ""),
        response(
            "403 Forbidden",
            &[],
            "<Error><Code>AccessDenied</Code></Error>",
        ),
    ]);
    let s3 = client(&endpoint);
    run(async {
        assert_eq!(s3.bucket_versioning().await.unwrap(), Versioning::Enabled);
        assert_eq!(s3.bucket_versioning().await.unwrap(), Versioning::Suspended);
        assert_eq!(
            s3.bucket_versioning().await.unwrap(),
            Versioning::Unversioned
        );
        let error = s3.bucket_versioning().await.unwrap_err();
        assert!(matches!(error, Error::Response { .. }), "{error:?}");
        let rules = s3.bucket_default_encryption().await.unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            (rules[0].algorithm.as_str(), rules[0].kms_key_id.as_deref()),
            ("AES256", None)
        );
        assert!(!rules[0].bucket_key_enabled);
        assert_eq!(
            (rules[1].algorithm.as_str(), rules[1].kms_key_id.as_deref()),
            ("aws:kms", Some("arn:key"))
        );
        assert!(rules[1].bucket_key_enabled);
        assert!(s3.bucket_default_encryption().await.unwrap().is_empty());
        let error = s3.bucket_default_encryption().await.unwrap_err();
        assert_eq!(status(&error), (404, Some("NoSuchBucket")));
        s3.delete_version("a/k", "v+1").await.unwrap();
        let error = s3.delete_version("a/k", "v").await.unwrap_err();
        assert_eq!(status(&error), (403, Some("AccessDenied")));
        let error = s3.delete_version("a/k", "").await.unwrap_err();
        assert!(matches!(error, Error::Argument { .. }), "{error:?}");
    });
    let requests = server.join().unwrap();
    assert_eq!(
        request_line(&requests[0]),
        "GET /bucket?versioning HTTP/1.1"
    );
    assert_eq!(
        request_line(&requests[4]),
        "GET /bucket?encryption HTTP/1.1"
    );
    assert_eq!(
        request_line(&requests[7]),
        "DELETE /bucket/a/k?versionId=v%2B1 HTTP/1.1"
    );
}

#[test]
fn multipart_create_and_abort() {
    let created = format!(
        "<InitiateMultipartUploadResult {NS}><Bucket>bucket</Bucket><Key>a/k</Key>\
         <UploadId>up+/=</UploadId></InitiateMultipartUploadResult>"
    );
    let (endpoint, server) = fake(vec![
        response("200 OK", &[], &created),
        response(
            "200 OK",
            &[],
            &created.replace("<Key>a/k</Key>", "<Key>other</Key>"),
        ),
        response("204 No Content", &[], ""),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchUpload</Code></Error>",
        ),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchBucket</Code></Error>",
        ),
    ]);
    let s3 = client(&endpoint);
    run(async {
        let id = s3
            .create_multipart("a/k", "text/plain", true)
            .await
            .unwrap();
        assert_eq!(id, "up+/=");
        let error = s3
            .create_multipart("a/k", "text/plain", false)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Response { .. }), "{error:?}");
        s3.abort_multipart("a/k", &id).await.unwrap();
        s3.abort_multipart("a/k", &id).await.unwrap();
        let error = s3.abort_multipart("a/k", &id).await.unwrap_err();
        assert_eq!(status(&error), (404, Some("NoSuchBucket")));
    });
    let requests = server.join().unwrap();
    let create = &requests[0];
    assert_eq!(request_line(create), "POST /bucket/a/k?uploads HTTP/1.1");
    assert_eq!(header(create, "content-type"), Some("text/plain"));
    assert_eq!(
        header(create, "x-amz-server-side-encryption"),
        Some("AES256")
    );
    assert_eq!(header(create, "content-length"), Some("0"));
    assert_eq!(header(&requests[1], "x-amz-server-side-encryption"), None);
    assert_eq!(
        request_line(&requests[2]),
        "DELETE /bucket/a/k?uploadId=up%2B%2F%3D HTTP/1.1"
    );
}

#[test]
fn transient_failures_are_retried() {
    let unavailable = || {
        response(
            "503 Service Unavailable",
            &[],
            "<Error><Code>SlowDown</Code></Error>",
        )
    };
    let (endpoint, server) = fake(vec![
        unavailable(),
        response("429 Too Many Requests", &[], ""),
        response("200 OK", &["x-amz-version-id: v"], ""),
        unavailable(),
        unavailable(),
        unavailable(),
        unavailable(),
    ]);
    let s3 = client(&endpoint);
    run(async {
        let stored = s3
            .put("k", Bytes::from_static(b"x"), &PutOptions::default())
            .await;
        assert!(matches!(stored.unwrap(), PutOutcome::Stored { .. }));
        let error = s3.head("k").await.unwrap_err();
        assert_eq!(status(&error), (503, None));
        assert_eq!(FailureKind::of(&error), Some(FailureKind::Unavailable));
    });
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 7);
    for request in &requests[..3] {
        assert_eq!(request_body(request), "x");
    }
}

/// Errors and debug output show no credential, signature, query or body.
#[test]
fn errors_and_debug_output_hold_no_secrets() {
    let secret_body = format!(
        "<Error><Code>AccessDenied</Code><Message>{SECRET} {TOKEN} \
         https://x/?X-Amz-Signature=abc</Message></Error>"
    );
    let (endpoint, server) = fake(vec![
        response("403 Forbidden", &[], &secret_body),
        response(
            "400 Bad Request",
            &[],
            &format!("<Error><Code>{SECRET} X-Amz-Signature</Code></Error>"),
        ),
        "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nab".into(),
    ]);
    let s3 = client(&endpoint);
    let version = "SECRET-VERSION-QUERY";
    let mut shown = Vec::new();
    let mut debug = String::new();
    run(async {
        let error = s3.get("k", Some(version), None).await.unwrap_err();
        assert_eq!(status(&error), (403, Some("AccessDenied")));
        shown.push(format!("{error} {error:?}"));
        let error = s3.get("k", Some(version), None).await.unwrap_err();
        assert_eq!(status(&error), (400, None));
        shown.push(format!("{error} {error:?}"));
        let object = s3.get("k", Some(version), None).await.unwrap().unwrap();
        let error = collect(object).await.unwrap_err();
        shown.push(format!("{error} {error:?}"));

        // Nothing listens on a port just released: every attempt is refused.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let s3 = client(&format!("http://{address}"));
        let error = s3.get("k", Some(version), None).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::Transport {
                    operation: "GetObject",
                    kind: TransportKind::Connect,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(FailureKind::of(&error), Some(FailureKind::Unavailable));
        shown.push(format!("{error} {error:?}"));
        shown.push(address.port().to_string());

        let lease = s3.lease().await.unwrap();
        let identity = Identity::Static(Credentials::new_with_token("SYNTHETICKEY", SECRET, TOKEN));
        debug = format!("{lease:?} {s3:?} {identity:?}");
        let error = s3
            .presign(&lease, &put("k"), SystemTime::now(), Duration::ZERO)
            .unwrap_err();
        shown.push(format!("{error} {error:?}"));
    });
    server.join().unwrap();
    let port = format!(":{}", shown.pop().unwrap());
    // Failure messages name only indices, so they never print what they
    // looked for or where.
    let forbidden = [
        SECRET,
        TOKEN,
        "SYNTHETICKEY",
        version,
        "X-Amz",
        "Signature",
        "http",
        &port,
    ];
    for (shown_index, text) in shown.iter().enumerate() {
        for (index, forbidden) in forbidden.iter().enumerate() {
            assert!(
                !text.contains(forbidden),
                "error {shown_index} holds forbidden text {index}"
            );
        }
    }
    for (index, secret) in [SECRET, TOKEN, "SYNTHETICKEY"].iter().enumerate() {
        assert!(!debug.contains(secret), "debug output holds secret {index}");
    }
}

fn put(key: &str) -> Presign<'_> {
    Presign {
        method: "PUT",
        key,
        query: &[],
        signed_headers: &[("content-length", "5")],
    }
}

fn query(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn lease(s3: &VersionedS3) -> Lease {
    run(s3.lease()).unwrap()
}

#[test]
fn presigned_sets_share_one_identity_and_instant() {
    let s3 = client("http://localhost:18333");
    let lease = lease(&s3);
    assert_eq!(lease.expiry(), None);
    // 2026-01-01T00:00:00Z.
    let signed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600);
    let expires = Duration::from_secs(600);
    let parts: Vec<_> = (1..=2)
        .map(|number| {
            let number = number.to_string();
            let request = Presign {
                method: "PUT",
                key: "compute/test/a b%",
                query: &[("partNumber", &number), ("uploadId", "opaque+/=upload")],
                signed_headers: &[("content-length", "5242880")],
            };
            s3.presign(&lease, &request, signed_at, expires).unwrap()
        })
        .collect();
    let completion = Presign {
        method: "POST",
        key: "compute/test/a b%",
        query: &[("uploadId", "opaque+/=upload")],
        signed_headers: &[],
    };
    let completion = s3.presign(&lease, &completion, signed_at, expires).unwrap();
    for url in parts.iter().chain([&completion]) {
        assert_eq!(url.path(), "/bucket/compute/test/a%20b%25");
        assert_eq!(
            query(url, "X-Amz-Algorithm").as_deref(),
            Some("AWS4-HMAC-SHA256")
        );
        assert_eq!(
            query(url, "X-Amz-Credential").as_deref(),
            Some("SYNTHETICKEY/20260101/us-east-1/s3/aws4_request")
        );
        assert_eq!(
            query(url, "X-Amz-Date").as_deref(),
            Some("20260101T000000Z")
        );
        assert_eq!(query(url, "X-Amz-Expires").as_deref(), Some("600"));
        assert_eq!(query(url, "X-Amz-Security-Token").as_deref(), Some(TOKEN));
        assert_eq!(query(url, "uploadId").as_deref(), Some("opaque+/=upload"));
        assert!(query(url, "X-Amz-Signature").is_some_and(|s| s.len() == 64));
        assert!(!url.as_str().to_ascii_lowercase().contains("checksum"));
        assert!(!url.as_str().contains(SECRET));
    }
    assert_eq!(query(&parts[0], "partNumber").as_deref(), Some("1"));
    assert_eq!(query(&parts[1], "partNumber").as_deref(), Some("2"));
    assert_eq!(
        query(&parts[0], "X-Amz-SignedHeaders").as_deref(),
        Some("content-length;host")
    );
    assert_eq!(query(&completion, "partNumber"), None);
    assert_eq!(
        query(&completion, "X-Amz-SignedHeaders").as_deref(),
        Some("host")
    );
    assert_ne!(
        query(&parts[0], "X-Amz-Signature"),
        query(&parts[1], "X-Amz-Signature")
    );
    // Signing is deterministic for one lease and instant.
    let again = s3
        .presign(&lease, &put("compute/test/a b%"), signed_at, expires)
        .unwrap();
    let same = s3
        .presign(&lease, &put("compute/test/a b%"), signed_at, expires)
        .unwrap();
    assert_eq!(again, same);

    let bucket = Presign {
        method: "PUT",
        key: "",
        query: &[("versioning", "")],
        signed_headers: &[],
    };
    let url = s3.presign(&lease, &bucket, signed_at, expires).unwrap();
    assert_eq!(url.path(), "/bucket");
    assert!(url.query().unwrap().starts_with("versioning&X-Amz-"));
}

#[test]
fn presign_refuses_reserved_names_and_lifetimes() {
    let s3 = client("http://localhost:18333");
    let lease = lease(&s3);
    let now = SystemTime::now();
    for expires in [
        Duration::ZERO,
        Duration::from_millis(1500),
        Duration::from_secs(604_801),
    ] {
        let error = s3.presign(&lease, &put("k"), now, expires).unwrap_err();
        assert!(matches!(error, Error::Argument { .. }), "{error:?}");
    }
    s3.presign(&lease, &put("k"), now, Duration::from_secs(604_800))
        .unwrap();
    let headers: [&[(&str, &str)]; 7] = [
        &[("Host", "x")],
        &[("authorization", "x")],
        &[("X-Amz-Date", "x")],
        &[("x-amz-security-token", "x")],
        &[("x-amz-content-sha256", "UNSIGNED-PAYLOAD")],
        &[("x-amz-checksum-crc32", "x")],
        &[("x-amz-sdk-checksum-algorithm", "CRC32")],
    ];
    for signed_headers in headers {
        let request = Presign {
            signed_headers,
            ..put("k")
        };
        let error = s3
            .presign(&lease, &request, now, Duration::from_secs(1))
            .unwrap_err();
        assert!(
            matches!(error, Error::Argument { .. }),
            "{signed_headers:?}"
        );
    }
    for request in [
        Presign {
            method: "PATCH",
            ..put("k")
        },
        Presign {
            query: &[("X-Amz-Expires", "1")],
            ..put("k")
        },
        Presign {
            query: &[("", "1")],
            ..put("k")
        },
    ] {
        let error = s3
            .presign(&lease, &request, now, Duration::from_secs(1))
            .unwrap_err();
        assert!(matches!(error, Error::Argument { .. }), "{request:?}");
    }
    let error = s3
        .presign(&lease, &put("a/../b"), now, Duration::from_secs(1))
        .unwrap_err();
    assert!(matches!(error, Error::Key { .. }), "{error:?}");
}

#[test]
fn constructors_check_bucket_region_and_origin() {
    let identity = || Identity::Static(Credentials::new("k", "s"));
    let local = "http://127.0.0.1:9000".parse().unwrap();
    for bucket in ["", "a/b", "..", "."] {
        let error = VersionedS3::at(bucket, "us-east-1", &local, identity()).unwrap_err();
        assert!(matches!(error, Error::Location { .. }), "{error:?}");
    }
    let error = VersionedS3::at("b", "", &local, identity()).unwrap_err();
    assert!(matches!(error, Error::Region), "{error:?}");
    for endpoint in [
        "http://169.254.169.254",
        "http://s3.example.com",
        "https://user:pass@s3.example.com",
        "https://s3.example.com/base",
    ] {
        let endpoint = endpoint.parse().unwrap();
        let error = VersionedS3::at("b", "us-east-1", &endpoint, identity()).unwrap_err();
        assert!(matches!(error, Error::Origin), "{error:?}");
        assert!(!format!("{error} {error:?}").contains("pass"));
    }
}

/// A provider whose credentials expire `lifetime` after each answer, and
/// which counts its answers.
#[derive(Debug)]
struct Expiring {
    lifetime: Duration,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl aws_credential_types::provider::ProvideCredentials for Expiring {
    fn provide_credentials<'a>(
        &'a self,
    ) -> aws_credential_types::provider::future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let expiry = SystemTime::now() + self.lifetime;
        let key = format!("SYNTHETICKEY{call}");
        let credentials =
            aws_credential_types::Credentials::new(key, SECRET, None, Some(expiry), "test");
        aws_credential_types::provider::future::ProvideCredentials::ready(Ok(credentials))
    }
}

#[test]
fn leases_fetch_again_for_a_minimum_validity() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let provider = Expiring {
        lifetime: Duration::from_secs(600),
        calls: calls.clone(),
    };
    let identity = Identity::Provider(
        aws_credential_types::provider::SharedCredentialsProvider::new(provider),
    );
    let endpoint = "http://127.0.0.1:9".parse().unwrap();
    let s3 = VersionedS3::at("bucket", "us-east-1", &endpoint, identity).unwrap();
    let count = || calls.load(std::sync::atomic::Ordering::SeqCst);
    let expires_within = |lease: &Lease, low: u64, high: u64| {
        let left = lease
            .expiry()
            .unwrap()
            .duration_since(SystemTime::now())
            .unwrap();
        (Duration::from_secs(low)..=Duration::from_secs(high)).contains(&left)
    };
    run(async {
        // Ten minutes is more than the 5-minute margin: reused.
        let first = s3.lease().await.unwrap();
        assert!(expires_within(&first, 590, 600));
        s3.lease().await.unwrap();
        s3.lease_valid_for(Duration::from_secs(60)).await.unwrap();
        assert_eq!(count(), 1);
        // An hour is more than is left: fetched again, and returned even
        // though the provider's answer is no longer-lived.
        let longer = s3.lease_valid_for(Duration::from_secs(3600)).await.unwrap();
        assert_eq!(count(), 2);
        assert!(expires_within(&longer, 590, 600));
        let url = s3
            .presign(
                &longer,
                &put("k"),
                SystemTime::now(),
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(query(&url, "X-Amz-Credential").is_some_and(|c| c.starts_with("SYNTHETICKEY1/")));
    });
}

/// A provider whose credentials expire `lifetime` after each answer, which
/// counts the times it is asked and answers once `gate` has a permit for it.
#[derive(Debug)]
struct Gated {
    lifetime: Duration,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Gated {
    fn new(lifetime: Duration, permits: usize) -> Self {
        Self {
            lifetime,
            gate: std::sync::Arc::new(tokio::sync::Semaphore::new(permits)),
            calls: std::sync::Arc::default(),
        }
    }
}

impl aws_credential_types::provider::ProvideCredentials for Gated {
    fn provide_credentials<'a>(
        &'a self,
    ) -> aws_credential_types::provider::future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        aws_credential_types::provider::future::ProvideCredentials::new(async move {
            self.gate.acquire().await.unwrap().forget();
            let expiry = SystemTime::now() + self.lifetime;
            let key = format!("SYNTHETICKEY{call}");
            Ok(aws_credential_types::Credentials::new(
                key,
                SECRET,
                None,
                Some(expiry),
                "test",
            ))
        })
    }
}

/// The access key `lease` signs with.
fn lease_key(s3: &VersionedS3, lease: &Lease) -> String {
    let url = s3
        .presign(lease, &put("k"), SystemTime::now(), Duration::from_secs(1))
        .unwrap();
    let credential = query(&url, "X-Amz-Credential").unwrap();
    credential.split('/').next().unwrap().to_owned()
}

#[test]
fn leases_wanted_at_once_share_one_fetch_even_when_it_falls_short() {
    // One-hour credentials can never cover a one-hour URL and its margin.
    let provider = Gated::new(Duration::from_secs(3600), 0);
    let (gate, calls) = (provider.gate.clone(), provider.calls.clone());
    let identity = Identity::Provider(
        aws_credential_types::provider::SharedCredentialsProvider::new(provider),
    );
    let endpoint = "http://127.0.0.1:9".parse().unwrap();
    let s3 = VersionedS3::at("bucket", "us-east-1", &endpoint, identity).unwrap();
    let count = || calls.load(std::sync::atomic::Ordering::SeqCst);
    let validity = Duration::from_secs(3660);
    run(async {
        let leases = futures_util::future::join_all((0..10).map(|_| s3.lease_valid_for(validity)));
        // Every lease has been asked for, and one fetch is waiting for the
        // provider; enough permits for one fetch each would not be needed.
        let release = async {
            assert_eq!(count(), 1);
            gate.add_permits(10);
        };
        let (leases, ()) = futures_util::future::join(leases, release).await;
        assert_eq!(count(), 1);
        for lease in leases {
            let lease = lease.unwrap();
            assert_eq!(lease_key(&s3, &lease), "SYNTHETICKEY0");
            let left = lease.expiry().unwrap().duration_since(SystemTime::now());
            assert!(left.unwrap() > Duration::from_secs(3590));
        }
        // A later caller still asks again: the cached answer falls short.
        let later = s3.lease_valid_for(validity).await.unwrap();
        assert_eq!(
            (count(), lease_key(&s3, &later)),
            (2, "SYNTHETICKEY1".into())
        );
    });
}

#[test]
fn requests_with_usable_credentials_do_not_wait_for_a_fetch() {
    let (endpoint, server) = fake(vec![response("404 Not Found", &[], "")]);
    // The first answer is immediate; the second waits for the test.
    let provider = Gated::new(Duration::from_secs(3600), 1);
    let (gate, calls) = (provider.gate.clone(), provider.calls.clone());
    let identity = Identity::Provider(
        aws_credential_types::provider::SharedCredentialsProvider::new(provider),
    );
    let s3 = VersionedS3::at("bucket", "us-east-1", &endpoint.parse().unwrap(), identity).unwrap();
    let count = || calls.load(std::sync::atomic::Ordering::SeqCst);
    run(async {
        let first = s3.lease().await.unwrap();
        assert_eq!(lease_key(&s3, &first), "SYNTHETICKEY0");
        let longer = s3.lease_valid_for(Duration::from_secs(3660));
        let request = async {
            // The fetch for the longer lease is waiting for the provider.
            assert_eq!(count(), 2);
            let head = tokio::time::timeout(Duration::from_secs(5), s3.head("k")).await;
            gate.add_permits(1);
            head
        };
        let (longer, head) = futures_util::future::join(longer, request).await;
        assert_eq!(
            head.expect("the request waited for the fetch").unwrap(),
            None
        );
        assert_eq!(lease_key(&s3, &longer.unwrap()), "SYNTHETICKEY1");
    });
    let requests = server.join().unwrap();
    let authorization = header(&requests[0], "authorization").unwrap();
    assert!(authorization.contains("Credential=SYNTHETICKEY0/"));
}

#[test]
fn erase_deletes_every_version_of_exactly_one_key() {
    // `k.zst` shares the prefix, and must keep its version and marker.
    let first = listing(
        "k",
        true,
        "<NextKeyMarker>k</NextKeyMarker><NextVersionIdMarker>v2</NextVersionIdMarker>",
        &format!("{}{}", marker("k", "m1"), version("k", "v2", false)),
    );
    let last = listing(
        "k",
        true,
        "<NextKeyMarker>k.zst</NextKeyMarker><NextVersionIdMarker>o1</NextVersionIdMarker>",
        &format!(
            "{}{}{}",
            version("k", "v1", false),
            marker("k.zst", "o2"),
            version("k.zst", "o1", false)
        ),
    );
    let empty = listing("k", false, "", &version("k.zst", "o1", false));
    let deleted = || response("204 No Content", &[], "");
    let denied = "<Error><Code>AccessDenied</Code></Error>";
    let (endpoint, server) = fake(vec![
        response("200 OK", &[], &first),
        response("200 OK", &[], &last),
        deleted(),
        deleted(),
        deleted(),
        response("200 OK", &[], &empty),
        response(
            "200 OK",
            &[],
            &listing("k", false, "", &version("k", "v1", true)),
        ),
        response("403 Forbidden", &[], denied),
    ]);
    // The key-value store erases through the same requests, blocking.
    let kv = S3Kv::new(
        &endpoint,
        "us-east-1",
        "s3://bucket".parse().unwrap(),
        Credentials::new("SYNTHETICKEY", SECRET),
    )
    .unwrap();
    kv.erase(b"k").unwrap();
    kv.erase(b"k").unwrap();
    let error = run(client(&endpoint).erase("k")).unwrap_err();
    assert_eq!(status(&error), (403, Some("AccessDenied")));

    let requests = server.join().unwrap();
    let lines: Vec<_> = requests.iter().map(|r| request_line(r)).collect();
    assert!(lines[1].contains("key-marker=k&version-id-marker=v2"));
    // Oldest first, then delete markers.
    assert_eq!(
        lines[2..5],
        ["v1", "v2", "m1"].map(|id| format!("DELETE /bucket/k?versionId={id} HTTP/1.1"))
    );
    assert!(lines[5].starts_with("GET /bucket?") || lines[5].starts_with("GET /bucket/?"));
}
