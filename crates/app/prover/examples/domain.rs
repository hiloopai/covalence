//! Drive the domain gate 4 scenario one process per step.
//!
//! ```text
//! domain setup DIR
//! domain check DIR (a|b|detached) (proof|bad|wide) JOB [CLAIM]
//! domain advance DIR
//! domain close DIR JOB...
//! domain collect DIR
//! domain replay DIR CLAIM
//! domain isolated DIR CLAIM EMPTY_DIR
//! domain resubmit DIR JOB
//! domain promote DIR
//! domain protect DIR
//! domain exclusive DIR
//! ```
//!
//! `exclusive` starts a second process (`domain hold DIR`) that keeps the
//! authority open while this one tries to collect.
//!
//! Each step prints one JSON object. `DIR/state.json` carries CIDs between
//! steps, so no step after `setup` rewrites fixture blocks.

#[path = "../tests/common/mod.rs"]
mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use common::*;
use covalence_app_prover::{
    Authority, Certificate, Checker, Dependencies, Error, Head, Outcome, Promotion, Receipt,
    Upgrade, certify, check, closure, pin, promote, put_text, replay,
};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, Get};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use serde_json::{Value as Json, json};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn load(dir: &Path) -> Result<Json> {
    Ok(serde_json::from_slice(&fs::read(dir.join("state.json"))?)?)
}

fn save(dir: &Path, state: &Json) -> Result<()> {
    Ok(fs::write(
        dir.join("state.json"),
        serde_json::to_vec_pretty(state)?,
    )?)
}

fn cid(state: &Json, key: &str) -> Result<Cid<Bdasl>> {
    Ok(state[key].as_str().ok_or(format!("no {key}"))?.parse()?)
}

fn deps(d: &Dependencies) -> Json {
    json!({
        "commit": d.commit.to_string(),
        "state": d.state.to_string(),
        "resolved": d.resolved.iter().map(|r| json!({
            "object": r.object.0.to_string(), "record": r.record.to_string(), "text": r.text.to_string(),
        })).collect::<Vec<_>>(),
        "sources": d.sources.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "blocks": d.blocks.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })
}

fn outcome(o: &Outcome) -> Json {
    match o {
        Outcome::Decided {
            cid,
            verdict,
            dependencies,
        } => json!({
            "outcome": if verdict.accepted { "accepted" } else { "rejected" },
            "verdict": cid.to_string(),
            "target": verdict.target,
            "statement": verdict.statement,
            "reason": verdict.reason,
            "checker": verdict.checker.to_string(),
            "dependencies_cid": verdict.dependencies.to_string(),
            "dependencies": deps(dependencies),
            "kernel_invoked": true,
        }),
        Outcome::Missing { blocks } => json!({
            "outcome": "missing",
            "missing": blocks.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "kernel_invoked": false,
        }),
    }
}

fn receipt(cid: Cid<Bdasl>, r: &Receipt) -> Json {
    json!({
        "cid": cid.to_string(), "root": r.root.to_string(), "claim": r.claim,
        "authority": r.authority, "blocks": r.blocks, "bytes": r.bytes,
        "durability": {
            "scope": r.durability.scope, "journal_mode": r.durability.journal_mode,
            "synchronous": r.durability.synchronous, "log_frames": r.durability.log_frames,
            "checkpointed_frames": r.durability.checkpointed_frames,
        },
    })
}

fn setup(dir: &Path) -> Result<Json> {
    let authority = Authority::open(dir)?;
    let cas = authority.cas();
    let f = fixture(&cas);
    let checker = authority.install("checker", f.checker)?.generation;
    let library = authority.publish("library", 0, f.a)?;
    let unpublishable: Vec<String> = match authority.publish("library", 1, f.detached) {
        Err(Error::Missing { blocks }) => blocks.iter().map(ToString::to_string).collect(),
        other => return Err(format!("detached publish: {other:?}").into()),
    };
    let state = json!({
        "authority": authority.id()?, "checker": f.checker.to_string(), "theory": f.theory.to_string(),
        "syntax": f.syntax.to_string(), "axioms": f.axioms.to_string(), "lemmas": f.lemmas.to_string(),
        "idi": f.idi.to_string(), "idi_bad": f.idi_bad.to_string(), "remote": f.remote.to_string(),
        "a": f.a.to_string(), "b": f.b.to_string(), "detached": f.detached.to_string(),
        "jobs": {},
    });
    save(dir, &state)?;
    let mut out = state.clone();
    out["generations"] = json!({"checker": checker, "library": library});
    out["detached_publish_refused_missing"] = json!(unpublishable);
    Ok(out)
}

