#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod wire;

use std::{collections::BTreeMap, str::FromStr};

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Codec};
use covalence_lib_dasl::Value;
use covalence_lib_error::snafu::Snafu;
use covalence_oci_spec::{Algorithm, Digest};

/// A value that does not match the checker record schema.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("invalid {field}: {reason}"))]
pub struct Error {
    field: &'static str,
    reason: &'static str,
}

fn invalid(field: &'static str, reason: &'static str) -> Error {
    Error { field, reason }
}

fn drisl(field: &'static str, cid: Cid<Bdasl>) -> Result<(), Error> {
    if cid.codec() != Codec::Drisl.code() {
        return Err(invalid(field, "expected a DRISL link"));
    }
    Ok(())
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn names<T>(field: &'static str, items: &BTreeMap<String, T>) -> Result<(), Error> {
    for name in items.keys() {
        let mut bytes = name.bytes();
        if name.len() > 255
            || !bytes.next().is_some_and(word)
            || !bytes.all(|b| word(b) || b == b'.' || b == b'-')
        {
            return Err(invalid(field, "invalid name"));
        }
    }
    Ok(())
}

wire::record! {
    "covalence.check.oci.v1",
    /// An OCI checker pinned to a manifest digest and resource bounds.
    pub struct OciChecker {
        /// SHA-256 manifest digest, independent of its registry.
        pub image: String,
        /// Entrypoint override, or None to keep the image default.
        pub entrypoint: Option<Vec<String>>,
        /// Command override, or None to keep the image default.
        pub command: Option<Vec<String>>,
        /// Permitted environment overrides with their exact values.
        pub env: BTreeMap<String, String>,
        /// Wall-clock time limit in milliseconds.
        pub timeout_ms: i64,
        /// CPU limit in thousandths of one core.
        pub cpu_millicores: i64,
        /// Memory limit in bytes.
        pub memory_bytes: i64,
        /// Limit on the number of processes.
        pub pids: i64,
        /// Output limit in bytes.
        pub output_bytes: i64,
    }
}

impl OciChecker {
    /// Default wall-clock time limit in milliseconds.
    pub const DEFAULT_TIMEOUT_MS: i64 = 30_000;
    /// Default CPU limit in thousandths of one core.
    pub const DEFAULT_CPU_MILLICORES: i64 = 1_000;
    /// Default memory limit in bytes.
    pub const DEFAULT_MEMORY_BYTES: i64 = 512 << 20;
    /// Default process limit.
    pub const DEFAULT_PIDS: i64 = 64;
    /// Default output limit in bytes.
    pub const DEFAULT_OUTPUT_BYTES: i64 = 8 << 20;

    /// Set the image and default bounds, leaving validation to [`Self::to_value`].
    pub fn new(image: String) -> Self {
        Self {
            image,
            entrypoint: None,
            command: None,
            env: BTreeMap::new(),
            timeout_ms: Self::DEFAULT_TIMEOUT_MS,
            cpu_millicores: Self::DEFAULT_CPU_MILLICORES,
            memory_bytes: Self::DEFAULT_MEMORY_BYTES,
            pids: Self::DEFAULT_PIDS,
            output_bytes: Self::DEFAULT_OUTPUT_BYTES,
        }
    }

    /// Check the manifest digest, argument lists, environment and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        if !self
            .image
            .parse::<Digest>()
            .is_ok_and(|d| d.registered() == Some(Algorithm::Sha256))
        {
            return Err(invalid("image", "expected an OCI sha256 manifest digest"));
        }
        for (field, args) in [("entrypoint", &self.entrypoint), ("command", &self.command)] {
            if args.iter().flatten().any(|s| s.contains('\0')) {
                return Err(invalid(field, "NUL in argument"));
            }
        }
        if self
            .entrypoint
            .as_ref()
            .and_then(|args| args.first())
            .is_some_and(String::is_empty)
        {
            return Err(invalid("entrypoint", "empty executable"));
        }
        for (key, value) in &self.env {
            let mut bytes = key.bytes();
            if !bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                || !bytes.all(word)
                || value.contains('\0')
            {
                return Err(invalid("env", "invalid variable name or NUL in value"));
            }
        }
        for (field, bound) in [
            ("timeout_ms", self.timeout_ms),
            ("cpu_millicores", self.cpu_millicores),
            ("memory_bytes", self.memory_bytes),
            ("pids", self.pids),
            ("output_bytes", self.output_bytes),
        ] {
            if bound <= 0 {
                return Err(invalid(field, "expected a positive limit"));
            }
        }
        Ok(())
    }
}

