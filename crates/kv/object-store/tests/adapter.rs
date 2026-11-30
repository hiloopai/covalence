use std::{
    cell::Cell,
    io::{self, Cursor, Read, Write},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use covalence_kv_object_store::{Error, ObjectStoreKv, object_store};
use covalence_kv_trait::{Error as KvError, Kv};
use object_store::{
    ObjectStoreExt,
    memory::InMemory,
    path::Path,
    throttle::{ThrottleConfig, ThrottledStore},
};

fn memory() -> ObjectStoreKv<InMemory> {
    ObjectStoreKv::new(InMemory::new())
}

fn behavior(store: &dyn Kv) {
    assert_eq!(store.get(b"missing").unwrap(), None);
    assert_eq!(store.size(b"missing").unwrap(), None);
    assert!(!store.exists(b"missing").unwrap());
    assert_eq!(store.get_range(b"missing", 0, 0).unwrap(), None);
    let mut output = b"unchanged".to_vec();
    assert_eq!(store.get_to(b"missing", &mut output).unwrap(), None);
    assert_eq!(output, b"unchanged");

    store.put(b"key", "first".into()).unwrap();
    store.put(b"key", "hello".into()).unwrap();
    assert!(store.exists(b"key").unwrap());
    assert_eq!(store.size(b"key").unwrap(), Some(5));
    assert_eq!(store.get(b"key").unwrap().unwrap(), "hello");
    for (start, len, expected) in [
        (1, 3, "ell"),
        (3, 10, "lo"),
        (0, 0, ""),
        (5, 1, ""),
        (10, 1, ""),
        (u64::MAX, u64::MAX, ""),
        (2, u64::MAX, "llo"),
    ] {
        assert_eq!(
            store.get_range(b"key", start, len).unwrap().unwrap(),
            expected
        );
    }
    store.put(b"empty", "".into()).unwrap();
    assert_eq!(store.size(b"empty").unwrap(), Some(0));
    assert_eq!(store.get(b"empty").unwrap().unwrap(), "");
    assert_eq!(store.get_range(b"empty", 0, 8).unwrap().unwrap(), "");
    assert_eq!(store.get_to(b"empty", &mut output).unwrap(), Some(0));
}

#[test]
fn memory_behavior() {
    behavior(&memory());
}

#[test]
fn shared_dynamic_backend_retains_identity_and_upstream_access() {
    let upstream: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let store = ObjectStoreKv::new(Arc::clone(&upstream));
    let cloned = store.clone();
    assert!(Arc::ptr_eq(store.object_store(), &upstream));
    assert!(Arc::ptr_eq(cloned.object_store(), &upstream));

    cloned.put(b"adapter", "shared".into()).unwrap();
    let value = futures_executor::block_on(async {
        upstream
            .get(&Path::from("adapter"))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
    });
    assert_eq!(value, "shared");
    futures_executor::block_on(upstream.put(&Path::from("upstream"), "visible".into())).unwrap();
    assert_eq!(store.get(b"upstream").unwrap().unwrap(), "visible");
}

#[test]
fn attributes_follow_value_size_for_direct_and_multipart_uploads() {
    use object_store::{Attribute, Attributes};

    fn attributes(store: &ObjectStoreKv<InMemory>, key: &str) -> Attributes {
        futures_executor::block_on(store.object_store().get(&Path::parse(key).unwrap()))
            .unwrap()
            .attributes
    }

    let selected = Attributes::from_iter([(Attribute::StorageClass, "STANDARD_IA")]);
    let store = memory().with_attributes(selected.clone(), 4);
    store.put(b"small", "abc".into()).unwrap();
    assert!(attributes(&store, "small").is_empty());
    store.put(b"boundary", "abcd".into()).unwrap();
    assert_eq!(attributes(&store, "boundary"), selected);
    store
        .put_from(b"small-reader", &mut Cursor::new(b"abc"), 3)
        .unwrap();
    assert!(attributes(&store, "small-reader").is_empty());
    store
        .put_from(b"boundary-reader", &mut Cursor::new(b"abcd"), 4)
        .unwrap();
    assert_eq!(attributes(&store, "boundary-reader"), selected);
    futures_executor::block_on(store.aput(b"async", "abcd".into())).unwrap();
    assert_eq!(attributes(&store, "async"), selected);

    let boundary = 8 * 1024 * 1024 + 2;
    let store = store.with_attributes(selected.clone(), boundary);
    store
        .put_from(b"multipart-small", &mut io::repeat(b'x'), boundary - 1)
        .unwrap();
    assert!(attributes(&store, "multipart-small").is_empty());
    store
        .put_from(b"multipart-boundary", &mut io::repeat(b'x'), boundary)
        .unwrap();
    assert_eq!(attributes(&store, "multipart-boundary"), selected);

    let store = store.with_attributes(selected.clone(), 0);
    store.put(b"empty", "".into()).unwrap();
    assert_eq!(attributes(&store, "empty"), selected);
}

#[cfg(feature = "fs")]
#[test]
fn local_behavior() {
    let directory = tempfile::tempdir().unwrap();
    let store = ObjectStoreKv::new(
        object_store::local::LocalFileSystem::new_with_prefix(directory.path()).unwrap(),
    );
    behavior(&store);
}

#[test]
fn rejects_keys_without_creating_normalized_aliases() {
    let store = memory();
    for key in [
        b"".as_slice(),
        b"/key",
        b"key/",
        b"folder//key",
        b".",
        b"..",
        b"folder/../key",
        b"./key",
        b"folder/./key",
        b"folder\\key",
        b"nul\0key",
        b"line\nkey",
        b"control\x1fkey",
        b"delete\x7fkey",
        b"nonutf8\xff",
    ] {
        let Err(KvError::Backend { source }) = store.put(key, "value".into()) else {
            panic!("accepted {key:?}");
        };
        assert!(
            matches!(source.downcast_ref(), Some(Error::Key { key: rejected }) if rejected == key)
        );
        assert!(store.get(key).is_err());
        assert!(store.size(key).is_err());
        assert!(store.get_range(key, 0, 1).is_err());
        assert!(store.put_from(key, &mut Cursor::new(b"x"), 1).is_err());
        assert!(store.get_to(key, &mut Vec::new()).is_err());
    }
    assert_eq!(store.get(b"key").unwrap(), None);
    // Neither percent escapes nor Unicode are decoded or normalized by the adapter.
    for key in [
        "folder/%2e%2e/key",
        "folder/%2Fkey",
        "日本語/é",
        "spaces and % signs",
    ] {
        store.put(key.as_bytes(), "value".into()).unwrap();
        let upstream =
            futures_executor::block_on(store.object_store().get(&Path::parse(key).unwrap()))
                .unwrap();
        assert_eq!(
            futures_executor::block_on(upstream.bytes()).unwrap(),
            "value"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_operations_poll_non_clone_upstream_and_keep_semantics() {
    use futures_util::FutureExt;

    let upstream = ThrottledStore::new(
        InMemory::new(),
        ThrottleConfig {
            wait_get_per_call: Duration::from_millis(5),
            wait_put_per_call: Duration::from_millis(5),
            ..Default::default()
        },
    );
    // ThrottledStore is not Clone; only the Kv trait object needs an Arc.
    let store = ObjectStoreKv::new(upstream).into_dyn();
    // A pending upstream timer must be returned to the caller's executor.
    assert!(
        store
            .aput(b"cancelled", "value".into())
            .now_or_never()
            .is_none()
    );
    assert_eq!(store.aget(b"cancelled").await.unwrap(), None);
    assert!(store.aget(b"key").now_or_never().is_none());
    store.aput(b"key", "first".into()).await.unwrap();
    store.aput(b"key", "hello".into()).await.unwrap();
    assert_eq!(store.aget(b"key").await.unwrap().unwrap(), "hello");
    assert_eq!(store.asize(b"key").await.unwrap(), Some(5));
    assert!(store.aexists(b"key").await.unwrap());
    assert!(!store.aexists(b"missing").await.unwrap());
    assert_eq!(
        store
            .aget_range(b"key", 2, u64::MAX)
            .await
            .unwrap()
            .unwrap(),
        "llo"
    );
    assert_eq!(
        store
            .aget_range(b"key", u64::MAX, 1)
            .await
            .unwrap()
            .unwrap(),
        ""
    );
    assert_eq!(store.aget_range(b"missing", 0, 0).await.unwrap(), None);
    assert!(store.aput(b"/invalid", "value".into()).await.is_err());
    assert!(store.aget(b"/invalid").await.is_err());
    assert!(store.asize(b"/invalid").await.is_err());
    assert!(store.aexists(b"/invalid").await.is_err());
    assert!(store.aget_range(b"/invalid", 0, 1).await.is_err());
}

#[test]
fn async_transfers_drive_timers_without_a_caller_tokio_runtime() {
    let store = ObjectStoreKv::new(ThrottledStore::new(
        InMemory::new(),
        ThrottleConfig {
            wait_get_per_call: Duration::from_millis(2),
            wait_put_per_call: Duration::from_millis(2),
            ..Default::default()
        },
    ))
    .with_multipart(3, 2);
    assert!(tokio::runtime::Handle::try_current().is_err());
    futures_executor::block_on(async {
        // More than one part exercises the async multipart path too.
        store.aput(b"key", "0123456789".into()).await.unwrap();
        assert_eq!(store.aget(b"key").await.unwrap().unwrap(), "0123456789");
        assert_eq!(store.asize(b"key").await.unwrap(), Some(10));
        assert!(store.aexists(b"key").await.unwrap());
        assert_eq!(
            store.aget_range(b"key", 8, 99).await.unwrap().unwrap(),
            "89"
        );
    });
    assert!(tokio::runtime::Handle::try_current().is_err());
}

#[test]
fn sync_bridge_drives_upstream_timers_inside_either_tokio_runtime() {
    for mut builder in [
        tokio::runtime::Builder::new_current_thread(),
        tokio::runtime::Builder::new_multi_thread(),
    ] {
        builder.enable_all().build().unwrap().block_on(async {
            let store = ObjectStoreKv::new(ThrottledStore::new(
                InMemory::new(),
                ThrottleConfig {
                    wait_get_per_call: Duration::from_millis(2),
                    wait_put_per_call: Duration::from_millis(2),
                    ..Default::default()
                },
            ));
            store.put(b"key", "value".into()).unwrap();
            assert_eq!(store.get(b"key").unwrap().unwrap(), "value");
            drop(store);
        });
    }
}

struct LocalReader {
    cursor: Cursor<Vec<u8>>,
    calls: Rc<Cell<usize>>,
}

impl Read for LocalReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.calls.set(self.calls.get() + 1);
        self.cursor.read(bytes)
    }
}

struct LocalWriter(Rc<Cell<usize>>, Vec<u8>);

impl Write for LocalWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.set(self.0.get() + 1);
        self.1.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        panic!("the key-value adapter must not flush a caller's writer");
    }
}

