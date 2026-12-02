//! Time and compare certificate checking on the HOL proof libraries.
//!
//! ```sh
//! cargo run --release -p covalence-kernel --example replay_bench -- \
//!     [--trials N] [--negative-stride N] [--outcomes FILE] [--differential] [CORPUS...]
//! ```
//!
//! Each corpus is the exact certificate stream that a library procedure in
//! `covalence-math-hol` sends to a [`KernelSession`]. For each one the tool:
//!
//! - checks every certificate as the library emits it (`check`);
//! - replays every named theorem from the stored blocks in a fresh session and
//!   store, once cold and then `--trials` more times (`replay`);
//! - submits mutated certificates and replays under tighter limits, with a
//!   missing block and with tampered bytes (`negative`).
//!
//! Every acceptance and rejection becomes one outcome line, and the summary
//! prints a digest of those lines. Two builds accept and reject the same inputs
//! exactly when their digests match; `--outcomes` writes the lines for a diff.
//! Every trial starts from a new session and store, so no checked theorem or
//! cached constant carries over between trials.
//!
//! `--differential` also checks each certificate's terms with the uncached
//! decoder and each checked judgment with [`Sequent::value_with_limits`], and
//! fails on any difference from the session's cached decoder and
//! [`Sequent::check_limits`].
//!
//! To build this tool on a revision without [`Sequent::check_limits`], such as
//! one from before the constant cache, replace its single call with
//! `value_with_limits`. Every other mode uses only APIs those revisions have.
//!
//! [`Sequent::value_with_limits`]: covalence_kernel::Sequent::value_with_limits
//! [`Sequent::check_limits`]: covalence_kernel::Sequent::check_limits