fn check_step(
    dir: &Path,
    commit: &str,
    object: &str,
    job: &str,
    claim: Option<&str>,
) -> Result<Json> {
    let mut state = load(dir)?;
    let authority = Authority::open(dir)?;
    let cas = authority.cas();
    let commit_cid = cid(&state, commit)?;
    let object_id = match object {
        "proof" => proof_id(),
        "bad" => bad_id(),
        "wide" => wide_id(),
        other => return Err(format!("unknown object {other}").into()),
    };
    let domain = authority.domain(job)?;
    let request = pin(cas.clone(), commit_cid, object_id, cid(&state, "checker")?)?.store(&*cas)?;
    fs::write(
        dir.join(format!("{job}.request")),
        cas.get(&request.into())?.ok_or("request")?,
    )?;
    authority.hold(domain, request).or_else(|e| match e {
        Error::Missing { .. } => Ok(()),
        e => Err(e),
    })?;
    let result = check(cas.clone(), request)?;
    let mut out = outcome(&result);
    if let Outcome::Decided { cid: verdict, .. } = &result {
        authority.hold(domain, *verdict)?;
        if let Some(claim) = claim {
            let (rc, r) = authority.retain(claim, *verdict)?;
            out["receipt"] = receipt(rc, &r);
        }
        state["jobs"][job]["verdict"] = json!(verdict.to_string());
    }
    out["job"] = json!(job);
    out["arena"] = json!(domain);
    out["commit"] = json!(commit_cid.to_string());
    out["request"] = json!(request.to_string());
    out["head"] = json!(
        authority
            .head("library")?
            .map(|h| (h.target.to_string(), h.generation))
    );
    state["jobs"][job]["arena"] = json!(domain);
    state["jobs"][job]["request"] = json!(request.to_string());
    save(dir, &state)?;
    Ok(out)
}

fn advance(dir: &Path) -> Result<Json> {
    let state = load(dir)?;
    let authority = Authority::open(dir)?;
    let generation = authority.publish("library", 1, cid(&state, "b")?)?;
    let stale = match authority.publish("library", 1, cid(&state, "a")?) {
        Err(Error::Stale {
            expected, current, ..
        }) => json!({"expected": expected, "current": current}),
        other => return Err(format!("stale writer: {other:?}").into()),
    };
    Ok(
        json!({"head": cid(&state, "b")?.to_string(), "generation": generation, "stale_writer_refused": stale}),
    )
}

fn close(dir: &Path, jobs: &[String]) -> Result<Json> {
    let state = load(dir)?;
    let authority = Authority::open(dir)?;
    let mut released = serde_json::Map::new();
    for job in jobs {
        let domain = state["jobs"][job]["arena"].as_u64().ok_or("arena")?;
        released.insert(job.clone(), json!(authority.close(domain)?));
    }
    Ok(json!({"released_holds": released}))
}

fn collect(dir: &Path) -> Result<Json> {
    let state = load(dir)?;
    let mut authority = Authority::open(dir)?;
    let c = authority.collect()?;
    let cas = authority.cas();
    let mut present = serde_json::Map::new();
    for (job, info) in state["jobs"].as_object().ok_or("jobs")? {
        for key in ["request", "verdict"] {
            if let Some(text) = info[key].as_str() {
                let cid: Cid<Bdasl> = text.parse()?;
                present.insert(
                    format!("{job}.{key}"),
                    json!(cas.get(&cid.into())?.is_some()),
                );
            }
        }
    }
    for key in ["a", "b", "idi", "idi_bad"] {
        present.insert(
            key.into(),
            json!(cas.get(&cid(&state, key)?.into())?.is_some()),
        );
    }
    Ok(json!({
        "roots": c.roots, "before": {"blocks": c.before.0, "bytes": c.before.1},
        "after": {"blocks": c.after.0, "bytes": c.after.1}, "present_after": present,
    }))
}

