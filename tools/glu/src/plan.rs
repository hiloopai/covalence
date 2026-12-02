//! The CI plans that `tools/glu/plan.py` writes, and the jobs they select.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use covalence_lib_cli::clap;
use covalence_lib_error::snafu::{self, ResultExt};

use crate::{Error, FilesystemSnafu, NotRunSnafu, PlanSnafu, PlanTextSnafu};

/// The plan format version this `glu` reads.
const VERSION: u32 = 2;

/// A job of `glu ci` that a plan can select.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Job {
    /// Formatting, Clippy and the changelog.
    Lint,
    /// Rust documentation and crates.io packaging.
    Doc,
    /// The Rust build, and the proof components when the plan needs them.
    Build,
    /// The Python wheel and its tests.
    Python,
    /// The JavaScript package and its tests.
    Js,
    /// One shard of the Rust tests.
    Rust,
}

impl Job {
    fn name(self) -> &'static str {
        match self {
            Job::Lint => "lint",
            Job::Doc => "doc",
            Job::Build => "build",
            Job::Python => "python",
            Job::Js => "js",
            Job::Rust => "rust",
        }
    }
}

/// The jobs and Rust test shards that a change needs.
#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub struct Plan {
    version: u32,
    proofs: bool,
    jobs: Vec<String>,
    shards: Vec<Shard>,
    known: Vec<Test>,
}

/// The Rust tests that one CI job runs.
#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub struct Shard {
    name: String,
    /// Whether the tests read the proof components.
    pub proofs: bool,
    /// The test binaries the shard runs.
    pub tests: Vec<Test>,
    /// Whether the shard runs the workspace's doctests.
    pub doc: bool,
    /// Whether the shard builds the workspace's examples.
    pub examples: bool,
    /// The packages the shard tests with their other feature sets.
    pub variants: Vec<String>,
}

/// One test binary: a package's `lib:`, `bin:`, `test:`, `bench:` or
/// `example-test:` target.
#[derive(covalence_lib_serde::Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub struct Test {
    /// The package name.
    pub package: String,
    /// The target, as `kind:name`.
    pub target: String,
}

impl Test {
    fn kind_and_name(&self) -> Result<(&str, &str), Error> {
        let (kind, name) = self.target.split_once(':').unwrap_or(("", ""));
        let plain = |text: &str| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        };
        snafu::ensure!(
            matches!(kind, "lib" | "bin" | "test" | "bench" | "example-test")
                && plain(name)
                && plain(&self.package),
            PlanSnafu {
                message: format!("unknown target {} of {}", self.target, self.package)
            }
        );
        Ok((kind, name))
    }

    /// How the test binary's runner sees it: the package and file name stem.
    fn key(&self) -> Result<String, Error> {
        let (_, name) = self.kind_and_name()?;
        Ok(format!("{}/{}", self.package, name.replace('-', "_")))
    }
}

/// Cargo's target selection for `tests`. With `--workspace` it also selects
/// same-named targets of other packages, which the runner then skips.
pub fn target_filters(tests: &[Test]) -> Result<Vec<String>, Error> {
    let mut filters = BTreeSet::new();
    for test in tests {
        let (kind, name) = test.kind_and_name()?;
        match kind {
            "lib" => filters.insert(vec!["--lib".to_owned()]),
            "example-test" => filters.insert(vec!["--example".to_owned(), name.to_owned()]),
            _ => filters.insert(vec![format!("--{kind}"), name.to_owned()]),
        };
    }
    Ok(filters.into_iter().flatten().collect())
}

/// A Cargo runner that runs only a shard's test binaries and logs each one.
/// It skips the binaries of the layout's other shards, and fails on any
/// binary that no shard names.
pub struct Runner {
    script: PathBuf,
    log: PathBuf,
    /// Each planned key, and how many test binaries share it: a package's
    /// library and binary can have the same file name stem.
    keys: BTreeMap<String, usize>,
}

