#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod archives;
mod atomic;
mod blobs;
mod builds;
mod demand;
mod dependencies;
pub mod error;
mod gc;
mod lake_hash;
mod local;
mod mapping;
mod modules;
mod outputs;
mod overlay;
pub mod pool;
mod project;
mod restore;
mod scope;
mod seed;
mod snapshot;
mod sources;
mod sources_tree;
mod storage;
mod toolchain;

use std::{env, path::PathBuf, process::ExitCode};

use covalence_lib_cli::clap::{self, Parser, ValueEnum};
use covalence_lib_error::miette;

use error::{IoResult, Result, invalid};
use project::Project;

#[derive(Clone, ValueEnum)]
enum Action {
    Dependencies,
    Build,
    Put,
    Get,
    /// Delete what only scopes unused for `COVALENCE_LAKE_GC_DAYS` hold.
    Gc,
    /// Print the targets a change from `--base` can affect.
    Scope,
}

#[derive(Parser)]
#[command(
    version,
    about = "Record successful Lake builds and share their artifacts over S3"
)]
struct Cli {
    #[arg(value_enum)]
    action: Action,
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(long)]
    repository: Option<String>,
    #[arg(long)]
    record: Option<PathBuf>,
    /// With `get`, fill a host that never installed this repository's
    /// mappings from a published seed. With targets, this can fill missing
    /// outputs even if no searched commit has a map. With `put`, publish
    /// this build's seed for such hosts.
    #[arg(long)]
    seed: bool,
    /// With `get --seed`, defer the seed for explicit +Module targets whose
    /// workspace import closure contains at most N modules. Require exact
    /// index hits for all targets and dependencies. One non-target root
    /// package import may be unindexed; it still counts toward N.
    #[arg(long, value_name = "N")]
    defer_seed_up_to: Option<std::num::NonZeroUsize>,
    /// With `put --seed`, Zstandard level for new seed chunks (default: 6).
    /// Negative levels favor speed; 0 uses Zstandard's default.
    #[arg(
        long,
        allow_negative_numbers = true,
        value_parser = clap::value_parser!(i32).range(seed_levels())
    )]
    seed_level: Option<i32>,
    /// With `put`, limit concurrent S3 HEAD checks for revision-map
    /// artifacts (1–256, default: 64). Does not change uploads.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=256))]
    head_workers: Option<u16>,
    /// With `put`, publish only outputs by input hash: nothing keyed by
    /// the commit, even with a recorded build of it.
    #[arg(long)]
    outputs_only: bool,
    /// With `put` or `get`, append a JSON report to stdout, or write it to PATH.
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "-")]
    json: Option<PathBuf>,
    /// With `scope`, the revision the change starts from.
    #[arg(long)]
    base: Option<String>,
    /// With `scope`, a Git glob from the repository's root of files Lake
    /// never reads, such as `docs/**`.
    #[arg(long)]
    exclude: Vec<String>,
    #[arg(last = true, allow_hyphen_values = true)]
    targets: Vec<String>,
}

fn seed_levels() -> std::ops::RangeInclusive<i64> {
    let (min, max) = zstd::compression_level_range().into_inner();
    i64::from(min)..=i64::from(max)
}

impl Cli {
    fn publish_options(&self) -> Result<storage::PublishOptions> {
        let put = matches!(self.action, Action::Put);
        if self.seed_level.is_some() && (!put || !self.seed) {
            return Err(invalid("--seed-level applies to put --seed"));
        }
        if self.head_workers.is_some() && (!put || self.outputs_only) {
            return Err(invalid(
                "--head-workers applies to put without --outputs-only",
            ));
        }
        Ok(storage::PublishOptions {
            seed_level: self.seed.then_some(self.seed_level.unwrap_or(6)),
            head_workers: usize::from(self.head_workers.unwrap_or(64)),
        })
    }
}

