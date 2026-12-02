use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Op, Put, ready};
use covalence_lib_cid::{Cid, Codec, Fact, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_wasm_analyzer::{guests::Guest, *};

fn runtime(aot: Arc<AotCache>) -> Arc<WasmRuntime> {
    Arc::new(
        WasmRuntime::pooled(
            PoolConfig {
                capacity: 1,
                ..PoolConfig::default()
            },
            aot,
        )
        .unwrap(),
    )
}

fn put(cas: &dyn Cas, bytes: impl Into<Bytes>) -> BlockId {
    cas.put(bytes.into()).unwrap().try_into().unwrap()
}

fn output(outcome: &ExecOutcome) -> &Bytes {
    let ExecOutcome::Success { output_bytes, .. } = outcome else {
        panic!("expected success, got {outcome:?}");
    };
    output_bytes
}

#[derive(Default)]
struct ObservedCas {
    inner: MemoryCas,
    corrupt: RwLock<HashSet<Cid>>,
    last_read: RwLock<Option<Cid>>,
    reads: AtomicUsize,
}

impl Get for ObservedCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        *self.last_read.write().unwrap() = Some(*key);
        if self
            .corrupt
            .read()
            .unwrap()
            .contains(&Cid::new(covalence_lib_cid::Format::BLAKE3, key.digest()).unwrap())
        {
            return Ok(Some("substituted bytes".into()));
        }
        self.inner.get_unchecked(key)
    }
}

impl AsyncGet for ObservedCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for ObservedCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for ObservedCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for ObservedCas {}

#[test]
fn guests_are_deterministic_including_nan() {
    let cas = MemoryCas::default().into_dyn();
    let runtime = runtime(Arc::default());
    let proof = put(&*cas, "(MP (AX x) (REFL y))");
    let cases = [
        (Guest::MicroTag, b"(".as_slice()),
        (Guest::SexpProofChecker, &[3, 5, 0, 0, 0, 2, 0, 0, 0]),
        (Guest::NanCanonical, &[0, 0, 0xc0, 0x7f]),
    ];
    for (guest, expected) in cases {
        let module = guest.install(&*cas).unwrap();
        let first = runtime.execute(cas.clone(), module, proof, FuelProfile::default());
        let second = runtime.execute(cas.clone(), module, proof, FuelProfile::default());
        assert_eq!(&**output(&first), expected);
        assert_eq!(first, second);
        let (ExecOutcome::Success { witness: a, .. }, ExecOutcome::Success { witness: b, .. }) =
            (first, second)
        else {
            unreachable!();
        };
        assert_eq!(a.encode().unwrap(), b.encode().unwrap());
        assert_eq!(
            a.output_cid,
            BlockId::of(Codec::Raw, HashFn::Blake3, expected)
        );
    }
}

#[test]
fn cold_execution_succeeds_with_read_only_cas() {
    struct ReadOnlyCas(MemoryCas);

    impl Get for ReadOnlyCas {
        fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
            self.0.get_unchecked(key)
        }
    }

    impl AsyncGet for ReadOnlyCas {
        fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
            ready(self.get_unchecked(key))
        }
    }

    impl Put for ReadOnlyCas {
        fn put(&self, _: Bytes) -> Result<Cid, Error> {
            Err(Op::Put.unsupported())
        }

        fn put_fact(&self, _: Fact) -> Result<Cid, Error> {
            Err(Op::Put.unsupported())
        }
    }

    impl AsyncPut for ReadOnlyCas {
        fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
            ready(self.put(bytes))
        }
    }

    impl Cas for ReadOnlyCas {}

    let writable = MemoryCas::default();
    let module = Guest::MicroTag.install(&writable).unwrap();
    let input = put(&writable, "(AX x)");
    let result = runtime(Arc::default()).execute(
        ReadOnlyCas(writable).into_dyn(),
        module,
        input,
        FuelProfile::default(),
    );
    assert_eq!(&**output(&result), b"(");
}