impl Runner {
    /// Writes the runner for `tests`, one shard of the layout `known`, under
    /// `dir`.
    pub fn write(dir: &Path, tests: &[Test], known: &[Test]) -> Result<Self, Error> {
        let mut keys = BTreeMap::new();
        for test in tests {
            *keys.entry(test.key()?).or_insert(0) += 1;
        }
        let others = known
            .iter()
            .map(Test::key)
            .collect::<Result<BTreeSet<_>, _>>()?;
        if let Some(key) = keys.keys().find(|key| !others.contains(*key)) {
            return PlanSnafu {
                message: format!("the shard runs {key}, which the layout does not know"),
            }
            .fail();
        }
        let pattern = |keys: &mut dyn Iterator<Item = &String>| {
            keys.map(|key| format!("'{key}'"))
                .collect::<Vec<_>>()
                .join("|")
        };
        let cases = pattern(&mut keys.keys());
        let skipped = pattern(&mut others.iter().filter(|key| !keys.contains_key(*key)));
        let skip = if skipped.is_empty() {
            String::new()
        } else {
            format!(
                "  {skipped})\n    printf 'glu: another shard runs %s\\n' \"$key\" >&2\n    exit 0\n    ;;\n"
            )
        };
        fs::create_dir_all(dir).context(FilesystemSnafu)?;
        let script = dir.join("shard-runner");
        let log = dir.join("shard-ran");
        if log.exists() {
            fs::remove_file(&log).context(FilesystemSnafu)?;
        }
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
# Written by glu ci: run this shard's test binaries, skip other shards'
# and fail on any binary that no shard runs.
name=${{1##*/}}
key="$CARGO_PKG_NAME/${{name%-*}}"
case "$key" in
  {cases})
    printf '%s %s\n' "$key" "$1" >> "$GLU_SHARD_LOG"
    exec "$@"
    ;;
{skip}esac
printf 'glu: no shard runs %s; add it to tools/glu/plan.py\n' "$key" >&2
exit 1
"#
            ),
        )
        .context(FilesystemSnafu)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
                .context(FilesystemSnafu)?;
        }
        Ok(Self { script, log, keys })
    }

    /// The `--config` value that makes Cargo run test binaries through it.
    pub fn config(&self) -> String {
        let path = serde_json::to_string(&self.script).expect("a path serializes");
        format!("target.'cfg(all())'.runner = [{path}]")
    }

    /// Where the runner logs the binaries it ran.
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// Fails unless every planned test binary ran.
    pub fn check(&self) -> Result<(), Error> {
        let log = fs::read_to_string(&self.log).unwrap_or_default();
        let mut ran: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for line in log.lines() {
            let (key, binary) = line.split_once(' ').unwrap_or((line, ""));
            ran.entry(key).or_default().insert(binary);
        }
        let missing: Vec<&str> = self
            .keys
            .iter()
            .filter(|(key, count)| ran.get(key.as_str()).map_or(0, BTreeSet::len) < **count)
            .map(|(key, _)| key.as_str())
            .collect();
        snafu::ensure!(
            missing.is_empty(),
            NotRunSnafu {
                missing: missing.join(", ")
            }
        );
        Ok(())
    }
}

impl Plan {
    /// Reads and checks a plan file.
    pub fn read(path: &Path) -> Result<Self, Error> {
        let text = fs::read(path).context(FilesystemSnafu)?;
        let plan: Plan = serde_json::from_slice(&text).context(PlanTextSnafu)?;
        snafu::ensure!(
            plan.version == VERSION,
            PlanSnafu {
                message: format!("expected version {VERSION}, found {}", plan.version)
            }
        );
        Ok(plan)
    }

    /// Every test binary of the layout, in any shard.
    pub fn known(&self) -> &[Test] {
        &self.known
    }

    /// Whether the build job builds the proof components.
    pub fn proofs(&self) -> bool {
        self.proofs
    }

    /// Fails unless the plan selects `job`, and, for Rust, its shard `shard`.
    pub fn select(&self, job: Job, shard: Option<&str>) -> Result<Option<&Shard>, Error> {
        snafu::ensure!(
            self.jobs.iter().any(|name| name == job.name()),
            PlanSnafu {
                message: format!("the plan does not run the {} job", job.name())
            }
        );
        match (job, shard) {
            (Job::Rust, Some(name)) => self
                .shards
                .iter()
                .find(|shard| shard.name == name)
                .map(Some)
                .ok_or_else(|| Error::Plan {
                    message: format!("the plan has no Rust shard {name}"),
                }),
            (Job::Rust, None) => PlanSnafu {
                message: "the Rust job needs --shard",
            }
            .fail(),
            (_, Some(_)) => PlanSnafu {
                message: "only the Rust job takes --shard",
            }
            .fail(),
            (_, None) => Ok(None),
        }
    }
}