fn streams(store: &dyn Kv) {
    let len = 8 * 1024 * 1024 + 17;
    let mut reader = LocalReader {
        cursor: Cursor::new(vec![b'x'; len + 4]),
        calls: Rc::new(Cell::new(0)),
    };
    store.put_from(b"stream", &mut reader, len as u64).unwrap();
    assert_eq!(reader.cursor.position(), len as u64);
    assert!(reader.calls.get() > 1);
    let mut writer = LocalWriter(Rc::new(Cell::new(0)), Vec::new());
    assert_eq!(
        store.get_to(b"stream", &mut writer).unwrap(),
        Some(len as u64)
    );
    assert_eq!(writer.1, vec![b'x'; len]);
    assert!(writer.0.get() > 0);

    store
        .put_from(b"zero", &mut Cursor::new(b"tail"), 0)
        .unwrap();
    assert_eq!(store.get(b"zero").unwrap().unwrap(), "");
    for announced in [5, len + 1] {
        let actual = if announced < len { 1 } else { len };
        let error = store
            .put_from(
                b"stream",
                &mut Cursor::new(vec![b'y'; actual]),
                announced as u64,
            )
            .unwrap_err();
        assert!(
            matches!(error, KvError::Io { source } if source.kind() == io::ErrorKind::UnexpectedEof)
        );
        assert_eq!(store.size(b"stream").unwrap(), Some(len as u64));
        assert_eq!(store.get_range(b"stream", 0, 1).unwrap().unwrap(), "x");
    }
    let error = store
        .put_from(b"stream", &mut Failing, len as u64)
        .unwrap_err();
    assert!(matches!(error, KvError::Io { source } if source.kind() == io::ErrorKind::BrokenPipe));
    assert_eq!(store.get_range(b"stream", 0, 1).unwrap().unwrap(), "x");
    assert!(matches!(
        store.get_to(b"stream", &mut Failing),
        Err(KvError::Io { .. })
    ));
}