#[test]
fn proof_checker_accepts_exact_rule_headers_and_balanced_outer_list() {
    let cas = MemoryCas::default().into_dyn();
    let runtime = runtime(Arc::default());
    let module = Guest::SexpProofChecker.install(&*cas).unwrap();
    for (proof, rule) in [
        ("(AX a)", 1),
        ("(REFL x)", 2),
        ("(MP a b)", 3),
        ("(AXIAL a)", 0),
        ("(AX (a)", 0),
        ("(MP x))", 0),
        ("(AX) (MP b)", 0),
        ("(Z a)", 0),
    ] {
        let input = put(&*cas, proof);
        let result = runtime.execute(cas.clone(), module, input, FuelProfile::default());
        assert_eq!(output(&result)[0], rule, "{proof}");
    }
}

#[test]
fn pool_survives_fuel_memory_and_integer_traps() {
    let cas = MemoryCas::default().into_dyn();
    let runtime = runtime(Arc::default());
    let profile = FuelProfile::default();
    let input = put(&*cas, "x");
    let empty = put(&*cas, "");
    let normal = Guest::MicroTag.install(&*cas).unwrap();
    let loop_module = Guest::InfiniteLoop.install(&*cas).unwrap();
    let oom = Guest::OomGrow.install(&*cas).unwrap();
    let trap = Guest::TrapDivZero.install(&*cas).unwrap();

    for _ in 0..55 {
        assert_eq!(
            runtime.execute(cas.clone(), loop_module, input, profile),
            ExecOutcome::OutOfFuel {
                fuel_limit: profile.fuel_limit
            }
        );
        assert_eq!(
            runtime.execute(cas.clone(), oom, input, profile),
            ExecOutcome::MemoryLimitExceeded {
                max_memory_bytes: profile.max_memory_bytes
            }
        );
        assert!(matches!(runtime.execute(cas.clone(), trap, input, profile),
            ExecOutcome::Trapped { message } if message.contains("divide by zero")));
        assert_eq!(
            &**output(&runtime.execute(cas.clone(), normal, input, profile)),
            b"x"
        );
        assert_eq!(
            &**output(&runtime.execute(cas.clone(), normal, empty, profile)),
            &[0]
        );
    }
}

