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
- Async operations use the Apache Arrow client with bounded multipart writes.
  Create-only writes use an S3 precondition on the PUT or multipart completion.
  The adapter validates the stream length before publishing it.
- Async GET reports a miss only on an unambiguous 404 `NoSuchKey` response.
  HEAD allows a bare 404 as an existence hint. Access failures and outages
  remain backend errors and can be classified with `FailureKind::of`.
- Synchronous requests retain the existing S3 transport for versioned reads,
  signed range downloads and caller-owned readers and writers.
- Configure S3 lifecycle cleanup for multipart uploads interrupted by
  cancellation or process termination.
