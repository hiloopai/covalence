//! Interrupt every write, including the uncertain case where bytes reached storage.
use covalence_cas_bench::CountingCas;
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::*;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as Failure, Get, Put};
use covalence_lib_cid::Cid;
use covalence_lib_data::Bytes;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

#[derive(Default)]
struct Fault {
    inner: MemoryCas,
    reads: AtomicUsize,
    nth: AtomicUsize,
    after: bool,
}
impl Get for Fault {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Failure> {
        self.reads.fetch_add(1, SeqCst);
        self.inner.get_unchecked(key)
    }
}
impl Put for Fault {
    fn put(&self, data: Bytes) -> Result<Cid, Failure> {
        let fail = self.nth.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)) == Ok(1);
        if !fail {
            return self.inner.put(data);
        }
        if self.after {
            let _: Cid = self.inner.put(data)?;
        }
        Err(Failure::Backend {
            source: "interrupted".into(),
        })
    }
}
impl AsyncGet for Fault {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        self.inner.aget_unchecked(key)
    }
}
impl AsyncPut for Fault {
    fn aput(&self, data: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move { self.put(data) })
    }
}
impl Cas for Fault {}
fn doc(n: u32) -> Document {
    let mut d = Document::new(DocId::new(n.to_be_bytes().to_vec()).unwrap());
    d.text.insert("body".into(), words(["common", "word"]));
    d.payload = n.to_be_bytes().to_vec().into();
    d
}
fn add(n: u32) -> Batch {
    Batch {
        add: vec![doc(n)],
        ..Batch::default()
    }
}
fn hits(cas: Arc<dyn Cas>, root: Root) -> Vec<Hit> {
    let store = SegmentStore::new(cas.clone(), 0);
    for key in store.blocks(root).unwrap() {
        assert!(cas.get(&key).unwrap().is_some());
    }
    store
        .open(root)
        .unwrap()
        .search(
            &Query::Word {
                field: "body".into(),
                word: "common".into(),
            },
            &[Sort::Score],
            usize::MAX,
            None,
        )
        .unwrap()
}
#[test]
fn cold_search_fetches_each_live_blob_once_and_rejects_cached_unknown_formats() {
    use covalence_cas_client::record::Record;
    use covalence_cas_trait::PutDrisl;

    let backend = Arc::new(Fault::default());
    let counts = Arc::new(CountingCas::new(backend.clone()));
    let cas: Arc<dyn Cas> = counts.clone();
    let writer = SegmentStore::new(cas.clone(), 0);
    let mut root = writer.create(Schema::new(["body"]).unwrap()).unwrap();
    for n in 0..5 {
        root = writer.append(root, &add(n)).unwrap();
    }
    root = writer
        .append(
            root,
            &Batch {
                delete: vec![Query::Id(doc(0).id)],
                ..Batch::default()
            },
        )
        .unwrap();
    let mut manifest = Manifest::load(&cas, root).unwrap();
    assert_eq!(manifest.segments.len(), 5);
    let bytes = manifest.encode().unwrap().len() as u64
        + manifest.segments[1..].iter().map(|s| s.size).sum::<u64>();
    let reader = SegmentStore::new(cas.clone(), 1 << 20);
    backend.reads.store(0, SeqCst);
    counts.take();
    let snapshot = reader.open(root).unwrap();
    let cold = counts.take();
    // The default batch implementation calls the backend once per blob.
    assert_eq!(backend.reads.load(SeqCst), 1 + 4);
    assert_eq!(cold.bytes_read, bytes);
    assert_eq!((cold.get, cold.get_many, cold.calls()), (1, 1, 2));
    assert_eq!(
        snapshot
            .search(&Query::All(vec![]), &[], 10, None)
            .unwrap()
            .len(),
        4
    );
    assert_eq!(counts.take().calls(), 0);
    reader.open(root).unwrap();
    let warm = counts.take();
    assert_eq!((warm.get, warm.calls()), (1, 1));
    manifest.segments[1].format = "future".into();
    let other = cas.put_bdasl(manifest.encode().unwrap().into()).unwrap();
    assert!(matches!(
        reader.open(Root::new(other).unwrap()),
        Err(Error::Format { .. })
    ));
}

#[test]
fn crash_and_retry() {
    enum Outcome {
        Root(Root),
        Pending(Merge),
    }
    for (op, writes) in [("append", 2), ("merge", 1), ("apply", 1), ("compact", 2)] {
        for nth in 1..=writes {
            for after in [false, true] {
                let fault = Arc::new(Fault {
                    after,
                    ..Default::default()
                });
                let counts = Arc::new(CountingCas::new(fault.clone()));
                let store = SegmentStore::new(counts.clone(), 0);
                let root = store.create(Schema::new(["body"]).unwrap()).unwrap();
                let root = store
                    .append(store.append(root, &add(1)).unwrap(), &add(2))
                    .unwrap();
                let policy = Policy {
                    fanout: 2,
                    ..Policy::default()
                };
                let pending = if op == "apply" {
                    store.merge(root, &policy).unwrap()
                } else {
                    None
                };
                let before = hits(fault.clone(), root);
                let run = || -> Result<_, Error> {
                    Ok(match op {
                        "append" => Outcome::Root(store.append(root, &add(3))?),
                        "compact" => Outcome::Root(store.compact(root, &policy)?.unwrap()),
                        "merge" => Outcome::Pending(store.merge(root, &policy)?.unwrap()),
                        "apply" => {
                            Outcome::Root(store.apply(root, pending.as_ref().unwrap())?.unwrap())
                        }
                        _ => unreachable!(),
                    })
                };
                counts.take();
                fault.nth.store(nth, SeqCst);
                assert!(matches!(run(), Err(Error::Store { .. })));
                assert_eq!(counts.take().put, nth as u64);
                assert_eq!(before, hits(fault.clone(), root));
                let retry = run().unwrap();
                let io = counts.take();
                assert_eq!((io.put, io.put_many), (writes as u64, 0));
                if op == "apply" {
                    assert_eq!((io.get, io.get_many), (1, 0));
                }
                let next = match retry {
                    Outcome::Root(next) => next,
                    Outcome::Pending(m) => store.apply(root, &m).unwrap().unwrap(),
                };
                let answers = hits(fault.clone(), next);
                if op == "append" {
                    assert_eq!(
                        answers.iter().map(|h| h.payload[3]).collect::<Vec<_>>(),
                        [1, 2, 3]
                    );
                } else {
                    assert_eq!(before, answers);
                }
                assert_eq!(before, hits(fault, root));
            }
        }
    }
}
#[test]
fn amortized_single_document_writes() {
    let counts = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
    let store = SegmentStore::new(counts.clone(), 256 << 20);
    let empty = store.create(Schema::new(["body"]).unwrap()).unwrap();
    let mut root = store
        .append(
            empty,
            &Batch {
                add: (0..100_000).map(doc).collect(),
                ..Batch::default()
            },
        )
        .unwrap();
    counts.take();
    for n in 100_000..101_000 {
        root = store.append(root, &add(n)).unwrap();
        root = store
            .compact(root, &Policy::default())
            .unwrap()
            .unwrap_or(root);
    }
    let written = counts.take().bytes_written;
    eprintln!("1,000 appends with compaction: {written} bytes");
    assert!(
        written < 200_000 * 1000,
        "{} bytes per append",
        written / 1000
    );
}