fn replay_claim(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Result<Json> {
    let replayed = replay(cas, root)?;
    let mut out = outcome(&replayed.outcome);
    out["original"] = json!(root.to_string());
    out["reproduced"] = json!(replayed.reproduced());
    Ok(out)
}

fn replay_step(dir: &Path, claim: &str) -> Result<Json> {
    let authority = Authority::open(dir)?;
    let c = authority.claim(claim)?.ok_or("no such claim")?;
    let r = Receipt::load(&*authority.cas(), c.receipt)?;
    let mut out = replay_claim(authority.cas(), c.root)?;
    out["receipt"] = receipt(c.receipt, &r);
    out["pid"] = json!(std::process::id());
    out["head"] = json!(
        authority
            .head("library")?
            .map(|h| (h.target.to_string(), h.generation))
    );
    Ok(out)
}

fn isolated(dir: &Path, claim: &str, empty: &Path) -> Result<Json> {
    let authority = Authority::open(dir)?;
    let c = authority.claim(claim)?.ok_or("no such claim")?;
    fs::create_dir_all(empty)?;
    let target = SqliteCas::open(empty.join("blocks.sqlite"))?;
    let copied = covalence_cas_vfs::closure::copy(&*authority.cas(), &target, [c.receipt])?;
    drop(authority);
    let target = target.into_dyn();
    let mut out = replay_claim(target.clone(), c.root)?;
    out["copied"] = json!({"blocks": copied.blocks, "bytes": copied.bytes});
    out["closure"] = json!(closure(&*target, c.receipt)?);
    out["pid"] = json!(std::process::id());
    Ok(out)
}

fn resubmit(dir: &Path, job: &str) -> Result<Json> {
    let state = load(dir)?;
    let request: Cid<Bdasl> = state["jobs"][job]["request"]
        .as_str()
        .ok_or("no request")?
        .parse()?;
    let authority = Authority::open(dir)?;
    let cas = authority.cas();
    let stored = cas.put(fs::read(dir.join(format!("{job}.request")))?.into())?;
    if !stored.same_multihash(&request.into()) {
        return Err("the saved request bytes do not match its CID".into());
    }
    let mut out = outcome(&check(cas.clone(), request)?);
    out["request"] = json!(request.to_string());
    Ok(out)
}

fn head_json(head: Option<Head>) -> Json {
    head.map_or(
        Json::Null,
        |h| json!({"target": h.target.to_string(), "generation": h.generation}),
    )
}

fn decision(cas: &Arc<dyn Cas>, promotion: &Promotion) -> Result<(&'static str, Json)> {
    Ok(match promotion {
        Promotion::Promoted {
            generation,
            record,
            receipt: rc,
        } => {
            let r = Receipt::load(&**cas, *rc)?;
            (
                "promoted",
                json!({"generation": generation, "record": record.to_string(), "receipt": receipt(*rc, &r)}),
            )
        }
        Promotion::Missing { blocks } => (
            "missing",
            json!(blocks.iter().map(ToString::to_string).collect::<Vec<_>>()),
        ),
        Promotion::Unbound { expected, found } => (
            "unbound",
            json!({"expected": expected.to_string(), "found": found.to_string()}),
        ),
        Promotion::Unsupported { reason } => ("unsupported", json!(reason)),
        Promotion::Rejected { reason } => ("rejected", json!(reason)),
        Promotion::Stale { current } => ("stale", json!({"current": current})),
        Promotion::Moved { current } => ("moved", json!({"current": current})),
    })
}

fn promote_step(dir: &Path) -> Result<Json> {
    let state = load(dir)?;
    let authority = Authority::open(dir)?;
    let cas = authority.cas();
    let current = cid(&state, "checker")?;
    let head = authority.head("checker")?.ok_or("no checker")?;
    let manifest = |name: &str, axioms: &[u8], code: Option<&str>| -> Result<Cid<Bdasl>> {
        let mut c = Checker::current(theory(&cas, name, axioms));
        if let Some(code) = code {
            c.code = code.into();
        }
        Ok(c.store(&*cas)?)
    };
    let cert = |before, after, proofs: Option<&[u8]>| -> Result<Cid<Bdasl>> {
        let proofs = match proofs {
            Some(text) => put_text(&*cas, text)?,
            None => Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"a certificate never uploaded"),
        };
        Ok(Certificate {
            upgrade: Upgrade { before, after }.cid()?,
            proofs,
        }
        .store(&*cas)?)
    };
    let syl = manifest("hilbert-implication+syl", SYL_AXIOMS, None)?;
    let other_candidate = manifest("hilbert-implication+syl (other build)", SYL_AXIOMS, None)?;
    let other_base = manifest("hilbert-implication (other epoch)", AXIOMS, None)?;
    let any = manifest("hilbert-implication+any", ANY_AXIOMS, None)?;
    let code = manifest(
        "hilbert-implication+syl",
        SYL_AXIOMS,
        Some("covalence-app-prover/metamath-subset/2"),
    )?;
    let mut results = Vec::new();
    let mut record = |name: &str,
                      candidate: Cid<Bdasl>,
                      certificate: Cid<Bdasl>,
                      before: Option<Head>,
                      promotion: &Promotion|
     -> Result<()> {
        let (decision, detail) = decision(&cas, promotion)?;
        results.push(json!({
            "case": name, "candidate": candidate.to_string(), "certificate": certificate.to_string(),
            "decision": decision, "detail": detail,
            "ref_before": head_json(before), "ref_after": head_json(authority.head("checker")?),
        }));
        Ok(())
    };
    // Refusals at the observed head.
    let refusals = [
        (
            "unrelated certificate (bound to another candidate)",
            syl,
            cert(current, other_candidate, Some(SYL_CERT))?,
        ),
        (
            "unrelated certificate (bound to another base)",
            syl,
            cert(other_base, syl, Some(SYL_CERT))?,
        ),
        (
            "correctly hashed invalid proof",
            syl,
            cert(current, syl, Some(SYL_CERT_BAD))?,
        ),
        (
            "hostile axiom |- ph",
            any,
            cert(current, any, Some(ANY_CERT))?,
        ),
        (
            "kernel code edit",
            code,
            cert(current, code, Some(SYL_CERT))?,
        ),
        (
            "certificate text unavailable",
            syl,
            cert(current, syl, None)?,
        ),
    ];
    for (name, candidate, certificate) in refusals {
        let before = authority.head("checker")?;
        let promotion = promote(&authority, "checker", head, candidate, certificate)?;
        record(name, candidate, certificate, before, &promotion)?;
    }
    // Two edits certified against the same head; the second applies after the first.
    let (first_cert, second_cert) = (
        cert(current, syl, Some(SYL_CERT))?,
        cert(current, other_candidate, Some(SYL_CERT))?,
    );
    let refused = |p: Promotion| -> Result<_> { Err(format!("not certified: {p:?}").into()) };
    let first = certify(&authority, "checker", head, syl, first_cert)?.or_else(refused)?;
    let second =
        certify(&authority, "checker", head, other_candidate, second_cert)?.or_else(refused)?;
    let before = authority.head("checker")?;
    let promotion = first.apply(&authority)?;
    record("valid certificate", syl, first_cert, before, &promotion)?;
    let before = authority.head("checker")?;
    let promotion = second.apply(&authority)?;
    record(
        "second certified edit, applied after the first",
        other_candidate,
        second_cert,
        before,
        &promotion,
    )?;
    let lost = Upgrade {
        before: current,
        after: other_candidate,
    }
    .cid()?;
    let lost_claim = authority.claim(&format!("promotion/{lost}"))?.is_some();
    // Presented with the old head: stale, whatever the certificate.
    let stale = [
        (
            "stale head, valid certificate",
            other_candidate,
            second_cert,
        ),
        (
            "stale head, certificate text unavailable",
            syl,
            cert(current, syl, None)?,
        ),
        (
            "stale head, unrelated certificate",
            syl,
            cert(current, other_candidate, Some(SYL_CERT))?,
        ),
        (
            "stale head, invalid proof",
            syl,
            cert(current, syl, Some(SYL_CERT_BAD))?,
        ),
    ];
    for (name, candidate, certificate) in stale {
        let before = authority.head("checker")?;
        let promotion = promote(&authority, "checker", head, candidate, certificate)?;
        record(name, candidate, certificate, before, &promotion)?;
    }
    Ok(json!({
        "observed_head": head_json(Some(head)),
        "cases": results,
        "claim_for_moved_edit": lost_claim,
    }))
}