wire::record! {
    "covalence.check.request.v1",
    /// A checker specification and the named inputs it evaluates.
    pub struct CheckRequest {
        /// DRISL link to the checker specification.
        pub checker: Cid<Bdasl>,
        /// Named links to raw blocks, DRISL values or directory snapshots.
        pub inputs: BTreeMap<String, Cid<Bdasl>>,
    }
}

impl CheckRequest {
    /// Build a named request, omitting absent solution and proof links.
    pub fn theorem(
        checker: Cid<Bdasl>,
        problem: Cid<Bdasl>,
        solution: Option<Cid<Bdasl>>,
        proof: Option<Cid<Bdasl>>,
    ) -> Self {
        let mut inputs = BTreeMap::from([("problem".into(), problem)]);
        if let Some(cid) = solution {
            inputs.insert("solution".into(), cid);
        }
        if let Some(cid) = proof {
            inputs.insert("proof".into(), cid);
        }
        Self { checker, inputs }
    }

    /// Check the specification link and input names.
    pub fn validate(&self) -> Result<(), Error> {
        drisl("checker", self.checker)?;
        names("inputs", &self.inputs)
    }
}

/// The outcome of a check. Only [`Verdict::Pass`] establishes acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// The checker accepted.
    Pass,
    /// The checker rejected.
    Fail,
    /// Execution failed.
    Error,
    /// The time limit expired.
    Timeout,
    /// The checker could not decide.
    Inconclusive,
}

impl Verdict {
    /// All v1 verdicts.
    pub const ALL: [Self; 5] = [
        Self::Pass,
        Self::Fail,
        Self::Error,
        Self::Timeout,
        Self::Inconclusive,
    ];

    /// The exact string used in a v1 result.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Inconclusive => "inconclusive",
        }
    }
}

impl FromStr for Verdict {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == s)
            .ok_or_else(|| invalid("verdict", "unknown outcome"))
    }
}

wire::record! {
    "covalence.check.result.v1",
    /// The reproducible answer for a request.
    pub struct CheckResult {
        /// DRISL link to the check request.
        pub request: Cid<Bdasl>,
        /// Checker outcome.
        pub verdict: Verdict,
        /// Optional DRISL link to structured output.
        pub output: Option<Cid<Bdasl>>,
        /// Optional explanation of the answer.
        pub diagnostics: Option<String>,
        /// Named integer measurements that contribute to the answer's identity.
        pub metrics: BTreeMap<String, i64>,
    }
}

impl CheckResult {
    /// Check the request and output links and metric names.
    pub fn validate(&self) -> Result<(), Error> {
        drisl("request", self.request)?;
        if let Some(output) = self.output {
            drisl("output", output)?;
        }
        names("metrics", &self.metrics)
    }
}

wire::record! {
    "covalence.check.run.v1",
    /// An unsigned receipt describing one execution.
    pub struct CheckRun {
        /// DRISL link to the check result.
        pub result: Cid<Bdasl>,
        /// Exit code reported by the runner.
        pub exit_code: i64,
        /// Elapsed time in milliseconds.
        pub elapsed_ms: i64,
        /// Optional link to the raw log bytes.
        pub log: Option<Cid<Bdasl>>,
        /// Named links to raw or DRISL artifacts, including snapshots.
        pub artifacts: BTreeMap<String, Cid<Bdasl>>,
    }
}

impl CheckRun {
    /// Check the link codecs, elapsed time and artifact names.
    pub fn validate(&self) -> Result<(), Error> {
        drisl("result", self.result)?;
        if self.log.is_some_and(|cid| cid.codec() != Codec::Raw.code()) {
            return Err(invalid("log", "expected a raw link"));
        }
        if self.elapsed_ms < 0 {
            return Err(invalid("elapsed_ms", "negative duration"));
        }
        names("artifacts", &self.artifacts)
    }
}

/// A synchronous implementation of a checker.
pub trait CheckerRunner {
    /// A failure that prevents the runner from returning a receipt.
    type Error;

    /// Verify the checker and inputs, store the request and result, and return a receipt.
    fn run(&self, request: &CheckRequest, cas: &dyn Cas) -> Result<CheckRun, Self::Error>;
}