use std::{
    collections::BTreeMap,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{
    Cid, DecodeLimits, Error, JudgmentLimits, KernelLimits, KernelSession, Receipt, Tm, Value,
};
use covalence_lib_cid::{Blake3, Fact};
use covalence_math_hol::{NamedProof, nat_foundation::library, totalized, typedef};
use serde_json::Value as Json;

type Generate =
    fn(&mut dyn FnMut(&str) -> Result<String, String>) -> Result<Vec<NamedProof>, String>;

struct Corpus {
    name: &'static str,
    foundation: bool,
    generate: Generate,
}

fn corpora() -> Vec<Corpus> {
    vec![
        Corpus {
            name: "hol",
            foundation: false,
            generate: |infer| covalence_math_hol::run_library(|c| infer(c)),
        },
        Corpus {
            name: "typedef",
            foundation: false,
            generate: |infer| typedef::run_typedef_library(|c| infer(c)),
        },
        Corpus {
            name: "totalized",
            foundation: false,
            generate: |infer| totalized::run_totalized_library(|c| infer(c)),
        },
        Corpus {
            name: "nat",
            foundation: true,
            generate: |infer| library::run_nat_library(|c| infer(c)),
        },
    ]
}

struct Options {
    trials: usize,
    negative_stride: usize,
    outcomes: Option<String>,
    differential: bool,
    only: Vec<String>,
}

fn options() -> Options {
    let mut options = Options {
        trials: 3,
        negative_stride: 0,
        outcomes: None,
        differential: false,
        only: vec![],
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let mut number = |name: &str| -> usize {
            arguments
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or_else(|| panic!("{name} needs a number"))
        };
        match argument.as_str() {
            "--trials" => options.trials = number("--trials"),
            "--negative-stride" => options.negative_stride = number("--negative-stride"),
            "--outcomes" => options.outcomes = arguments.next(),
            "--differential" => options.differential = true,
            name if !name.starts_with("--") => options.only.push(name.into()),
            other => panic!("unknown option {other}"),
        }
    }
    options
}

fn session(foundation: bool, limits: KernelLimits) -> (KernelSession, Arc<MemoryCas>) {
    let store = Arc::new(MemoryCas::default());
    let session = if foundation {
        let mut session = KernelSession::foundation_with_limits(store.clone(), limits);
        session.install_foundation().unwrap();
        session
    } else {
        KernelSession::with_limits(store.clone(), limits)
    };
    (session, store)
}

fn judgment(result: &Result<Receipt, Error>) -> String {
    match result {
        Ok(receipt) => format!("ok {}", receipt.judgment.cid().unwrap()),
        Err(error) => format!("err {error}"),
    }
}

struct Checked {
    certificates: Vec<String>,
    proofs: Vec<Cid>,
    roots: Vec<(String, Cid)>,
    blocks: Vec<(Cid, Vec<u8>)>,
    session: KernelSession,
}

fn check(
    corpus: &Corpus,
    differential: bool,
    out: &mut Vec<String>,
) -> (Checked, Duration, Duration) {
    let (mut session, store) = session(corpus.foundation, KernelLimits::default());
    let mut certificates = Vec::new();
    let mut proofs = Vec::new();
    let mut kernel = Duration::ZERO;
    let started = Instant::now();
    let roots = (corpus.generate)(&mut |certificate| {
        let clock = Instant::now();
        let result = session.submit_json(certificate);
        kernel += clock.elapsed();
        if differential {
            compare_paths(&mut session, certificate, &result);
        }
        out.push(format!(
            "check {} {} {}",
            corpus.name,
            certificates.len(),
            judgment(&result)
        ));
        certificates.push(certificate.to_owned());
        let receipt = result.map_err(|error| error.to_string())?;
        proofs.push(receipt.proof);
        Ok(receipt.proof.to_string())
    })
    .unwrap();
    let total = started.elapsed();
    let roots = roots
        .into_iter()
        .map(|proof| (proof.name, proof.proof.parse().unwrap()))
        .collect();
    let blocks = stored_blocks(&store);
    (
        Checked {
            certificates,
            proofs,
            roots,
            blocks,
            session,
        },
        total,
        kernel,
    )
}

/// Every block in a store, as authenticated bytes.
fn stored_blocks(store: &MemoryCas) -> Vec<(Cid, Vec<u8>)> {
    store
        .facts()
        .into_iter()
        .map(|fact| {
            let bytes = fact.bytes().to_vec();
            let cid = Value::decode(&bytes).unwrap().cid().unwrap().into();
            (cid, bytes)
        })
        .collect()
}

/// Compare the session's decoding and judgment checks with the uncached paths.
fn compare_paths(session: &mut KernelSession, certificate: &str, result: &Result<Receipt, Error>) {
    let json: Json = serde_json::from_str(certificate).unwrap();
    let mut terms = Vec::new();
    collect_terms(&json, &mut terms);
    for term in terms {
        let value = Value::from_json(&term.to_string()).unwrap();
        let cached = session.term(&value).map(|term| term.value());
        let direct =
            Tm::decode_with_limits(session.cas().as_ref(), &value, DecodeLimits::default())
                .map(|term| term.value());
        assert_eq!(
            format!("{cached:?}"),
            format!("{direct:?}"),
            "cached and uncached decoding differ for {term}"
        );
    }
    if let Ok(receipt) = result {
        // Already checked: this returns the session's cached theorem.
        let theorem = session.theorem(&receipt.proof).unwrap();
        for max_nodes in [1, 16, 256, 4096, 100_000] {
            let limits = JudgmentLimits {
                max_nodes,
                ..JudgmentLimits::default()
            };
            let fast = theorem.seq().check_limits(limits).is_ok();
            let slow = theorem
                .seq()
                .value_with_limits(limits)
                .and_then(|value| Ok(value.encode()?))
                .is_ok();
            assert_eq!(fast, slow, "judgment limit checks differ at {max_nodes}");
        }
    }
}

fn collect_terms<'a>(json: &'a Json, terms: &mut Vec<&'a Json>) {
    match json {
        Json::Object(fields) => {
            if fields
                .get("$type")
                .and_then(Json::as_str)
                .is_some_and(|tag| tag.starts_with("vc.cov.tm#"))
            {
                terms.push(json);
                return;
            }
            fields
                .values()
                .for_each(|field| collect_terms(field, terms));
        }
        Json::Array(items) => items.iter().for_each(|item| collect_terms(item, terms)),
        _ => {}
    }
}

fn replay(corpus: &Corpus, checked: &Checked, limits: KernelLimits) -> (Vec<String>, Duration) {
    let started = Instant::now();
    let (mut fresh, _) = session(corpus.foundation, limits);
    for (cid, bytes) in &checked.blocks {
        fresh.insert_block(*cid, bytes.clone()).unwrap();
    }
    let lines = checked
        .roots
        .iter()
        .map(|(name, proof)| format!("{name} {}", judgment(&fresh.replay(proof))))
        .collect();
    (lines, started.elapsed())
}

/// Edit one certificate in place, or return `None` when the edit does not apply.
type Mutation = fn(&mut Json, &Checked, usize) -> Option<()>;

