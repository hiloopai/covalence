//! The domain gate 4 acceptance tests: pinned checks, missing data, retention
//! across a head move and domain close, a fresh-process replay, and checker
//! promotion.

mod common;

use std::collections::HashSet;
use std::process::Command;
use std::sync::Arc;

use common::*;
use covalence_app_prover::{
    Authority, Certificate, Checker, Error, Head, Outcome, Promotion, Proof, Text, Upgrade,
    certify, check, closure, promote, put_text, replay,
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{Commit, ObjectIndex};
use covalence_cas_trait::{Cas, Get};
use covalence_lib_cid::{Bdasl, Cid};

#[test]
fn valid_proof_accepted_and_invalid_proof_rejected() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let (_, accepted, deps) = decided(&cas, request(&cas, f.a, proof_id(), f.checker));
    assert!(accepted.accepted);
    assert_eq!(
        accepted.statement.as_deref(),
        Some("|- ( ps -> ( ph -> ph ) )")
    );
    assert_eq!(deps.sources, vec![f.syntax, f.axioms, f.lemmas, f.idi]);
    let objects: Vec<_> = deps.resolved.iter().map(|r| (r.object, r.text)).collect();
    assert_eq!(
        objects,
        vec![
            (proof_id(), f.idi),
            (grammar_id(), f.syntax),
            (lemmas_id(), f.lemmas)
        ]
    );
    for block in [
        f.a, f.checker, f.theory, f.syntax, f.axioms, f.lemmas, f.idi, deps.state,
    ] {
        assert!(deps.blocks.contains(&block), "{block} is a dependency");
    }
    assert!(
        !deps.blocks.contains(&f.idi_bad),
        "an unused text is not a dependency"
    );

    // A correctly hashed but logically wrong proof, at the same commit and at the new head.
    for (commit, object) in [(f.a, bad_id()), (f.b, proof_id())] {
        let (_, rejected, deps) = decided(&cas, request(&cas, commit, object, f.checker));
        assert!(!rejected.accepted);
        assert!(rejected.reason.unwrap().contains("hypothesis mismatch"));
        assert_eq!(deps.sources[3], f.idi_bad);
    }
}

#[test]
fn saved_dependencies_are_complete_and_each_one_is_needed() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let request = request(&cas, f.a, proof_id(), f.checker);
    let (verdict, _, deps) = decided(&cas, request);
    let only = MemoryCas::default().into_dyn();
    for block in deps.blocks.iter().chain([&request]) {
        only.put(cas.get(&(*block).into()).unwrap().unwrap())
            .unwrap();
    }
    let (again, _, _) = decided(&only, request);
    assert_eq!(
        again, verdict,
        "the dependency blocks alone reproduce the verdict"
    );
    for &block in &deps.blocks {
        match check(Faulty::hiding(only.clone(), [block]), request).unwrap() {
            Outcome::Missing { blocks } => assert_eq!(blocks, vec![block]),
            other => panic!("hiding {block} gave {other:?}"),
        }
    }
}

#[test]
fn missing_data_is_reported_apart_from_rejection() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    // Real missing data: a commit that binds a library registered only by hash.
    let wide = request(&cas, f.detached, wide_id(), f.checker);
    assert_eq!(
        check(cas.clone(), wide).unwrap(),
        Outcome::Missing {
            blocks: vec![f.remote]
        }
    );
    // A missing import outranks a wrong proof: the kernel never runs.
    let bad = request(&cas, f.a, bad_id(), f.checker);
    let hidden = Faulty::hiding(cas.clone(), [f.lemmas, f.syntax]);
    assert_eq!(
        check(hidden, bad).unwrap(),
        Outcome::Missing {
            blocks: vec![f.syntax, f.lemmas]
        }
    );
    // The request itself.
    let absent = covalence_lib_dasl::Value::Null.cid().unwrap();
    assert_eq!(
        check(cas.clone(), absent).unwrap(),
        Outcome::Missing {
            blocks: vec![absent]
        }
    );
}

