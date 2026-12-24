//! Range reads through a verified client over an in-memory store.
use std::sync::Arc;

use covalence_cas_bench::{
    CountingCas, Shape, Suite, config,
    criterion::{Criterion, criterion_group, criterion_main},
};
use covalence_cas_client::{FactCache, VerifiedCas};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Get, Put};
use covalence_lib_cache::MemoryLruCache;
use covalence_lib_cid::Cid;
use covalence_lib_data::Bytes;

fn reads(criterion: &mut Criterion) {
    let mut suite = Suite::new(criterion, "rust_client");
    for shape in Shape::ALL {
        let data = Bytes::from(shape.payload());
        let windows = shape.windows();
        let setup = || {
            let store = Arc::new(CountingCas::new(MemoryCas::default().into_dyn()));
            let key = store.put(data.clone()).unwrap();
            let client = VerifiedCas::new(store.clone() as Arc<dyn Cas>)
                .with_cache(FactCache(MemoryLruCache::new(data.len(), None)));
            (store, (client, key))
        };
        let read = |(client, key): &(VerifiedCas<_, _>, Cid)| {
            for window in &windows {
                let bytes = client
                    .get_range(key, window.start as u64, window.len() as u64)
                    .unwrap()
                    .unwrap();
                assert_eq!(bytes.len(), window.len());
                std::hint::black_box(bytes);
            }
        };
        suite.cold(shape.read("read_cold"), setup, read);
        suite.warm(shape.read("read_warm"), setup, read);
    }
}

criterion_group! {
    name = benches;
    config = config();
    targets = reads
}
criterion_main!(benches);