/// Deterministic certificate mutations.
fn mutations() -> Vec<(&'static str, Mutation)> {
    vec![
        ("premise", |json, checked, index| {
            let other = checked.proofs.get(index.checked_sub(1)?)?.to_string();
            replace_first(json, &mut |value| match value {
                Json::Object(fields) if fields.len() == 1 && fields.contains_key("$link") => {
                    (fields["$link"] != other)
                        .then(|| fields["$link"] = Json::String(other.clone()))
                }
                _ => None,
            })
        }),
        ("rename", |json, _, _| {
            replace_first(json, &mut |value| match value {
                Json::Object(fields)
                    if fields.get("$type").and_then(Json::as_str) == Some("vc.cov.tm#var") =>
                {
                    let Some(Json::String(name)) = fields.get_mut("name") else {
                        return None;
                    };
                    name.push('\'');
                    Some(())
                }
                _ => None,
            })
        }),
        ("retype", |json, _, _| {
            replace_first(json, &mut |value| match value {
                Json::Object(fields) => {
                    let tag = fields.get_mut("$type")?;
                    let swapped = match tag.as_str()? {
                        "vc.cov.ty#bool" => "vc.cov.ty#nat",
                        "vc.cov.ty#nat" => "vc.cov.ty#bool",
                        _ => return None,
                    };
                    *tag = Json::String(swapped.into());
                    Some(())
                }
                _ => None,
            })
        }),
        ("drop", |json, _, _| {
            let fields = json.as_object_mut()?;
            let key = fields.keys().rfind(|key| *key != "$type")?.clone();
            fields.remove(&key);
            Some(())
        }),
        ("rule", |json, checked, index| {
            let tag = |certificate: &str| -> Option<String> {
                let json: Json = serde_json::from_str(certificate).ok()?;
                Some(json.get("$type")?.as_str()?.to_owned())
            };
            let own = json.get("$type")?.as_str()?.to_owned();
            let other = checked.certificates[..index]
                .iter()
                .rev()
                .filter_map(|certificate| tag(certificate))
                .find(|other| *other != own)?;
            json["$type"] = Json::String(other);
            Some(())
        }),
    ]
}

/// Apply `edit` to the first value in depth-first order where it succeeds.
fn replace_first(json: &mut Json, edit: &mut dyn FnMut(&mut Json) -> Option<()>) -> Option<()> {
    if edit(json).is_some() {
        return Some(());
    }
    match json {
        Json::Object(fields) => fields
            .values_mut()
            .find_map(|field| replace_first(field, edit)),
        Json::Array(items) => items.iter_mut().find_map(|item| replace_first(item, edit)),
        _ => None,
    }
}