#[test]
fn reader_checks_bytes_and_pins() {
    let cas = MemoryCas::default().into_dyn();
    let f = fixture(&cas);
    let request_a = request(&cas, f.a, proof_id(), f.checker);
    let corrupt: Arc<dyn Cas> = Arc::new(Faulty {
        inner: cas.clone(),
        hidden: HashSet::new(),
        corrupt: HashSet::from([f.lemmas]),
    });
    assert!(matches!(check(corrupt, request_a), Err(Error::Corrupt { cid }) if cid == f.lemmas));

    // Pins that disagree with what the commit binds.
    let mut pins = covalence_app_prover::pin(cas.clone(), f.a, proof_id(), f.checker).unwrap();
    pins.proof = f.idi_bad;
    let stale = pins.store(&*cas).unwrap();
    assert!(matches!(
        check(cas.clone(), stale),
        Err(Error::Mismatch { .. })
    ));
    // A checker this crate does not implement.
    let mut future = Checker::current(f.theory);
    future.code = "covalence-app-prover/metamath-subset/2".into();
    let mut pins = covalence_app_prover::pin(cas.clone(), f.a, proof_id(), f.checker).unwrap();
    pins.checker = future.store(&*cas).unwrap();
    let unsupported = pins.store(&*cas).unwrap();
    assert!(matches!(
        check(cas.clone(), unsupported),
        Err(Error::Unsupported { .. })
    ));
}

/// Runs only as a child of `retained_verdict_survives_head_move_and_domain_close`.
#[test]
fn replay_child() {
    let Ok(dir) = std::env::var("PROVER_REPLAY_DIR") else {
        return;
    };
    let claim = std::env::var("PROVER_REPLAY_CLAIM").unwrap();
    let authority = Authority::open(dir).unwrap();
    let covalence_app_prover::Claim { root, receipt } =
        authority.claim(&claim).unwrap().expect("claim exists");
    let replayed = replay(authority.cas(), root).unwrap();
    println!(
        "REPLAY pid={} reproduced={} root={root} receipt={receipt}",
        std::process::id(),
        replayed.reproduced()
    );
}