struct Failing;

impl Read for Failing {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

impl Write for Failing {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn streams_with_non_send_io_and_preserves_objects_on_reader_failures() {
    streams(&memory().with_multipart(4 * 1024 * 1024, 3));
}

#[cfg(feature = "fs")]
#[test]
fn streams_local_files_and_preserves_upstream_errors() {
    let directory = tempfile::tempdir().unwrap();
    let store = ObjectStoreKv::new(
        object_store::local::LocalFileSystem::new_with_prefix(directory.path()).unwrap(),
    );
    streams(&store);
    std::fs::create_dir(directory.path().join("directory")).unwrap();
    let Err(KvError::Backend { source }) = store.put(b"directory", "value".into()) else {
        panic!("writing over a directory should fail");
    };
    assert!(source.downcast_ref::<object_store::Error>().is_some());
    // Multipart aborts should remove their unpublished local files.
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 3);
}

#[cfg(all(feature = "fs", unix))]
#[test]
fn local_filesystem_follows_symlinks_outside_its_root() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("existing"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
    let store = ObjectStoreKv::new(
        object_store::local::LocalFileSystem::new_with_prefix(root.path()).unwrap(),
    );
    assert!(store.put(b"../escaped", "bad".into()).is_err());
    assert!(store.put(b"link/../escaped", "bad".into()).is_err());
    assert_eq!(store.get(b"link/existing").unwrap().unwrap(), "outside");
    store
        .put(b"link/created", "through symlink".into())
        .unwrap();
    assert_eq!(
        std::fs::read(outside.path().join("created")).unwrap(),
        b"through symlink"
    );
}

#[tokio::test]
async fn streamed_create_checks_eof_and_never_overwrites() {
    use covalence_lib_data::{ByteStream, Bytes};
    use futures_util::{StreamExt, stream};

    fn chunks(items: Vec<io::Result<Bytes>>) -> ByteStream<'static> {
        Box::pin(stream::iter(items))
    }

