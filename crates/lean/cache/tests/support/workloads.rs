//! Whole-command study and exact S3 budgets for the same sequence of operations.

use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use super::{Fixture, REPOSITORY, checked, log, private_toolchain, support::Traffic, toolchain};

#[derive(Clone, Copy, Debug)]
enum Pool {
    Bucket,
    Directory,
}

fn setup(extra: usize) -> (Fixture, PathBuf) {
    let f = Fixture::new();
    // The binary digest of leantar enters the scope in compressed snapshots.
    // Give local and CI builds the same identity in this private pool only.
    let bin = private_toolchain(&f).join("bin");
    fs::rename(bin.join("leantar"), bin.join("codec")).unwrap();
    fs::write(
        bin.join("leantar"),
        "#!/bin/sh\nexec \"${0%/*}/codec\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(
        bin.join("leantar"),
        fs::metadata(bin.join("codec")).unwrap().permissions(),
    )
    .unwrap();
    if extra != 0 {
        let mut imports = fs::read_to_string(f.root.join("Demo.lean")).unwrap();
        for i in 0..extra {
            fs::write(
                f.root.join(format!("Demo/M{i}.lean")),
                format!("module\npublic def value{i} : Nat := {i}\n"),
            )
            .unwrap();
            imports.push_str(&format!("public import Demo.M{i}\n"));
        }
        fs::write(f.root.join("Demo.lean"), imports).unwrap();
        f.commit();
    }
    (f, bin.join("lake"))
}

fn workloads(pool: Pool, extra: usize, benchmark: bool) -> Vec<(&'static str, Traffic)> {
    let (f, lake) = setup(extra);
    let dir = f.temporary.path();
    let local = dir.join("pool");
    fs::create_dir(&local).unwrap();
    if benchmark {
        f.server.meter.lock().unwrap().delay = Duration::from_millis(10);
    }
    let mut results = Vec::new();
    let mut run = |name, action: &str, args: &[&str]| {
        let cli = env!("CARGO_BIN_EXE_cov-lake-cache");
        let rss = dir.join("rss");
        let mut cmd = if benchmark {
            let mut time = Command::new("/usr/bin/time");
            time.args(["-f", "%M", "-o"]).arg(&rss).arg(cli);
            time
        } else {
            Command::new(cli)
        };
        f.env(&mut cmd);
        cmd.env("LAKE", &lake)
            .args([action, "--repository", REPOSITORY])
            .args(args);
        match pool {
            Pool::Bucket => cmd.env_remove("LAKE_CI_POOL_DIR"),
            Pool::Directory => cmd
                .env_remove("LAKE_CI_BUCKET")
                .env("LAKE_CI_POOL_DIR", &local),
        };
        let start = Instant::now();
        let output = checked(&mut cmd);
        let elapsed = start.elapsed();
        let traffic = std::mem::take(&mut f.server.meter.lock().unwrap().traffic);
        if benchmark {
            let peak = fs::read_to_string(rss).unwrap();
            let [gets, heads, puts, downloaded, uploaded] = traffic.counts();
            println!(
                "lake,{pool:?},{},{name},{:.3},{},{gets},{heads},{puts},{downloaded},{uploaded}",
                extra + 3,
                elapsed.as_secs_f64() * 1000.0,
                peak.trim(),
            );
        }
        results.push((name, traffic));
        log(&output)
    };
    run("build", "build", &["--", "Demo"]);
    // Exercise revision maps, not the exact-tree shortcut. Compressed build
    // manifest sizes vary across temporary checkouts. Keep them in the study.
    if !benchmark {
        fs::remove_file(f.record("build.json")).unwrap();
    }
    run("cold-put", "put", &["--seed"]);
    run("warm-put", "put", &["--seed"]);
    f.reset_local();
    run("cold-get", "get", &[]);
    run("warm-get", "get", &[]);
    f.reset_local();
    let marker = f.root.join("untracked.txt");
    fs::write(&marker, "skip tree").unwrap();
    let seed = run("targeted-seed", "get", &["--seed", "--", "Demo"]);
    assert!(
        seed.contains("Lake cache: seeded") && !seed.contains("Built Demo"),
        "{seed}"
    );
    fs::remove_file(marker).unwrap();
    let noop = run("noop-build", "build", &["--", "Demo"]);
    assert!(!noop.contains("Built Demo"), "{noop}");
    fs::write(
        f.root.join("Demo/A.lean"),
        "module\npublic def changed : Nat := 42\n",
    )
    .unwrap();
    f.commit();
    run("edit-build", "build", &["--", "Demo"]);
    if !benchmark {
        fs::remove_file(f.record("build.json")).unwrap();
    }
    run("edit-put", "put", &["--seed"]);
    run("edit-get", "get", &[]);
    results
}

impl Traffic {
    fn counts(&self) -> [u64; 5] {
        [
            self.gets,
            self.heads,
            self.puts,
            self.downloaded,
            self.uploaded,
        ]
    }
}

#[test]
fn exact_object_traffic() {
    let (cold, warm, restore, seed, edit) = match toolchain().as_str() {
        "leanprover/lean4:nightly-2026-10-30" => {
            (36776, 2351, 12374, 16958, [10, 22, 38, 2317, 26241])
        }
        "leanprover/lean4:nightly-2026-11-05" => {
            (36837, 2349, 12393, 16978, [10, 23, 37, 2317, 26156])
        }
        other => panic!("record object budgets for {other}"),
    };
    // GET, HEAD, PUT, downloaded object bytes, uploaded object bytes.
    let expected = [
        ("build", [4, 0, 0, 0, 0]),
        ("cold-put", [6, 36, 59, 0, cold]),
        ("warm-put", [7, 1, 1, warm, 60]),
        ("cold-get", [25, 0, 0, restore, 0]),
        ("warm-get", [3, 0, 0, 120, 0]),
        ("targeted-seed", [25, 0, 0, seed, 0]),
        ("noop-build", [2, 0, 0, 60, 0]),
        ("edit-build", [3, 0, 0, 0, 0]),
        ("edit-put", edit),
        ("edit-get", [4, 0, 0, 180, 0]),
    ];
    let actual = workloads(Pool::Bucket, 0, false);
    assert_eq!(actual.len(), expected.len());
    for ((name, traffic), (operation, counts)) in actual.into_iter().zip(expected) {
        assert_eq!(name, operation);
        assert_eq!(traffic.counts(), counts, "{name} on {}", toolchain());
    }
}

#[test]
#[ignore = "Linux CLI study; needs GNU time and the Lake integration toolchain"]
fn measure_cli() {
    let extra = std::env::var("LAKE_BENCH_EXTRA").map_or(0, |s| s.parse().unwrap());
    println!("study,pool,modules,operation,wall_ms,peak_kib,get,head,put,download,upload");
    for pool in [Pool::Directory, Pool::Bucket] {
        workloads(pool, extra, true);
    }
}
