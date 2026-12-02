use covalence_lib_dasl::Value;
use covalence_wasm_analyzer::{
    AnalysisInput, AnalyzerSpec, BlockId, Database, ExecOutcome, run_analyzer,
};
use std::fmt::Write;

use crate::{
    elf::{Artifact, Function},
    pipeline::{CallConstraints, Error, PipelineStore, record},
};

/// Classification of a ground SMT obligation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every assertion is true.
    Proved,
    /// An assertion is false.
    Refuted,
    /// The solver could not decide the obligation.
    Deferred,
}

impl Verdict {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Proved => "proved",
            Self::Refuted => "refuted",
            Self::Deferred => "deferred",
        }
    }
}

/// A solver classification and its short diagnostic.
pub struct SmtResult {
    /// The solver's classification.
    pub verdict: Verdict,
    /// Detail explaining the classification.
    pub detail: String,
}

/// Classifies SMT-LIB2 obligations produced by the pipeline.
pub trait SmtSolver: Send + Sync {
    /// Stable identifier for the solver and its version.
    fn id(&self) -> &str;

    /// Decide a ground obligation.
    fn solve(&self, smt2: &str) -> SmtResult;
}

/// Evaluates the ground assertion forms emitted by the formalizer.
#[derive(Default)]
pub struct BuiltinSmtVerifier;

impl SmtSolver for BuiltinSmtVerifier {
    fn id(&self) -> &str {
        "vc.cov.smt.ground.v1"
    }

    fn solve(&self, smt2: &str) -> SmtResult {
        let mut lines = smt2.lines();
        let deferred = || SmtResult {
            verdict: Verdict::Deferred,
            detail: "unsupported ground SMT-LIB2 program".into(),
        };
        if lines.next() != Some("(set-logic QF_LIA)") || lines.next_back() != Some("(check-sat)") {
            return deferred();
        }
        let mut failed = None;
        for (index, line) in lines.enumerate() {
            let Some(ok) = evaluate(line) else {
                return deferred();
            };
            if !ok {
                failed.get_or_insert(index + 1);
            }
        }
        match failed {
            None => SmtResult {
                verdict: Verdict::Proved,
                detail: "all assertions hold".into(),
            },
            Some(index) => SmtResult {
                verdict: Verdict::Refuted,
                detail: format!("assertion {index} is false"),
            },
        }
    }
}

fn evaluate(line: &str) -> Option<bool> {
    let expression = line.strip_prefix("(assert ")?.strip_suffix(')')?;
    match expression {
        "true" => return Some(true),
        "false" => return Some(false),
        _ => {}
    }
    let inner = expression.strip_prefix('(')?.strip_suffix(')')?;
    let (op, operands) = inner.split_once(' ')?;
    let (left, right) = if let Some(nested) = operands.strip_prefix('(') {
        let (inside, right) = nested.split_once(") ")?;
        let mut parts = inside.split_ascii_whitespace();
        let op = parts.next()?;
        let a: u128 = parts.next()?.parse().ok()?;
        let b: u128 = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let left = match op {
            "+" => a.checked_add(b)?,
            "mod" => a.checked_rem(b)?,
            _ => return None,
        };
        (left, right)
    } else {
        let (left, right) = operands.split_once(' ')?;
        (left.parse().ok()?, right)
    };
    let right = right.parse().ok()?;
    match op {
        "<=" => Some(left <= right),
        ">" => Some(left > right),
        "=" => Some(left == right),
        _ => None,
    }
}

pub(crate) struct Validation {
    pub output: BlockId,
    pub witness: BlockId,
    pub obligation: BlockId,
    pub verdict: BlockId,
    pub status: Verdict,
    pub fuel: u64,
}

pub(crate) fn validate(
    store: &PipelineStore,
    db: &Database,
    spec: AnalyzerSpec,
    artifact: &Artifact,
    function: &Function,
    calls: &CallConstraints,
    solver: &dyn SmtSolver,
) -> Result<Validation, Error> {
    let mut descriptor = Vec::new();
    for value in [
        function.size,
        function.offset,
        artifact.len,
        function.section_end,
        function.address,
        function.alignment,
    ] {
        descriptor.extend(value.to_le_bytes());
    }
    let cid = function.text.to_bytes();
    descriptor.extend((cid.len() as u32).to_le_bytes());
    descriptor.extend(cid);
    descriptor.extend(function.ir.to_bytes());
    let descriptor = store.raw(descriptor.into())?;
    let input = AnalysisInput::new(db, spec.module, descriptor, spec.profile);
    let ExecOutcome::Success {
        output_cid,
        output_bytes,
        witness,
    } = run_analyzer(db, input)
    else {
        return Err(Error::Analyzer(run_analyzer(db, input).clone()));
    };
    let layer1_ok = output_bytes.as_ref() == [1] && witness.read_blobs == [function.text];
    let witness_cid = store.encoded_record(witness.encode()?)?;
    let mut smt = String::from("(set-logic QF_LIA)\n");
    for bound in [artifact.len, function.section_end] {
        writeln!(
            smt,
            "(assert (<= (+ {} {}) {bound}))",
            function.offset, function.size
        )
        .unwrap();
    }
    writeln!(smt, "(assert (> {} 0))", function.size).unwrap();
    for extent in [function.address, function.size] {
        writeln!(smt, "(assert (= (mod {extent} {}) 0))", function.alignment).unwrap();
    }
    for edge in &function.edges {
        writeln!(smt, "(assert (> {} {}))", function.size, edge.site).unwrap();
    }
    for target in &calls.local_targets {
        match (calls.rank, target) {
            (Some(caller), Some(callee)) => writeln!(smt, "(assert (> {caller} {callee}))"),
            _ => writeln!(smt, "(assert false)"),
        }
        .unwrap();
    }
    writeln!(smt, "(assert {layer1_ok})").unwrap();
    smt.push_str("(check-sat)\n");
    let result = solver.solve(&smt);
    let obligation = store.value(&record(
        "vc.cov.smt.obligation.v1",
        [
            ("fn_ir", Value::Link(function.ir)),
            ("wasm_output", Value::Link(*output_cid)),
            ("wasm_witness", Value::Link(witness_cid)),
            ("smt2", Value::Link(store.raw(smt.into_bytes().into())?)),
            ("layer1_ok", Value::Bool(layer1_ok)),
        ],
    ))?;
    let verdict = store.value(&record(
        "vc.cov.smt.verdict.v1",
        [
            ("obligation", Value::Link(obligation)),
            ("solver", Value::String(solver.id().into())),
            ("status", Value::String(result.verdict.as_str().into())),
            ("detail", Value::String(result.detail)),
        ],
    ))?;
    Ok(Validation {
        output: *output_cid,
        witness: witness_cid,
        obligation,
        verdict,
        status: result.verdict,
        fuel: witness.fuel_consumed,
    })
}
