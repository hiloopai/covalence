#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use std::{
    fs, io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Fact};
use covalence_lib_telemetry::tracing;
use covalence_lib_wasm::{Artifact, Budget, CompiledModule, Error, Limits, Profile, WasmRuntime};
use serde_json::Value;
use tracing_subscriber::fmt::format::FmtSpan;

const CACHE: usize = 8 << 20;

fn source(name: &Value) -> Fact<Cid<Bdasl>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors")
        .join(name.as_str().unwrap());
    Fact::<Blake3>::of(fs::read(path).unwrap().into()).widen()
}

fn hex(field: &Value) -> Vec<u8> {
    let text = field.as_str().unwrap_or_default();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

type RuntimeFactory = fn(Profile, usize) -> Result<WasmRuntime, Error>;

fn compile(v: &Value, create: RuntimeFactory) -> Result<CompiledModule, Error> {
    let mut limits = Limits::default();
    macro_rules! ceiling {
        ($field:ident) => {
            if let Some(n) = v[stringify!($field)].as_u64() {
                limits.$field = n.try_into().unwrap();
            }
        };
    }
    ceiling!(module_bytes);
    ceiling!(memory_bytes);
    ceiling!(table_elements);
    ceiling!(input_bytes);
    ceiling!(output_bytes);
    let profile = Profile { limits };
    let runtime = create(profile, CACHE).unwrap();
    let wasm = source(&v["module"]);
    match v["action"].as_str() {
        None => runtime.compile(&wasm),
        Some("hit") => {
            runtime.compile(&wasm)?;
            let module = runtime.compile_bytes(wasm.bytes().clone())?;
            assert_eq!(runtime.cache_stats().hits, 1);
            Ok(module)
        }
        Some("evict") => {
            let other = source(&v["other"]);
            runtime.compile(&wasm)?;
            let first = runtime.cache_stats().weight;
            runtime.compile(&other)?;
            let second = runtime.cache_stats().weight - first;
            let small = create(profile, first.max(second))?;
            let live = small.compile(&wasm)?;
            small.compile(&other)?;
            assert_eq!(small.cache_stats().evictions, 1);
            small.compile(&wasm)?;
            assert_eq!(small.cache_stats().misses, 3);
            Ok(live)
        }
        Some("mismatch") => {
            runtime.compile(&wasm)?;
            let other = source(&v["other"]);
            let result = runtime.compile_verified(*wasm.claim(), other.bytes().clone());
            assert_eq!(runtime.cache_stats().hits, 0);
            result
        }
        Some("incompatible") => {
            let artifact = runtime.precompile(&wasm)?;
            limits.output_bytes -= 1;
            let different = create(Profile { limits }, CACHE)?;
            different.compile(&wasm)?;
            different.load(&wasm, &artifact)
        }
        Some("artifact") => {
            let bytes = runtime.precompile(&wasm)?.into_bytes();
            assert!(matches!(
                runtime.compile_bytes(bytes.clone().into()),
                Err(Error::InvalidModule)
            ));
            // SAFETY: These exact bytes came from precompile above.
            #[allow(unsafe_code)]
            let artifact = unsafe { Artifact::from_trusted_compiler(bytes) };
            create(profile, CACHE)?.load(&wasm, &artifact)
        }
        action => panic!("unknown action {action:?}"),
    }
}

fn invoke(module: &CompiledModule, v: &Value) -> Result<Vec<u8>, Error> {
    let input = hex(&v["input"]);
    let mut budget = Budget {
        fuel: v["fuel"].as_u64().unwrap_or(10_000_000_000),
        cpu_time: v["cpu_ms"].as_u64().map(Duration::from_millis),
        deadline: v["deadline_ms"]
            .as_u64()
            .map(|ms| Instant::now() + Duration::from_millis(ms)),
        cancellation: None,
    };
    if let Some(ms) = v["cancel_ms"].as_u64() {
        let stop = Arc::new(AtomicBool::new(ms == 0));
        budget.cancellation = Some(stop.clone());
        if ms != 0 {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(ms));
                stop.store(true, Ordering::Release);
            });
        }
    }
    let run = || module.run(&input, &budget);
    if let Some(n) = v["parallel"].as_u64() {
        thread::scope(|scope| {
            let calls: Vec<_> = (0..n).map(|_| scope.spawn(run)).collect();
            for call in calls {
                assert_eq!(call.join().unwrap().unwrap(), hex(&v["output"]));
            }
        });
    }
    for _ in 1..v["repeat"].as_u64().unwrap_or(1) {
        assert_eq!(run()?, hex(&v["output"]));
    }
    run()
}