#[test]
fn initialization_table_output_and_import_limits_apply() {
    let cas = MemoryCas::default().into_dyn();
    let runtime = runtime(Arc::default());
    let profile = FuelProfile::default();
    let input = put(&*cas, "x");
    let wasm = |wat| put(&*cas, wat::parse_str(wat).unwrap());
    let oversized_memory = wasm("(module (memory 2) (func (export \"run\")))");
    assert_eq!(
        runtime.execute(cas.clone(), oversized_memory, input, profile),
        ExecOutcome::MemoryLimitExceeded {
            max_memory_bytes: profile.max_memory_bytes
        }
    );

    let oversized_table = wasm("(module (table 129 funcref) (func (export \"run\")))");
    assert!(
        matches!(runtime.execute(cas.clone(), oversized_table, input, profile),
        ExecOutcome::Trapped { message } if message.contains("table"))
    );

    let wasi = wasm(
        "(module (import \"wasi_snapshot_preview1\" \"random_get\" (func))
        (func (export \"run\")))",
    );
    assert!(matches!(runtime.execute(cas.clone(), wasi, input, profile),
        ExecOutcome::Trapped { message } if message.contains("random_get")));

    let emit = Guest::MicroTag.install(&*cas).unwrap();
    assert!(
        matches!(runtime.execute(cas, emit, input, FuelProfile { max_output_bytes: 0, ..profile }),
        ExecOutcome::Trapped { message } if message.contains("output exceeds byte limit"))
    );
}

#[test]
fn binary_and_text_secondary_cids_are_checked_and_witnessed() {
    let cas = Arc::new(ObservedCas::default());
    let runtime = runtime(Arc::default());
    let module = Guest::MultiBlobHasher.install(&*cas).unwrap();
    let blob = put(&*cas, "abc");
    let profile = FuelProfile::default();
    for bytes in [blob.to_bytes().to_vec(), blob.to_string().into_bytes()] {
        let input = put(&*cas, bytes);
        let result = runtime.execute(cas.clone(), module, input, profile);
        assert_eq!(&**output(&result), &0x1a47e90bu32.to_le_bytes());
        let ExecOutcome::Success { witness, .. } = result else {
            unreachable!()
        };
        assert_eq!(witness.read_blobs, [blob]);
    }
    let missing = BlockId::of(Codec::Raw, HashFn::Blake3, b"absent");
    let input = put(&*cas, missing.to_string());
    assert_eq!(
        runtime.execute(cas.clone(), module, input, profile),
        ExecOutcome::MissingBlob { cid: missing }
    );
    let input = put(&*cas, blob.to_string());
    *cas.corrupt.write().unwrap() =
        [Cid::new(covalence_lib_cid::Format::BLAKE3, blob.digest()).unwrap()].into();
    assert_eq!(
        runtime.execute(cas.clone(), module, input, profile),
        ExecOutcome::CorruptBlob { cid: blob }
    );
    cas.corrupt.write().unwrap().clear();
    assert_eq!(
        &**output(&runtime.execute(cas, module, input, profile)),
        &0x1a47e90bu32.to_le_bytes()
    );
}

#[test]
fn salsa_repeats_without_cas_reads_and_reopens_a_verified_cas_memo() {
    let cas = Arc::new(ObservedCas::default());
    let module = Guest::MicroTag.install(&*cas).unwrap();
    let input = put(&*cas, "hello");
    let profile = FuelProfile::default();
    let memo = Arc::new(MemoIndex::new(cas.clone()).unwrap());
    let db = Database::new(runtime(Arc::default()), cas.clone(), memo.clone());
    let handle = AnalysisInput::new(&db, module, input, profile);
    let first = run_analyzer(&db, handle).clone();
    assert_eq!(&**output(&first), b"h");
    let reads = cas.reads.load(Ordering::Relaxed);
    assert_eq!(run_analyzer(&db, handle), &first);
    assert_eq!(db.wasm_exec_count(), 1);
    assert_eq!(cas.reads.load(Ordering::Relaxed), reads);

    let root = memo.root();
    let fresh = || {
        Database::new(
            runtime(Arc::default()),
            cas.clone(),
            Arc::new(MemoIndex::open(cas.clone(), root)),
        )
    };
    let db = fresh();
    assert_eq!(
        run_analyzer(&db, AnalysisInput::new(&db, module, input, profile)),
        &first
    );
    assert_eq!(db.wasm_exec_count(), 0);

    let ExecOutcome::Success { output_cid, .. } = first else {
        unreachable!()
    };
    *cas.corrupt.write().unwrap() =
        [Cid::new(covalence_lib_cid::Format::BLAKE3, output_cid.digest()).unwrap()].into();
    let db = fresh();
    assert_eq!(
        run_analyzer(&db, AnalysisInput::new(&db, module, input, profile)),
        &ExecOutcome::CorruptBlob { cid: output_cid }
    );
    assert_eq!(db.wasm_exec_count(), 0);
}

#[test]
fn durable_memo_checks_the_witness_and_every_secondary_read() {
    let cas = Arc::new(ObservedCas::default());
    let module = Guest::MultiBlobHasher.install(&*cas).unwrap();
    let secondary = put(&*cas, "abc");
    let input = put(&*cas, secondary.to_string());
    let profile = FuelProfile::default();
    let memo = Arc::new(MemoIndex::new(cas.clone()).unwrap());
    let engine = runtime(Arc::default());
    let db = Database::new(engine.clone(), cas.clone(), memo.clone());
    let ExecOutcome::Success { witness, .. } =
        run_analyzer(&db, AnalysisInput::new(&db, module, input, profile))
    else {
        panic!("expected initial success")
    };
    let witness_cid = BlockId::of(Codec::Drisl, HashFn::Blake3, &witness.encode().unwrap());
    let index = Map::open(cas.clone(), memo.root());
    let (_, Value::Link(record_cid)) = index.range(..).unwrap().next().unwrap().unwrap() else {
        panic!("expected indexed memo record")
    };
    let record = cas.get_fact(&record_cid.into()).unwrap().unwrap();
    let Value::Map(fields) = Value::decode(record.bytes()).unwrap() else {
        panic!("expected a typed memo record")
    };
    let Value::Link(key_cid) = fields["key"] else {
        panic!("expected a linked memo key")
    };
    for cid in [secondary, witness_cid, key_cid, record_cid, memo.root()] {
        *cas.corrupt.write().unwrap() =
            [Cid::new(covalence_lib_cid::Format::BLAKE3, cid.digest()).unwrap()].into();
        let db = Database::new(engine.clone(), cas.clone(), memo.clone());
        assert_eq!(
            run_analyzer(&db, AnalysisInput::new(&db, module, input, profile)),
            &ExecOutcome::CorruptBlob { cid }
        );
        assert_eq!(db.wasm_exec_count(), 0);
    }
}

#[test]
fn editing_one_of_sixty_four_inputs_reexecutes_one_analyzer() {
    let cas = Arc::new(ObservedCas::default());
    let module = Guest::MicroTag.install(&*cas).unwrap();
    let profile = FuelProfile::default();
    let memo = Arc::new(MemoIndex::new(cas.clone()).unwrap());
    let mut db = Database::new(runtime(Arc::default()), cas.clone(), memo);
    let mut handles = BTreeMap::new();
    let mut rows = Vec::new();
    for index in 0..64u8 {
        let key: Bytes = vec![index].into();
        let input = put(&*cas, vec![index]);
        handles.insert(key.clone(), AnalysisInput::new(&db, module, input, profile));
        rows.push((key, Value::Link(input)));
    }
    let edited = handles[&[32][..]];
    let map = Map::build(cas.clone(), rows).unwrap();
    let tree = ArtifactTree::new(&db, map.root(), handles);
    let first = analyze_tree(&db, tree).as_ref().unwrap().clone();
    assert_eq!((first.succeeded, first.failed), (64, 0));
    assert_eq!(db.wasm_exec_count(), 64);

    // Any of the 63 unchanged handles falling through to the CAS memo
    // would fail a checked output read.
    *cas.corrupt.write().unwrap() = (0..64u8)
        .filter(|&index| index != 32)
        .map(|index| BlockId::of(Codec::Raw, HashFn::Blake3, &[index]).into())
        .collect();
    let replacement = put(&*cas, vec![127]);
    let next = map
        .insert(vec![32].into(), Value::Link(replacement))
        .unwrap();
    edited.set_input_cid(&mut db, replacement);
    tree.set_root_cid(&mut db, next.root());
    let second = analyze_tree(&db, tree).as_ref().unwrap();
    assert_eq!((second.succeeded, second.failed), (64, 0));
    assert_ne!(first.cid, second.cid);
    assert!(cas.get_fact(&second.cid.into()).unwrap().is_some());
    assert_eq!(db.wasm_exec_count(), 65);
}

#[test]
fn aot_cas_reload_uses_native_artifact_and_preserves_output() {
    let cas = Arc::new(ObservedCas::default());
    let aot = Arc::new(AotCache::default());
    let first = runtime(aot.clone());
    let input = put(&*cas, "tag");
    let module = Guest::MicroTag.install(&*cas).unwrap();
    let profile = FuelProfile::default();
    let expected = first.execute(cas.clone(), module, input, profile);
    assert_eq!(&**output(&expected), b"t");
    let blocks = cas.inner.len();

    // Force the new engine to use the saved artifact or fail while trying
    // to compile from the now-corrupt source.
    *cas.corrupt.write().unwrap() =
        [Cid::new(covalence_lib_cid::Format::BLAKE3, module.digest()).unwrap()].into();
    let second = runtime(aot.clone());
    let reads = cas.reads.load(Ordering::Relaxed);
    assert_eq!(
        second.execute(cas.clone(), module, input, profile),
        expected
    );
    assert_eq!(cas.reads.load(Ordering::Relaxed) - reads, 2);
    assert_eq!(cas.inner.len(), blocks);

    let native_cid: BlockId = cas.last_read.read().unwrap().unwrap().try_into().unwrap();
    assert_ne!(native_cid, module);
    *cas.corrupt.write().unwrap() = [native_cid.into()].into();
    let third = runtime(aot);
    assert_eq!(
        third.execute(cas, module, input, profile),
        ExecOutcome::CorruptBlob { cid: native_cid }
    );
}

#[test]
fn aot_cache_rebuilds_when_attached_to_another_store() {
    let first_cas = MemoryCas::default().into_dyn();
    let second_cas = MemoryCas::default().into_dyn();
    let module = Guest::MicroTag.install(&*first_cas).unwrap();
    assert_eq!(module, Guest::MicroTag.install(&*second_cas).unwrap());
    let profile = FuelProfile::default();
    let aot = Arc::new(AotCache::default());
    runtime(aot.clone())
        .load_module(&*first_cas, module, profile)
        .unwrap();

    let input = put(&*second_cas, "store");
    let result = runtime(aot).execute(second_cas, module, input, profile);
    assert_eq!(output(&result).as_ref(), b"s");
}

#[test]
fn refreshing_cas_retries_a_missing_input() {
    let cas = MemoryCas::default().into_dyn();
    let module = Guest::MicroTag.install(&*cas).unwrap();
    let input = BlockId::of(Codec::Raw, HashFn::Blake3, b"available");
    let memo = Arc::new(MemoIndex::new(cas.clone()).unwrap());
    let mut db = Database::new(runtime(Arc::default()), cas.clone(), memo);
    let query = AnalysisInput::new(&db, module, input, FuelProfile::default());
    assert_eq!(
        run_analyzer(&db, query),
        &ExecOutcome::MissingBlob { cid: input }
    );
    assert_eq!(put(&*cas, "available"), input);
    let unrelated = AnalysisInput::new(&db, module, input, FuelProfile::default());
    unrelated.set_input_cid(&mut db, module);
    assert_eq!(
        run_analyzer(&db, query),
        &ExecOutcome::MissingBlob { cid: input }
    );
    assert_eq!(db.wasm_exec_count(), 1);

    db.refresh_cas();
    assert_eq!(output(run_analyzer(&db, query)).as_ref(), b"a");
    assert_eq!(db.wasm_exec_count(), 2);
    db.refresh_cas();
    assert_eq!(output(run_analyzer(&db, query)).as_ref(), b"a");
    assert_eq!(db.wasm_exec_count(), 2);
}

#[test]
fn preparation_caches_each_fuel_profile_separately() {
    let cas = Arc::new(ObservedCas::default());
    let aot = Arc::new(AotCache::default());
    let first = runtime(aot.clone());
    let module = Guest::MicroTag.install(&*cas).unwrap();
    let input = put(&*cas, "tag");
    let generous = FuelProfile::default();
    let tight = FuelProfile {
        fuel_limit: 1,
        ..generous
    };

    assert_eq!(
        output(&first.execute(cas.clone(), module, input, generous)).as_ref(),
        b"t"
    );
    assert_eq!(
        first.execute(cas.clone(), module, input, tight),
        ExecOutcome::OutOfFuel { fuel_limit: 1 },
    );

    // Each fresh runtime must load its profile's AOT entry. Compiling from
    // the source now fails, and neither runtime has a pre-linked template.
    cas.corrupt.write().unwrap().insert(module.into());
    assert_eq!(
        output(&runtime(aot.clone()).execute(cas.clone(), module, input, generous)).as_ref(),
        b"t"
    );
    assert_eq!(
        runtime(aot).execute(cas, module, input, tight),
        ExecOutcome::OutOfFuel { fuel_limit: 1 },
    );
}