fn execute(cli: Cli) -> Result<()> {
    let publish_options = cli.publish_options()?;
    if cli.json.is_some() && !matches!(cli.action, Action::Put | Action::Get) {
        return Err(invalid("--json applies to put and get"));
    }
    if cli.defer_seed_up_to.is_some() && !(cli.seed && matches!(cli.action, Action::Get)) {
        return Err(invalid("--defer-seed-up-to applies to get --seed"));
    }
    let mut snapshot = snapshot::Report::Skipped;
    let started = std::time::Instant::now();
    let root = cli.root.canonicalize().operation("locate project root")?;
    let record = cli.record.unwrap_or_else(|| root.join("build/lake-cache"));
    let workspace = Project::workspace_of(&root)?;
    let prepares = matches!(
        cli.action,
        Action::Dependencies | Action::Build | Action::Get
    );
    let project = Project {
        lean: toolchain::Lean::new(&root, prepares)?,
        root,
        record: std::path::absolute(record).operation("resolve build record path")?,
        repository: cli
            .repository
            .or_else(|| env::var("GITHUB_REPOSITORY").ok())
            .unwrap_or_default(),
        workspace,
    };
    if !matches!(cli.action, Action::Scope) && (cli.base.is_some() || !cli.exclude.is_empty()) {
        return Err(invalid("--base and --exclude apply to scope"));
    }
    if matches!(cli.action, Action::Gc) && !cli.targets.is_empty() {
        return Err(invalid("gc accepts no targets"));
    }
    if cli.seed && !matches!(cli.action, Action::Get | Action::Put) {
        return Err(invalid("--seed applies to get and put"));
    }
    if cli.outputs_only && (cli.seed || !matches!(cli.action, Action::Put)) {
        return Err(invalid("--outputs-only applies to put without --seed"));
    }
    // A local pool is offline, and `dependencies` fetches from upstream.
    if matches!(cli.action, Action::Dependencies) && storage::local_pool()?.is_some() {
        return Err(invalid(format!(
            "dependencies fetches upstream snapshots, and a local pool ({}) is offline; get restores the Git dependencies' builds too",
            storage::POOL_DIR
        )));
    }
    if matches!(cli.action, Action::Put) && !cli.targets.is_empty() {
        return Err(invalid(
            "put publishes a recorded build and accepts no targets",
        ));
    }
    if project.repository.is_empty()
        && !matches!(
            cli.action,
            Action::Dependencies | Action::Gc | Action::Scope
        )
    {
        return Err(invalid("--repository or GITHUB_REPOSITORY is required"));
    }
    let cache = project.cache_dir()?;
    // gc itself takes the lock exclusively.
    let in_use = (!matches!(cli.action, Action::Gc | Action::Scope))
        .then(|| gc::in_use(&cache))
        .transpose()?;
    let store = || {
        let kv = storage::store()?;
        // A restore checks the dependencies out while its seed downloads.
        if !matches!(cli.action, Action::Put | Action::Get) {
            sources::materialize(&project, &*kv)?;
        }
        Ok::<_, error::Error>(kv)
    };
    // A module that two Lake libraries claim gets a different trace from run
    // to run, so no build or recording runs over one.
    if matches!(cli.action, Action::Build)
        || (!cli.targets.is_empty() && matches!(cli.action, Action::Get | Action::Dependencies))
    {
        modules::one_library(&project, &project.packages()?)?;
    }
    std::thread::scope(|threads| {
        // The toolchain installs while the dependencies check out and the
        // seed downloads; Lake runs wait for it.
        if prepares {
            threads.spawn(|| project.lean.ready(&project.root));
        }
        match cli.action {
            // Without a pool, the upstream snapshots still come from their
            // public service.
            Action::Dependencies if env::var_os("LAKE_CI_BUCKET").is_none() => {
                dependencies::upstream_only(&project, &cli.targets)
            }
            Action::Dependencies => dependencies::fetch(&project, &store()?, &cli.targets),
            Action::Build => {
                let fetches = outputs::start(&project)?;
                project.build(&store()?, &cli.targets)?;
                fetches.report()
            }
            Action::Put => {
                outputs::forget_report(&project)?;
                // Commit-keyed records come only from a build `build`
                // recorded at this clean commit, or found published already;
                // a receipt of another tree publishes outputs only, and a
                // changed one fails. `--outputs-only` reads no receipt.
                let recorded = !cli.outputs_only && project.recorded()?;
                let read = std::time::SystemTime::now();
                let built = outputs::built(&project)?;
                if built.is_empty() && !recorded {
                    println!("Lake cache: nothing built since the last put");
                    // No output, so no scope to name.
                    outputs::report(&project, "", &[])?;
                    outputs::published(&project, read)
                } else {
                    let kv = store()?;
                    let scope = project.identity()?.scope;
                    let (published, entries) =
                        outputs::publish(&project.cache_dir()?, kv.clone(), &scope, built)?;
                    snapshot = snapshot::publish(&project, &kv, &scope, entries)?;
                    outputs::report(&project, &scope, &published)?;
                    outputs::published(&project, read)?;
                    if recorded {
                        storage::publish(&project, &kv, publish_options)?;
                        project.lean.publish(&kv)
                    } else if cli.outputs_only {
                        println!("Lake cache: published outputs only, as --outputs-only asks");
                        Ok(())
                    } else {
                        println!(
                            "Lake cache: no recorded build of this commit; published outputs only"
                        );
                        Ok(())
                    }
                }
            }
            Action::Get => {
                project.forget_receipt()?;
                let fetches = outputs::start(&project)?;
                snapshot = restore::restore(
                    &project,
                    &store()?,
                    &cli.targets,
                    cli.seed,
                    cli.defer_seed_up_to.map(usize::from),
                    started,
                )?;
                fetches.report()?;
                drop(in_use);
                gc::after_restore(&cache)
            }
            Action::Gc => gc::collect(&cache),
            Action::Scope => {
                let base = cli.base.ok_or_else(|| invalid("scope requires --base"))?;
                let targets = scope::scope(&project, &base, &cli.exclude, &cli.targets)?;
                println!("{}", targets.join(" "));
                Ok(())
            }
        }?;
        // A run that never started Lake still leaves the toolchain ready for
        // the steps after it.
        project.lean.ready(&project.root)?;
        if let Some(path) = cli.json {
            let report = serde_json::json!({
                "version": 1, "action": if matches!(cli.action, Action::Put) {"put"} else {"get"},
                "snapshot": snapshot, "elapsed_ms": started.elapsed().as_millis(),
            });
            if path.as_os_str() == "-" {
                println!("{report}");
            } else {
                atomic::write(&path, error::encode(&report)?, "write JSON report")?;
            }
        }
        Ok(())
    })
}