    let store = memory().with_multipart(4, 1);
    let left = store.aput_new_from(b"key", chunks(vec![Ok("ab".into()), Ok("cd".into())]), 4);
    let right = store.aput_new_from(b"key", chunks(vec![Ok("efgh".into())]), 4);
    let (left, right) = futures_util::join!(left, right);
    let left = left.unwrap();
    assert_ne!(left, right.unwrap());
    let (len, mut body) = store.aget_stream(b"key").await.unwrap().unwrap();
    assert_eq!(len, 4);
    let mut value = Vec::new();
    while let Some(part) = body.next().await {
        value.extend_from_slice(&part.unwrap());
    }
    assert_eq!(value, if left { b"abcd" } else { b"efgh" });
    assert!(store.aget_stream(b"missing").await.unwrap().is_none());

    let failure = io::Error::other("source failed after yielding its advertised length");
    for source in [
        chunks(vec![Ok("ab".into())]),
        chunks(vec![Ok("abcd".into()), Ok("e".into())]),
        chunks(vec![Ok("abcd".into()), Err(failure)]),
    ] {
        assert!(matches!(
            store.aput_new_from(b"invalid", source, 4).await,
            Err(KvError::Io { .. })
        ));
        assert!(store.aget(b"invalid").await.unwrap().is_none());
    }
}