/// Every public write other than a certified promotion, against the checker ref.
fn protect(dir: &Path) -> Result<Json> {
    let state = load(dir)?;
    let authority = Authority::open(dir)?;
    let before = authority.head("checker")?.ok_or("no checker")?;
    let mut attempts = Vec::new();
    let targets = [
        ("current target", before.target),
        ("installed checker", cid(&state, "checker")?),
        ("commit A", cid(&state, "a")?),
    ];
    for expected in [0, 1, before.generation, before.generation + 1] {
        for (what, target) in targets {
            let result = authority.publish("checker", expected, target);
            attempts.push(json!({
                "call": format!("publish(checker, {expected}, {what})"),
                "error": result.as_ref().err().map(ToString::to_string),
                "refused_as_expected": matches!(result, Err(Error::Protected { .. })),
            }));
        }
    }
    for (what, target) in targets {
        let result = authority.install("checker", target);
        attempts.push(json!({
            "call": format!("install(checker, {what})"),
            "error": result.as_ref().err().map(ToString::to_string),
            "refused_as_expected": matches!(result, Err(Error::Stale { expected: 0, .. })),
        }));
    }
    Ok(json!({
        "pid": std::process::id(),
        "ref_before": head_json(Some(before)),
        "ref_after": head_json(authority.head("checker")?),
        "attempts": attempts,
    }))
}