/// Run the command line, or, under Lake as its `CURL`, a download.
pub fn main() -> ExitCode {
    let result = if env::var_os("COVALENCE_LAKE_SCOPE").is_some() {
        restore::download(&env::args().skip(1).collect::<Vec<_>>())
    } else {
        execute(Cli::parse()).map(|()| ExitCode::SUCCESS)
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{:?}", miette::Report::new(error));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn publication_defaults_and_overrides() {
        let options = |args: &[&str]| {
            Cli::try_parse_from(["cov-lake-cache", "put"].iter().chain(args))
                .unwrap()
                .publish_options()
                .unwrap()
        };
        assert_eq!(options(&[]).seed_level, None);
        let defaults = options(&["--seed"]);
        assert_eq!(defaults.seed_level, Some(6));
        assert_eq!(defaults.head_workers, 64);
        let custom = options(&["--seed", "--seed-level", "-1", "--head-workers", "1"]);
        assert_eq!(custom.seed_level, Some(-1));
        assert_eq!(custom.head_workers, 1);
    }

    #[test]
    fn publication_limits() {
        let parse = |flag, value: &str| {
            Cli::try_parse_from(["cov-lake-cache", "put", "--seed", flag, value])
        };
        let (min, max) = zstd::compression_level_range().into_inner();
        for level in [min, 0, max] {
            assert!(parse("--seed-level", &level.to_string()).is_ok());
        }
        for level in [min - 1, max + 1] {
            assert!(parse("--seed-level", &level.to_string()).is_err());
        }
        assert!(parse("--head-workers", "256").is_ok());
        for count in ["0", "-1", "257"] {
            assert!(parse("--head-workers", count).is_err());
        }
    }

    #[test]
    fn command_preserves_lake_target_flags() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "cov-lake-cache",
            "build",
            "--repository",
            "example/proofs",
            "--",
            "--jobs=2",
            "Demo",
        ])
        .unwrap();
        assert_eq!(cli.targets, ["--jobs=2", "Demo"]);
        assert!(!cli.outputs_only);
        let cli = Cli::try_parse_from(["cov-lake-cache", "put", "--outputs-only"]).unwrap();
        assert!(cli.outputs_only);
    }
}