fn replay_in_child(dir: &std::path::Path, claim: &str) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "replay_child", "--nocapture", "--test-threads=1"])
        .env("PROVER_REPLAY_DIR", dir)
        .env("PROVER_REPLAY_CLAIM", claim)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn retained_verdict_survives_head_move_and_domain_close() {
    let dir = tempfile::tempdir().unwrap();
    let mut authority = Authority::open(dir.path()).unwrap();
    let cas = authority.cas();
    let f = fixture(&cas);
    assert_eq!(
        authority.install("checker", f.checker).unwrap().generation,
        1
    );
    assert_eq!(authority.publish("library", 0, f.a).unwrap(), 1);
    assert!(matches!(
        authority.publish("library", 0, f.detached),
        Err(Error::Missing { blocks }) if blocks == vec![f.remote]
    ));

    let job = authority.domain("job 1: idi at A").unwrap();
    let r1 = request(&cas, f.a, proof_id(), f.checker);
    let (v1, verdict, _) = decided(&cas, r1);
    assert!(verdict.accepted);
    authority.hold(job, r1).unwrap();
    authority.hold(job, v1).unwrap();
    let (receipt_cid, receipt) = authority.retain("verdict/idi@A", v1).unwrap();
    assert_eq!(receipt.root, v1);
    assert_eq!(receipt.durability.scope, "single-host");
    assert_eq!(receipt.durability.journal_mode, "wal");
    assert_eq!(receipt.durability.synchronous, "full");
    assert!(receipt.durability.log_frames > 0);
    assert_eq!(
        receipt.durability.log_frames,
        receipt.durability.checkpointed_frames
    );
    assert_eq!((receipt.blocks, receipt.bytes), closure(&*cas, v1).unwrap());
    assert_eq!(
        authority.retain("verdict/idi@A", v1).unwrap().0,
        receipt_cid
    );

    let job2 = authority.domain("job 2: broken copy at A").unwrap();
    let r2 = request(&cas, f.a, bad_id(), f.checker);
    let (v2, verdict2, _) = decided(&cas, r2);
    assert!(!verdict2.accepted);
    authority.hold(job2, v2).unwrap();

    // Move the live head to B, which does not reach A; a stale writer loses.
    assert_eq!(authority.publish("library", 1, f.b).unwrap(), 2);
    assert!(matches!(
        authority.publish("library", 1, f.a),
        Err(Error::Stale { current: 2, .. })
    ));
    let head = authority.head("library").unwrap().unwrap();
    let (_, live, _) = decided(&cas, request(&cas, head.target, proof_id(), f.checker));
    assert!(!live.accepted, "the new head binds the broken proof");

    assert_eq!(authority.close(job).unwrap(), 2);
    assert_eq!(authority.close(job2).unwrap(), 1);
    assert!(matches!(authority.close(job), Err(Error::Closed { .. })));
    assert!(matches!(authority.collect(), Err(Error::Busy)));
    drop(cas);
    let collected = authority.collect().unwrap();
    assert!(collected.after.0 < collected.before.0);
    let cas = authority.cas();
    assert!(
        cas.get(&v2.into()).unwrap().is_none(),
        "the unretained verdict was reclaimed"
    );
    assert!(cas.get(&v1.into()).unwrap().is_some());
    drop(cas);
    drop(authority);

    let out = replay_in_child(dir.path(), "verdict/idi@A");
    assert!(out.contains("reproduced=true"), "{out}");
    assert!(!out.contains(&format!("pid={} ", std::process::id())));

    // The retained closure alone, copied to an empty store, also reproduces it.
    let authority = Authority::open(dir.path()).unwrap();
    let isolated = MemoryCas::default().into_dyn();
    covalence_cas_vfs::closure::copy(&*authority.cas(), &*isolated, [receipt_cid]).unwrap();
    assert!(replay(isolated, v1).unwrap().reproduced());
}

#[test]
fn unretained_check_reports_missing_after_collection() {
    let dir = tempfile::tempdir().unwrap();
    let mut authority = Authority::open(dir.path()).unwrap();
    let cas = authority.cas();
    let f = fixture(&cas);
    authority.install("checker", f.checker).unwrap();
    authority.publish("library", 0, f.a).unwrap();
    let job = authority.domain("job").unwrap();
    let r1 = request(&cas, f.a, proof_id(), f.checker);
    let bytes = cas.get(&r1.into()).unwrap().unwrap();
    let (v1, _, _) = decided(&cas, r1);
    authority.hold(job, v1).unwrap();
    authority.publish("library", 1, f.b).unwrap();
    authority.close(job).unwrap();
    drop(cas);
    authority.collect().unwrap();
    let cas = authority.cas();
    // The client still has its request bytes; the data it pinned is gone.
    cas.put(bytes).unwrap();
    assert_eq!(
        check(cas, r1).unwrap(),
        Outcome::Missing {
            blocks: vec![f.idi, f.a]
        }
    );
}

fn certificate(
    cas: &Arc<dyn Cas>,
    before: Cid<Bdasl>,
    after: Cid<Bdasl>,
    proofs: &[u8],
) -> Cid<Bdasl> {
    Certificate {
        upgrade: Upgrade { before, after }.cid().unwrap(),
        proofs: put_text(&**cas, proofs).unwrap(),
    }
    .store(&**cas)
    .unwrap()
}