/// A second process: hold the authority open, retain a claim, wait for EOF.
fn hold(dir: &Path) -> Result<Json> {
    let authority = Authority::open(dir)?;
    let root = put_text(&*authority.cas(), b"retained by a second process\n")?;
    let (rc, _) = authority.retain("held/1", root)?;
    println!("HELD {root} {rc}");
    std::io::Write::flush(&mut std::io::stdout())?;
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink())?;
    Ok(json!({"pid": std::process::id(), "root": root.to_string(), "receipt": rc.to_string()}))
}

/// Collection while a second process holds the authority, then after it exits.
fn exclusive(dir: &Path) -> Result<Json> {
    use std::io::BufRead;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .arg("hold")
        .arg(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut lines = std::io::BufReader::new(child.stdout.take().ok_or("stdout")?).lines();
    let held = lines.next().ok_or("the holder exited")??;
    let mut authority = Authority::open(dir)?;
    let while_held = match authority.collect() {
        Err(Error::Busy) => "busy".to_string(),
        other => format!("{other:?}"),
    };
    let staging_left = dir.join("blocks.next.sqlite").exists();
    drop(child.stdin.take());
    let status = child.wait()?;
    let rest: Vec<String> = lines.collect::<std::io::Result<_>>()?;
    let after = authority.collect()?;
    let claim = authority.claim("held/1")?.ok_or("held/1 was not claimed")?;
    let cas = authority.cas();
    let r = Receipt::load(&*cas, claim.receipt)?;
    Ok(json!({
        "holder": {"pid": child.id(), "said": held, "exit": status.code(), "output": rest},
        "collector_pid": std::process::id(),
        "collect_while_held": while_held,
        "staging_left_while_held": staging_left,
        "collect_after_exit": {"roots": after.roots, "before": after.before.0, "after": after.after.0},
        "claim_after": {
            "root": claim.root.to_string(),
            "root_present": cas.get(&claim.root.into())?.is_some(),
            "closure": closure(&*cas, claim.receipt)?,
            "receipt": receipt(claim.receipt, &r),
        },
    }))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = Path::new(args.get(1).ok_or("usage: domain STEP DIR ...")?);
    let out = match (args[0].as_str(), &args[2..]) {
        ("setup", []) => setup(dir)?,
        ("check", [commit, object, job]) => check_step(dir, commit, object, job, None)?,
        ("check", [commit, object, job, claim]) => {
            check_step(dir, commit, object, job, Some(claim))?
        }
        ("advance", []) => advance(dir)?,
        ("close", jobs) => close(dir, jobs)?,
        ("collect", []) => collect(dir)?,
        ("replay", [claim]) => replay_step(dir, claim)?,
        ("isolated", [claim, empty]) => isolated(dir, claim, Path::new(empty))?,
        ("resubmit", [job]) => resubmit(dir, job)?,
        ("promote", []) => promote_step(dir)?,
        ("protect", []) => protect(dir)?,
        ("hold", []) => hold(dir)?,
        ("exclusive", []) => exclusive(dir)?,
        _ => return Err("unknown step or arguments".into()),
    };
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}