fn check(v: &Value, create: RuntimeFactory) {
    let module = compile(v, create);
    let result = module.as_ref().map_err(|e| *e).and_then(|m| invoke(m, v));
    if let Some(kind) = v["error"].as_str() {
        assert_eq!(
            result.as_ref().err().map(|e| e.kind()),
            Some(kind),
            "{v}: {result:?}"
        );
    } else {
        assert!(v["output"].is_string());
        assert_eq!(result, Ok(hex(&v["output"])), "{v}");
    }
    if let Some(next) = v.get("then") {
        assert_eq!(invoke(&module.unwrap(), next), Ok(hex(&next["output"])));
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_spans(call: impl FnOnce()) -> String {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_span_events(FmtSpan::CLOSE)
        .with_ansi(false)
        .without_time()
        .finish();
    tracing::subscriber::with_default(subscriber, call);
    String::from_utf8(log.0.lock().unwrap().clone()).unwrap()
}

fn traced(v: &Value, outcome: &str, create: RuntimeFactory) {
    let text = capture_spans(|| check(v, create));
    let wasm = source(&v["module"]);
    assert!(
        !text.contains("secret") && !text.contains(&wasm.claim().to_string()),
        "{text}"
    );
    let spans: Vec<_> = text
        .lines()
        .filter(|line| line.contains("covalence: close"))
        .collect();
    assert_eq!(spans.len(), 2, "{text}");
    assert!(
        spans
            .iter()
            .all(|s| s.contains("covalence.provider=\"wasmtime\""))
    );
    assert!(
        spans[0].contains("wasm.compile")
            && spans[0].contains("covalence.hit=false")
            && spans[0].contains(&format!("covalence.bytes={}", wasm.bytes().len()))
            && spans[0].contains("covalence.outcome=\"ok\"")
    );
    assert!(
        spans[1].contains("wasm.run")
            && spans[1].contains("covalence.wasm.fuel=")
            && spans[1].contains(&format!("covalence.outcome=\"{outcome}\""))
    );
    if outcome == "error" {
        assert!(spans[1].contains("error.type=\"Trap\""));
    }
}

#[test]
fn cached_lookup_traces_only_hits_after_compile_or_load() {
    let wasm = source(&"diagnostic.wasm".into());
    let cid = *wasm.claim();
    let compiler = WasmRuntime::new(Profile::default(), 0).unwrap();
    let artifact = compiler.precompile(&wasm).unwrap();
    for image in [None, Some(&artifact)] {
        let runtime = WasmRuntime::new(Profile::default(), CACHE).unwrap();
        let text = capture_spans(|| {
            let cold = runtime.cache_stats();
            assert!(runtime.get_cached(cid).is_none());
            assert_eq!(runtime.cache_stats(), cold);
            match image {
                None => runtime.compile(&wasm).unwrap(),
                Some(artifact) => runtime.load(&wasm, artifact).unwrap(),
            };
            assert!(runtime.get_cached(cid).is_some());
        });
        let stats = runtime.cache_stats();
        assert_eq!((stats.hits, stats.misses), (1, 1));
        assert!(
            !text.contains("secret") && !text.contains(&cid.to_string()),
            "{text}"
        );
        let spans: Vec<_> = text
            .lines()
            .filter(|s| s.contains("covalence: close"))
            .collect();
        assert_eq!(spans.len(), 2, "{text}");
        for (span, hit) in spans.iter().zip([false, true]) {
            assert!(
                span.contains("wasm.compile")
                    && span.contains("covalence.provider=\"wasmtime\"")
                    && span.contains(&format!("covalence.hit={hit}"))
                    && span.contains(&format!("covalence.bytes={}", wasm.bytes().len()))
                    && span.contains("covalence.outcome=\"ok\""),
                "{text}"
            );
        }
    }
}

#[test]
fn cached_lookup_refreshes_recency_before_eviction() {
    let profile = Profile::default();
    let echo = source(&"echo.wasm".into());
    let old = source(&"initialize.wasm".into());
    let new = source(&"diagnostic.wasm".into());
    // Fit echo and either other image, regardless of the platform's image sizes.
    let measure = WasmRuntime::new(profile, CACHE).unwrap();
    measure.compile(&echo).unwrap();
    let first = measure.cache_stats().weight;
    measure.compile(&old).unwrap();
    let pair = measure.cache_stats().weight;
    measure.compile(&new).unwrap();
    let third = measure.cache_stats().weight - pair;
    let runtime = WasmRuntime::new(profile, pair.max(first + third)).unwrap();
    runtime.compile(&echo).unwrap();
    runtime.compile(&old).unwrap();
    assert!(runtime.get_cached(*echo.claim()).is_some());
    runtime.compile(&new).unwrap();
    assert!(runtime.get_cached(*old.claim()).is_none());
    let cached = runtime.get_cached(*echo.claim()).unwrap();
    assert_eq!(cached.run(b"warm", &Budget::default()).unwrap(), b"warm");
    let stats = runtime.cache_stats();
    assert_eq!((stats.hits, stats.misses, stats.evictions), (2, 3, 1));
}

#[test]
fn cached_lookup_is_local_to_the_runtime_and_profile() {
    let wasm = source(&"echo.wasm".into());
    let cid = *wasm.claim();
    let runtime = WasmRuntime::new(Profile::default(), CACHE).unwrap();
    runtime.compile(&wasm).unwrap();
    assert!(runtime.get_cached(cid.with_codec(Codec::Drisl)).is_none());
    let mut restricted = Profile::default();
    restricted.limits.output_bytes = 0;
    for profile in [Profile::default(), restricted] {
        let other = WasmRuntime::new(profile, CACHE).unwrap();
        assert!(other.get_cached(cid).is_none());
        assert_eq!(other.cache_stats().misses, 0);
    }
    assert!(runtime.get_cached(cid).is_some());
}

#[test]
fn core_v1() {
    run_vectors(WasmRuntime::new);
}

#[test]
fn core_v1_pooled() {
    run_vectors(|profile, cache| WasmRuntime::new_pooled(profile, cache, 8));
}

fn run_vectors(create: RuntimeFactory) {
    for line in include_str!("vectors/core-v1.jsonl").lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        eprintln!("{}", v["name"]);
        if let Some(outcome) = v["trace"].as_str() {
            traced(&v, outcome, create);
        } else {
            check(&v, create);
        }
    }
}

#[test]
fn reject_wrong_codec_and_artifact_source() {
    let runtime = WasmRuntime::new(Profile::default(), CACHE).unwrap();
    let wasm = source(&"echo.wasm".into());
    let wrong = Fact::new(wasm.claim().with_codec(Codec::Drisl), wasm.bytes().clone()).unwrap();
    assert!(matches!(runtime.compile(&wrong), Err(Error::InvalidModule)));
    let artifact = runtime.precompile(&wasm).unwrap();
    let other = source(&"initialize.wasm".into());
    assert!(matches!(
        runtime.load(&other, &artifact),
        Err(Error::Unsupported)
    ));
}

#[test]
fn compiler_subprocess() {
    let wasm = source(&"echo.wasm".into());
    let mut profile = Profile::default();
    profile.limits.table_elements = 10_000;
    if std::env::var_os("COVALENCE_TEST_COMPILER_CHILD").is_some() {
        let runtime = WasmRuntime::new(profile, 0).unwrap();
        let bytes = runtime.precompile(&wasm).unwrap().into_bytes();
        let mut file = fs::File::create_new("result.cwasm").unwrap();
        io::Write::write_all(&mut file, &bytes).unwrap();
        return;
    }

    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "compiler_subprocess"])
        .current_dir(dir.path())
        .env("COVALENCE_TEST_COMPILER_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = fs::read(dir.path().join("result.cwasm")).unwrap();
    // SAFETY: The same executable wrote the complete precompile output in
    // this private temporary directory. No guest code ran in the worker.
    #[allow(unsafe_code)]
    let artifact = unsafe { Artifact::from_trusted_compiler(bytes) };
    for runtime in [
        WasmRuntime::new(profile, CACHE).unwrap(),
        WasmRuntime::new_pooled(profile, CACHE, 1).unwrap(),
    ] {
        let module = runtime.load(&wasm, &artifact).unwrap();
        assert_eq!(module.run(b"child", &Budget::default()).unwrap(), b"child");
        assert!(runtime.get_cached(*wasm.claim()).is_some());
    }
}