#[test]
fn checker_edit_needs_a_certificate_for_the_exact_manifests() {
    let dir = tempfile::tempdir().unwrap();
    let authority = Authority::open(dir.path()).unwrap();
    let cas = authority.cas();
    let f = fixture(&cas);
    let head = authority.install("checker", f.checker).unwrap();
    let manifest = |axioms: &[u8], name: &str| {
        Checker::current(theory(&cas, name, axioms))
            .store(&*cas)
            .unwrap()
    };
    let syl = manifest(SYL_AXIOMS, "hilbert-implication+syl");
    let syl_other = manifest(SYL_AXIOMS, "hilbert-implication+syl (other build)");
    let other_base = manifest(AXIOMS, "hilbert-implication (other epoch)");
    let any = manifest(ANY_AXIOMS, "hilbert-implication+any");
    let mut code = Checker::current(theory(&cas, "hilbert-implication+syl", SYL_AXIOMS));
    code.code = "covalence-app-prover/metamath-subset/2".into();
    let code = code.store(&*cas).unwrap();

    let attempt = |candidate, cert| promote(&authority, "checker", head, candidate, cert).unwrap();
    let unrelated = certificate(&cas, f.checker, syl_other, SYL_CERT);
    assert!(matches!(attempt(syl, unrelated), Promotion::Unbound { .. }));
    let other = certificate(&cas, other_base, syl, SYL_CERT);
    assert!(matches!(attempt(syl, other), Promotion::Unbound { .. }));
    let hashed_invalid = certificate(&cas, f.checker, syl, SYL_CERT_BAD);
    match attempt(syl, hashed_invalid) {
        Promotion::Rejected { reason } => {
            assert!(reason.contains("hypothesis mismatch"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
    let hostile = certificate(&cas, f.checker, any, ANY_CERT);
    assert!(matches!(attempt(any, hostile), Promotion::Rejected { .. }));
    let code_edit = certificate(&cas, f.checker, code, SYL_CERT);
    assert!(matches!(
        attempt(code, code_edit),
        Promotion::Unsupported { .. }
    ));
    let lost = Certificate {
        upgrade: Upgrade {
            before: f.checker,
            after: syl,
        }
        .cid()
        .unwrap(),
        proofs: Cid::<Bdasl>::of(
            covalence_lib_cid::Codec::Raw,
            covalence_lib_cid::HashFn::Blake3,
            b"never stored",
        ),
    }
    .store(&*cas)
    .unwrap();
    assert!(matches!(attempt(syl, lost), Promotion::Missing { .. }));
    // A caller cannot present a head the authority does not hold: a hostile
    // theory "certified" by itself is refused before any work.
    let forged = Head {
        target: any,
        generation: head.generation,
    };
    let self_certified = certificate(&cas, any, any, b"$( no proofs $)");
    assert!(matches!(
        promote(&authority, "checker", forged, any, self_certified).unwrap(),
        Promotion::Stale { current: 1 }
    ));
    assert_eq!(
        authority.head("checker").unwrap().unwrap(),
        head,
        "no refusal moved the ref"
    );

    // Two edits certified against the same head: the first to apply wins,
    // the other is `Moved` and leaves no promotion claim behind.
    let valid = certificate(&cas, f.checker, syl, SYL_CERT);
    let valid_other = certificate(&cas, f.checker, syl_other, SYL_CERT);
    let first = certify(&authority, "checker", head, syl, valid)
        .unwrap()
        .unwrap();
    let second = certify(&authority, "checker", head, syl_other, valid_other)
        .unwrap()
        .unwrap();
    let Promotion::Promoted {
        generation, record, ..
    } = first.apply(&authority).unwrap()
    else {
        panic!("a valid certificate promotes");
    };
    assert_eq!(generation, 2);
    assert_eq!(
        second.apply(&authority).unwrap(),
        Promotion::Moved { current: 2 }
    );
    let lost = Upgrade {
        before: f.checker,
        after: syl_other,
    };
    assert_eq!(
        authority
            .claim(&format!("promotion/{}", lost.cid().unwrap()))
            .unwrap(),
        None,
        "no evidence for a promotion that did not happen"
    );
    let upgrade = Upgrade {
        before: f.checker,
        after: syl,
    };
    let claim = authority
        .claim(&format!("promotion/{}", upgrade.cid().unwrap()))
        .unwrap()
        .unwrap();
    assert_eq!(claim.root, record);
    // An edit presented with the old head is stale before anything is read.
    assert_eq!(
        attempt(syl_other, valid_other),
        Promotion::Stale { current: 2 }
    );

    // The promoted checker accepts a proof that uses the new axiom directly;
    // the old one does not know the label.
    let text = b"a1syl $p |- ( ph -> ( ch -> ( ps -> ph ) ) ) $=\n  wph wps wph wi wch wps wph wi wi wph wps ax-1 wps wph wi wch ax-1 ax-syl $.\n";
    let state = ObjectIndex::empty(cas.clone())
        .unwrap()
        .put(
            grammar_id(),
            &Text {
                syntax: true,
                text: f.syntax,
            }
            .value(),
        )
        .unwrap()
        .put(
            proof_id(),
            &Proof {
                text: put_text(&*cas, text).unwrap(),
                target: "a1syl".into(),
                syntax: grammar_id(),
                imports: vec![],
            }
            .value(),
        )
        .unwrap();
    let uses_syl = Commit {
        state: state.root(),
        parents: vec![],
        metadata: covalence_lib_dasl::Value::Null,
    }
    .store(&*cas)
    .unwrap();
    let (_, new, _) = decided(&cas, request(&cas, uses_syl, proof_id(), syl));
    assert!(new.accepted);
    let (_, old, _) = decided(&cas, request(&cas, uses_syl, proof_id(), f.checker));
    assert!(old.reason.unwrap().contains("ax-syl is not"));
}

#[test]
fn checker_ref_has_one_writer() {
    let dir = tempfile::tempdir().unwrap();
    let authority = Authority::open(dir.path()).unwrap();
    let cas = authority.cas();
    let f = fixture(&cas);
    let syl = Checker::current(theory(&cas, "hilbert-implication+syl", SYL_AXIOMS))
        .store(&*cas)
        .unwrap();
    assert!(
        matches!(
            authority.install("checker", f.a),
            Err(Error::Invalid { .. })
        ),
        "a commit is not a checker manifest"
    );
    let head = authority.install("checker", f.checker).unwrap();
    assert_eq!(
        head,
        Head {
            target: f.checker,
            generation: 1
        }
    );
    // Every other write to the checker ref refuses, whatever it expects.
    let refuses = |authority: &Authority| {
        for expected in 0..=3 {
            for target in [f.a, f.checker, syl] {
                assert!(matches!(
                    authority.publish("checker", expected, target),
                    Err(Error::Protected { name }) if name == "checker"
                ));
            }
        }
        assert!(matches!(
            authority.install("checker", syl),
            Err(Error::Stale {
                expected: 0,
                current: 1,
                ..
            })
        ));
        assert_eq!(authority.head("checker").unwrap(), Some(head));
    };
    refuses(&authority);
    drop(cas);
    drop(authority);
    let authority = Authority::open(dir.path()).unwrap();
    refuses(&authority);

    // A data ref never becomes a checker ref, and promotion refuses it.
    let cas = authority.cas();
    let cert = certificate(&cas, f.checker, syl, SYL_CERT);
    authority.publish("library", 0, f.checker).unwrap();
    assert!(matches!(
        authority.install("library", f.checker),
        Err(Error::Stale { current: 1, .. })
    ));
    let library = authority.head("library").unwrap().unwrap();
    assert_eq!(
        promote(&authority, "library", library, syl, cert).unwrap(),
        Promotion::Stale { current: 0 }
    );
    assert_eq!(authority.head("library").unwrap(), Some(library));

    // The certified path moves it, and it stays protected afterwards.
    assert!(matches!(
        promote(&authority, "checker", head, syl, cert).unwrap(),
        Promotion::Promoted { generation: 2, .. }
    ));
    assert!(matches!(
        authority.publish("checker", 2, f.checker),
        Err(Error::Protected { .. })
    ));
}
