//! Reproduce the 100k-document study on a memory store. Times include CAS I/O.
use covalence_cas_bench::CountingCas;
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::*;
use covalence_cas_trait::Cas;
use std::{sync::Arc, time::Instant};

fn text(id: u64) -> String {
    let mut seed = id;
    let mut text = String::from("common");
    for _ in 1..50 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        text.push_str(&format!(" token{:04}", (seed >> 32) % 10000));
    }
    text
}

fn document(id: u64, body: &str, team: &str) -> Document {
    let mut doc = Document::new(DocId::new(id.to_be_bytes().to_vec()).unwrap());
    doc.text
        .insert("body".into(), words(body.split_whitespace()));
    doc.terms.insert((
        "subject".into(),
        if id < 10000 { "moving" } else { "fixed" }.into(),
    ));
    doc.terms.insert(("team".into(), team.into()));
    doc.payload = body.to_owned().into();
    doc
}
fn main() {
    let cas = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
    let store = SegmentStore::new(cas.clone(), 256 << 20);
    let mut root = store.create(Schema::new(["body"]).unwrap()).unwrap();
    let report = |s: &str, start: Instant| {
        println!("{s} {} ns {:?}", start.elapsed().as_nanos(), cas.take())
    };
    for i in 0..8 {
        let add = (12500 * i..12500 * (i + 1))
            .map(|id| document(id, &text(id), "old"))
            .collect();
        root = store
            .append(
                root,
                &Batch {
                    add,
                    ..Batch::default()
                },
            )
            .unwrap();
    }
    cas.take();
    let t = Instant::now();
    let merged = store.compact(root, &Policy::default()).unwrap().unwrap();
    report("merge_snapshot", t);
    let q = Query::Word {
        field: "body".into(),
        word: "common".into(),
    };
    let search = |s: &Snapshot| s.search(&q, &[Sort::Score], 10, None).unwrap();
    for (r, cold, warm) in [(root, "cold8", "warm8"), (merged, "cold", "warm")] {
        for _ in 0..11 {
            let t = Instant::now();
            let hits = search(&SegmentStore::new(cas.clone(), 0).open(r).unwrap());
            report(cold, t);
            assert_eq!(hits.len(), 10);
        }
        let snapshot = store.open(r).unwrap();
        search(&snapshot);
        cas.take();
        for _ in 0..11 {
            let t = Instant::now();
            let hits = search(&snapshot);
            report(warm, t);
            assert_eq!(hits.len(), 10);
        }
    }
    let snapshot = store.open(merged).unwrap();
    cas.take();
    let subject = Query::Term {
        name: "subject".into(),
        value: "moving".into(),
    };
    let t = Instant::now();
    let hits = snapshot.search(&subject, &[], usize::MAX, None).unwrap();
    assert_eq!(hits.len(), 10000);
    let add = hits
        .iter()
        .map(|h| {
            document(
                u64::from_be_bytes(h.position.id.as_bytes().try_into().unwrap()),
                std::str::from_utf8(&h.payload).unwrap(),
                "new",
            )
        })
        .collect();
    root = store
        .append(
            merged,
            &Batch {
                add,
                delete: vec![subject],
            },
        )
        .unwrap();
    report("move", t);
    let moved = Query::Term {
        name: "team".into(),
        value: "new".into(),
    };
    assert_eq!(
        store
            .open(root)
            .unwrap()
            .search(&moved, &[], usize::MAX, None)
            .unwrap()
            .len(),
        10000
    );
    cas.take();
    let body = text(100000);
    for id in 100000..100011 {
        let t = Instant::now();
        root = store
            .append(
                root,
                &Batch {
                    add: vec![document(id, &body, "old")],
                    ..Batch::default()
                },
            )
            .unwrap();
        report("append", t);
    }
}
