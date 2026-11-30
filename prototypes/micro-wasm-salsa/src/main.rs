use std::{
    collections::BTreeMap,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::Cas;
use covalence_lib_cli::clap::{self, Parser, Subcommand};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::miette::{self, miette};
use covalence_proto_micro_wasm_salsa::{
    AnalysisInput, AotCache, ArtifactTree, BlockId, Database, ExecOutcome, FuelProfile, MemoIndex,
    PoolConfig, WasmRuntime, analyze_tree, guests::Guest, run_analyzer,
};

const WARM_SAMPLES: usize = 5_000;
const COLD_SAMPLES: usize = 200;
const TREE_SAMPLES: usize = 150;

#[derive(Parser)]
#[command(about = "Run the pooled WebAssembly and Salsa prototype")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Benchmark compilation, execution and memoization.
    Bench,
}

fn main() -> miette::Result<()> {
    match Cli::parse().command {
        Command::Bench => bench(),
    }
}

fn put(cas: &dyn Cas, bytes: impl Into<Bytes>) -> BlockId {
    cas.put(bytes.into())
        .expect("benchmark CAS write")
        .try_into()
        .unwrap()
}

fn measure<T>(name: &str, samples: usize, mut operation: impl FnMut() -> T) {
    for _ in 0..10 {
        black_box(operation());
    }
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        let result = operation();
        times.push(start.elapsed());
        black_box(result);
    }
    report(name, times);
}

fn report(name: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    let percentile = |p: usize| times[(p * times.len()).div_ceil(100) - 1].as_secs_f64() * 1e6;
    let ops = times.len() as f64 / times.iter().sum::<Duration>().as_secs_f64();
    println!(
        "| {name} | {} | {:.3} | {:.3} | {:.3} | {:.0} |",
        times.len(),
        percentile(50),
        percentile(95),
        percentile(99),
        ops
    );
}

fn assert_success(outcome: &ExecOutcome) {
    assert!(
        matches!(outcome, ExecOutcome::Success { .. }),
        "{outcome:?}"
    );
}

fn bench() -> miette::Result<()> {
    let cas = MemoryCas::default().into_dyn();
    let pool = PoolConfig::default();
    let profile = FuelProfile::default();
    let aot = Arc::new(AotCache::default());
    let pooled = Arc::new(
        WasmRuntime::pooled(pool, aot)
            .map_err(|error| miette!("could not build the pooled engine: {error:#}"))?,
    );
    let demand = WasmRuntime::on_demand(pool, Arc::default())
        .map_err(|error| miette!("could not build the on-demand engine: {error:#}"))?;
    let micro = Guest::MicroTag.install(&*cas).unwrap();
    let proof = Guest::SexpProofChecker.install(&*cas).unwrap();
    let input = put(&*cas, "(MP (AX x) (REFL y))");
    let wasm = Guest::MicroTag.wasm().unwrap();

    println!(
        "micro_tag bytes = {}, sexp_proof_checker bytes = {}",
        wasm.len(),
        Guest::SexpProofChecker.wasm().unwrap().len()
    );
    println!();
    println!("| Operation | Samples | p50 µs | p95 µs | p99 µs | ops/s |");
    println!("| --- | ---: | ---: | ---: | ---: | ---: |");

    measure("Cold compile (micro_tag)", COLD_SAMPLES, || {
        wasmtime::Module::new(pooled.engine(), black_box(&wasm)).unwrap()
    });
    pooled.load_module(&*cas, micro, profile).unwrap();
    measure(
        "AOT CAS read + deserialize (micro_tag)",
        COLD_SAMPLES,
        || pooled.load_module(&*cas, micro, profile).unwrap(),
    );

    for (name, engine) in [("On-demand", &demand), ("Pooled warm", &*pooled)] {
        for (guest, module) in [("micro_tag", micro), ("sexp_proof_checker", proof)] {
            assert_success(&engine.execute(cas.clone(), module, input, profile));
            measure(&format!("{name} ({guest})"), WARM_SAMPLES, || {
                let outcome = engine.execute(cas.clone(), module, input, profile);
                assert_success(&outcome);
                outcome
            });
        }
    }

    let memo = Arc::new(MemoIndex::new(cas.clone()).unwrap());
    let db = Database::new(pooled.clone(), cas.clone(), memo.clone());
    let handle = AnalysisInput::new(&db, micro, input, profile);
    assert_success(run_analyzer(&db, handle));
    measure("Salsa in-memory hit", WARM_SAMPLES, || {
        run_analyzer(black_box(&db), black_box(handle))
    });
    assert_eq!(db.wasm_exec_count(), 1);

    let root = memo.root();
    measure("Fresh DB + verified CAS memo hit", WARM_SAMPLES, || {
        let reopened = Arc::new(MemoIndex::open(cas.clone(), root));
        let fresh = Database::new(pooled.clone(), cas.clone(), reopened);
        let handle = AnalysisInput::new(&fresh, micro, input, profile);
        assert_success(run_analyzer(&fresh, handle));
        assert_eq!(fresh.wasm_exec_count(), 0);
    });

    let rows: Vec<_> = (0..64u8)
        .map(|index| {
            let key = Bytes::from(vec![index]);
            let input = put(&*cas, vec![index]);
            (key, input)
        })
        .collect();
    let original = Map::build(
        cas.clone(),
        rows.iter()
            .map(|(key, cid)| (key.clone(), Value::Link(*cid))),
    )
    .unwrap();
    let changed_key = &rows[32].0;
    let replacement = put(&*cas, vec![127]);
    let edited = original
        .insert(changed_key.clone(), Value::Link(replacement))
        .unwrap();

    let mut cold_times = Vec::with_capacity(TREE_SAMPLES);
    let mut edit_times = Vec::with_capacity(TREE_SAMPLES);
    for sample in 0..TREE_SAMPLES + 10 {
        let empty = Arc::new(MemoIndex::new(cas.clone()).unwrap());
        let mut fresh = Database::new(pooled.clone(), cas.clone(), empty);
        let handles: BTreeMap<_, _> = rows
            .iter()
            .map(|(key, cid)| {
                (
                    key.clone(),
                    AnalysisInput::new(&fresh, micro, *cid, profile),
                )
            })
            .collect();
        let changed_handle = handles[changed_key];
        let tree = ArtifactTree::new(&fresh, original.root(), handles);

        let start = Instant::now();
        let summary = analyze_tree(&fresh, tree).as_ref().unwrap();
        let cold = start.elapsed();
        assert_eq!(summary.succeeded, 64);
        assert_eq!(fresh.wasm_exec_count(), 64);

        changed_handle.set_input_cid(&mut fresh, replacement);
        tree.set_root_cid(&mut fresh, edited.root());
        let start = Instant::now();
        let summary = analyze_tree(&fresh, tree).as_ref().unwrap();
        let edit = start.elapsed();
        assert_eq!(summary.succeeded, 64);
        assert_eq!(fresh.wasm_exec_count(), 65);

        if sample >= 10 {
            cold_times.push(cold);
            edit_times.push(edit);
        }
    }
    report("Tree: 64 cold analyses", cold_times);
    report("Tree: 1-file edit", edit_times);
    Ok(())
}