fn negative(corpus: &Corpus, checked: &mut Checked, stride: usize, out: &mut Vec<String>) {
    let name = corpus.name;
    for index in (0..checked.certificates.len()).step_by(stride.max(1)) {
        for (mutation, apply) in mutations() {
            let mut json: Json = serde_json::from_str(&checked.certificates[index]).unwrap();
            if apply(&mut json, checked, index).is_none() {
                continue;
            }
            let result = checked.session.submit_json(&json.to_string());
            out.push(format!(
                "negative {name} {index} {mutation} {}",
                judgment(&result)
            ));
        }
    }
    let tight = [
        (
            "decode-nodes",
            KernelLimits {
                decode: DecodeLimits {
                    max_nodes: 2_000,
                    ..DecodeLimits::default()
                },
                ..KernelLimits::default()
            },
        ),
        (
            "decode-depth",
            KernelLimits {
                decode: DecodeLimits {
                    max_depth: 24,
                    ..DecodeLimits::default()
                },
                ..KernelLimits::default()
            },
        ),
        (
            "block-bytes",
            KernelLimits {
                decode: DecodeLimits {
                    max_block_bytes: 4_096,
                    ..DecodeLimits::default()
                },
                ..KernelLimits::default()
            },
        ),
        (
            "judgment-nodes",
            KernelLimits {
                judgment: JudgmentLimits {
                    max_nodes: 600,
                    ..JudgmentLimits::default()
                },
                ..KernelLimits::default()
            },
        ),
        (
            "proof-depth",
            KernelLimits {
                max_proof_depth: 12,
                ..KernelLimits::default()
            },
        ),
    ];
    for (label, limits) in tight {
        for line in replay(corpus, checked, limits).0 {
            out.push(format!("limits {name} {label} {line}"));
        }
    }
    // Missing blocks, five of each kind chosen evenly from the store: premise
    // certificates, and definitions that replay must decode rather than store
    // again from a `defIntro` step.
    for kind in ["vc.cov.proof#", "vc.cov.def#"] {
        let candidates = checked
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, (_, bytes))| {
                Value::decode(bytes).ok().is_some_and(|value| {
                    matches!(&value, Value::Map(fields)
                        if matches!(fields.get("$type"),
                            Some(Value::String(tag)) if tag.starts_with(kind)))
                })
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let samples = candidates
            .len()
            .min(if kind == "vc.cov.def#" { 25 } else { 5 });
        for sample in 0..samples {
            let missing = candidates[sample * candidates.len() / samples];
            let (mut fresh, _) = session(corpus.foundation, KernelLimits::default());
            for (index, (cid, bytes)) in checked.blocks.iter().enumerate() {
                if index != missing {
                    fresh.insert_block(*cid, bytes.clone()).unwrap();
                }
            }
            for (root, proof) in &checked.roots {
                out.push(format!(
                    "missing {name} {missing} {root} {}",
                    judgment(&fresh.replay(proof))
                ));
            }
        }
    }
    // Tampered and noncanonical bytes are refused before any checking.
    let (mut fresh, _) = session(corpus.foundation, KernelLimits::default());
    for (index, (cid, bytes)) in checked.blocks.iter().enumerate().step_by(97) {
        let mut tampered = bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        let result = fresh.insert_block(*cid, tampered);
        out.push(format!(
            "tampered {name} {index} {}",
            result.map_or_else(|error| format!("err {error}"), |()| "ok".into())
        ));
    }
}

/// Peak resident memory of this process, where the platform reports it.
fn peak_rss() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:").map(|kib| kib.trim().to_owned()))
        })
        .unwrap_or_else(|| "unavailable".into())
}

fn digest(lines: &[String]) -> Cid {
    let bytes = lines.join("\n").into_bytes();
    let fact = Fact::<Blake3>::of(bytes.into());
    (*fact.claim()).into()
}

fn seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn main() {
    let options = options();
    let mut all = Vec::new();
    let mut summary = BTreeMap::new();
    for corpus in corpora() {
        if !options.only.is_empty() && !options.only.iter().any(|name| name == corpus.name) {
            continue;
        }
        let mut lines = Vec::new();
        let (mut checked, total, kernel) = check(&corpus, options.differential, &mut lines);
        let (replayed, cold) = replay(&corpus, &checked, KernelLimits::default());
        lines.extend(
            replayed
                .iter()
                .map(|line| format!("replay {} {line}", corpus.name)),
        );
        let warm = (0..options.trials)
            .map(|_| {
                let (again, time) = replay(&corpus, &checked, KernelLimits::default());
                assert_eq!(again, replayed, "replay outcomes changed between trials");
                time
            })
            .collect::<Vec<_>>();
        let warm = if warm.is_empty() { cold } else { median(warm) };
        let negative_start = lines.len();
        let stride = if options.negative_stride == 0 {
            checked.certificates.len().div_ceil(250)
        } else {
            options.negative_stride
        };
        let started = Instant::now();
        negative(&corpus, &mut checked, stride, &mut lines);
        let negative_time = started.elapsed();
        let rejected = lines[negative_start..]
            .iter()
            .filter(|line| line.contains(" err "))
            .count();
        println!(
            "{:<10} certificates {:>5}  theorems {:>3}  check {:>8.3}s (kernel {:>8.3}s)  \
             replay cold {:>8.3}s warm {:>8.3}s  negative {:>4} ({:>4} rejected) {:>7.3}s  \
             outcomes {}",
            corpus.name,
            checked.certificates.len(),
            checked.roots.len(),
            seconds(total),
            seconds(kernel),
            seconds(cold),
            seconds(warm),
            lines.len() - negative_start,
            rejected,
            seconds(negative_time),
            digest(&lines),
        );
        summary.insert(corpus.name, lines.len());
        all.extend(lines);
    }
    println!(
        "all        outcomes {} digest {}  peak RSS {}",
        all.len(),
        digest(&all),
        peak_rss()
    );
    if let Some(path) = options.outcomes {
        let mut file = std::fs::File::create(path).unwrap();
        for line in &all {
            writeln!(file, "{line}").unwrap();
        }
    }
}
