//! Returned payload bytes are the denominator for search amplification.
use covalence_cas_bench::{
    Case, CountingCas, Suite, config,
    criterion::{Criterion, criterion_group, criterion_main},
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::*;
use covalence_cas_trait::Cas;
use std::sync::Arc;
fn bench(c: &mut Criterion) {
    let cas = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
    let store = SegmentStore::new(cas.clone(), 0);
    let empty = store.create(Schema::new(["body"]).unwrap()).unwrap();
    let add = (0..100_000u32)
        .map(|n| {
            let mut d = Document::new(DocId::new(n.to_be_bytes().to_vec()).unwrap());
            d.text.insert("body".into(), words(["common", "word"]));
            d.payload = "common word".into();
            d
        })
        .collect();
    let root = store
        .append(
            empty,
            &Batch {
                add,
                ..Batch::default()
            },
        )
        .unwrap();
    let mut suite = Suite::new(c, "search");
    let case = |operation| Case {
        operation,
        shape: "100k",
        ops: 1,
        payload_bytes: 110,
    };
    let query = Query::Word {
        field: "body".into(),
        word: "common".into(),
    };
    let run = |s: &Snapshot| s.search(&query, &[Sort::Score], 10, None).unwrap();
    suite.cold(
        case("common_cold"),
        || (cas.clone(), ()),
        |_| run(&store.open(root).unwrap()),
    );
    suite.warm(
        case("common_warm"),
        || (cas.clone(), store.open(root).unwrap()),
        run,
    );
}
criterion_group! {name=benches;config=config();targets=bench}
criterion_main!(benches);
