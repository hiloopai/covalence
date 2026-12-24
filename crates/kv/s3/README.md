# Covalence S3 key-value store

`S3Kv` stores byte values as objects in an
[Amazon S3](https://docs.aws.amazon.com/AmazonS3/latest/API/Welcome.html)
bucket, or on another server implementing the S3 API. Its async methods use Covalence's
`ObjectStoreKv` adapter over Apache Arrow's
[`object_store`](https://docs.rs/object_store/0.14.2), with AWS SDK
configuration and refreshable credentials. An `S3Location` names a bucket and
an optional object prefix.

Use `covalence-cas-kv` to build a content-addressed store
([CAS](https://en.wikipedia.org/wiki/Content-addressable_storage)) over it.

```rust
use covalence_kv_s3::{Credentials, Error, S3Kv, S3Location};
use covalence_kv_trait::Kv;

let location: S3Location = "s3://bucket/some/prefix".parse()?;
assert_eq!(location.to_string(), "s3://bucket/some/prefix/");
let credentials = Credentials::new("key", "secret");
let store = S3Kv::new("http://localhost:9000", "us-east-1", location, credentials)?;
// Invalid keys fail before a request is sent.
let Err(covalence_kv_trait::Error::Backend { source }) = store.get(b"a//b") else {
    panic!("expected a backend error");
};
assert!(matches!(source.downcast_ref(), Some(Error::Key { .. })));
# Ok::<(), Error>(())
```

- `S3Kv::new` takes an endpoint, a region and fixed `Credentials`, optionally
  including a session token.
- `S3Kv::from_aws` finds the region, endpoint and credentials as the AWS SDKs
  do. Credentials are fetched at the first request and refreshed when needed.
  `AwsOptions` can override the profile and region.
- Keys must be nonempty UTF-8, with nonempty `/`-separated segments other than
  `.` and `..`, without backslashes or ASCII controls. Leading or trailing `/`
  is rejected. Accepted keys are passed unchanged.
- Async reads and writes use the Apache Arrow client with bounded multipart
  writes. Create-only writes use an S3 precondition on the PUT or multipart
  completion. The adapter validates the stream length before publishing it.
- Async GET reports a miss only on an unambiguous 404 `NoSuchKey` response.
  HEAD allows a bare 404 as an existence hint. Access failures and outages
  remain backend errors and can be classified with `FailureKind::of`.
- Synchronous requests retain the existing S3 transport for versioned reads,
  signed range downloads and caller-owned readers and writers.
- `S3Kv::list_with` lists a page of keys under a prefix, optionally after a
  key and up to a page size, with each object's size and modification time.
  `S3Kv::alist_with` does the same inside a Tokio runtime without blocking.
  Pages that break the prefix, encoding or pagination contract fail.
- `S3Kv::erase` deletes every version of an object and its delete markers, one
  request each. It needs `s3:ListBucketVersions` and `s3:DeleteObjectVersion`,
  and does not reach the parts of unfinished multipart uploads.
- Configure S3 lifecycle cleanup for multipart uploads interrupted by
  cancellation or process termination.

The async key-value transport emits `tracing` spans without object names,
URLs, credentials or bodies. For a single PUT, `s3.put_object` starts when
the input stream is complete, before signing and computing the S3 checksum.
Each `s3.http.request` covers one attempt and ends at headers for successful
GETs and PUTs. Error responses and multipart completion can require reading
the response body. A nested `s3.connect` covers a new connection attempt,
including name resolution and TLS. Pooled requests usually skip this step.

## Versioned S3 requests

`VersionedS3` sends async requests to one bucket for callers that manage
[S3 object versions](https://docs.aws.amazon.com/AmazonS3/latest/userguide/Versioning.html)
themselves. It shares the AWS configuration, credential refresh, SigV4
signer and async HTTP client setup of `S3Kv`, without a key prefix or
key-value semantics. It trusts the platform's TLS roots and connects
directly, ignoring proxy variables.

- `VersionedS3::from_aws` reads the AWS configuration as `S3Kv::from_aws`
  does. `VersionedS3::at` takes an endpoint, region and identity directly.
  Plain HTTP is accepted only for `localhost` and loopback or private
  addresses.
- PUT can require that the key is free (`If-None-Match: *`), send
  `Content-MD5` and request SSE-S3 encryption. It returns the version ID S3
  assigns.
- GET can pin a version and an exact byte range. It returns once the headers
  arrive and streams the body, checking its length.
- Version listings page with key and version markers and keep delete markers
  apart. Bucket versioning and default encryption can be read.
- `VersionedS3::erase` deletes every version of one key and its delete markers.
- `presign` signs URLs for a fixed instant with one leased identity, with
  `UNSIGNED-PAYLOAD` and no checksum headers, for clients such as multipart
  uploaders. `lease_valid_for` refreshes cached credentials that would
  expire before the URLs do.
- Errors keep the HTTP status and S3 error code, never the URL, query or
  response body.
