# Covalence object-store adapter

`ObjectStoreKv` implements Covalence's key-value store trait over
[Apache Arrow's `object_store`](https://docs.rs/object_store/0.14.2).
Use it with `covalence-cas-kv` to make a content-addressed store
([CAS](https://en.wikipedia.org/wiki/Content-addressable_storage)).

```rust
use covalence_kv_object_store::{ObjectStoreKv, object_store::memory::InMemory};
use covalence_kv_trait::Kv;

let store = ObjectStoreKv::new(InMemory::new());
store.put(b"folder/key", "hello".into())?;
assert_eq!(store.get_range(b"folder/key", 3, 10)?.unwrap(), "lo");
assert_eq!(store.size(b"missing")?, None);
# Ok::<(), covalence_kv_trait::Error>(())
```

The `object_store` re-export is the exact dependency version accepted by this
adapter. `ObjectStoreKv<S>` owns the supplied backend by value, without requiring
it to be `Clone`. `ObjectStoreKv::object_store` borrows it for listing, conditional
writes, versioned reads, and Arrow or Parquet integrations. Pass `Arc<S>` or
`Arc<dyn ObjectStore>` when shared ownership or dynamic dispatch is needed. The
adapter is `Clone` when its backend is `Clone`.

Construct and configure backends with the upstream builders. The default `fs`
feature includes local storage; `aws`, `azure`, `gcp`, and `http` enable the
corresponding upstream backends. Memory storage needs no feature. The
`integration` feature enables `object_store::integration`, the upstream
conformance tests for `ObjectStore` implementations; enable it in
dev-dependencies only.

`ObjectStoreKv::with_attributes` sets upstream object attributes for values at
or above a byte-size threshold, including multipart uploads. Smaller values
use empty attributes and backend defaults. For example, this can select an S3
storage class only for larger objects.

- Puts replace existing objects. Backend failures remain available as
  `object_store::Error` inside `covalence_kv_trait::Error::Backend`; only an
  upstream `NotFound` becomes a missing value.
- Keys must be nonempty UTF-8, with nonempty `/`-separated segments other than
  `.` and `..`. Leading or trailing `/`, backslashes, and ASCII controls are
  rejected. Accepted keys are passed unchanged; upstream backends may impose
  further restrictions.
- Size and existence use metadata requests. Ranges use a metadata request
  followed by a bounded range request, clipped at the end of the object.
  Version or ETag conditions are forwarded when present in the metadata.
- Async methods poll upstream futures in the shared Tokio runtime's context.
  Callers can use other executors; no Tokio runtime is needed on their thread.
- Sync methods block on a shared Tokio runtime. Run them on blocking workers
  when using an async application. Readers and writers need not be `Send`.
- Uploads default to one 8 MiB part at a time and use multipart uploads for
  larger values. `with_multipart` configures part size and bounded concurrency.
  `put_from` reads parts incrementally; owned values use slices without copying.
  Failed reads abort before completing the upload, preserving any previous
  object. Backend multipart size and part-count limits apply; backends may
  buffer parts internally. In-flight parts finish before failed uploads are
  aborted, and an abort failure retains both errors. Configure lifecycle cleanup
  for uploads interrupted by process termination or async future cancellation.
- `get_to` and `aget_stream` forward upstream chunks without collecting
  the value.
- `aput_new_from` buffers at most one configured part and publishes it with
  the backend's atomic create operation after checking the length and EOF.
  The generic adapter returns `Unsupported` above that size because the
  upstream multipart interface has no portable create-only mode.

`object_store::local::LocalFileSystem` is **not a filesystem sandbox**. It
follows symlinks, including links outside its configured root. The adapter
rejects traversal components in keys but does not change that behavior. Use a
root whose contents are trusted, or enforce filesystem isolation externally.
