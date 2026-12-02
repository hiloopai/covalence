//! Certified Milawa epoch promotion against a SQLite-backed authority: ten
//! promotions from level 1 to 11, and every refusal leaving the checker ref
//! where it was.

use std::path::Path;
use std::sync::Arc;

use covalence_app_prover::{
    Authority, Checker, Dependencies, EpochCertificate, EpochPromotion, EpochRefusal, Error, Head,
    Promotion, Receipt, Upgrade, Verdict, certify_milawa_epoch, promote_milawa_epoch,
};
use covalence_cas_car::CarLimits;
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Get};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_proof_milawa::{
    CheckerEpoch, CorpusBuilder, Event, ProofAction, ProofActionOutcome, Reader, SyntaxArena,
    WorldCheckpoint, build_worlds, export_witness_car, replay_from_witness_car, run_proof_action,
};

type Id = Cid<Bdasl>;

const FIXTURE: &str = include_str!("../../../proof/milawa/fixtures/eleven-levels.events");
const REF: &str = "milawa";

/// The level 11 lemma's proof, kept in its own arena and imported by CID.
const IMPORTED_PROOF: &str = "(TRANSITIVITY (PEQUAL* (PROOFP-3 X) (PROOFP-2 X))
  ((DEFINITION (PEQUAL* (PROOFP-3 X) (IF (QUOTE T) (PROOFP-2 X) (QUOTE NIL))))
   (INSTANTIATION (PEQUAL* (IF (QUOTE T) (PROOFP-2 X) (QUOTE NIL)) (PROOFP-2 X))
     ((AXIOM (PEQUAL* (IF (QUOTE T) Y Z) Y) () IF-TRUE))
     ((Y . (PROOFP-2 X)) (Z . (QUOTE NIL))))))";

struct Setup {
    authority: Authority,
    worlds: Vec<(Id, WorldCheckpoint)>,
    manifests: Vec<Id>,
    head: Head,
}

/// Build the corpus and worlds in memory, copy every block except `omit`
/// into a new authority, store the epoch manifests and install level 1.
fn setup(
    dir: &Path,
    text: &str,
    gas: u64,
    omit: impl Fn(&[(Id, WorldCheckpoint)]) -> Option<Id>,
) -> Setup {
    let memory = Arc::new(MemoryCas::default());
    let cas: Arc<dyn Cas> = memory.clone();
    let mut builder = CorpusBuilder::new(cas.clone());
    let mut reader = Reader::new(text);
    let mut arena = SyntaxArena::default();
    while let Some(root) = reader.read(&mut arena).unwrap() {
        builder.push(&Event::new(&arena, root).unwrap()).unwrap();
    }
    let mut proof = SyntaxArena::default();
    let root = Reader::new(IMPORTED_PROOF)
        .read(&mut proof)
        .unwrap()
        .unwrap();
    let foreign = proof.store(cas.as_ref(), root).unwrap();
    let mut event = SyntaxArena::default();
    let verify = Reader::new("(VERIFY LEMMA-11 (PEQUAL* (PROOFP-3 X) (PROOFP-2 X)))")
        .read(&mut event)
        .unwrap()
        .unwrap();
    let mut items = event.list(verify).unwrap();
    items.push(event.intern_import(foreign).unwrap());
    let root = event.intern_list(&items, None).unwrap();
    builder.push(&Event::new(&event, root).unwrap()).unwrap();
    let corpus = builder.finish().unwrap();
    let worlds = build_worlds(cas.clone(), &corpus, "PROOFP-1", |level| {
        gas * u64::from(level)
    })
    .unwrap();
    let skip = omit(&worlds);

    let authority = Authority::open(dir).unwrap();
    let store = authority.cas();
    for fact in memory.facts() {
        let cid: Id = (*fact.claim()).into();
        if skip.is_none_or(|skip| skip.digest() != cid.digest()) {
            store.put(fact.bytes().clone()).unwrap();
        }
    }
    let manifests: Vec<Id> = worlds
        .iter()
        .map(|(cid, world)| {
            Checker::milawa(world.checker_cid, *cid)
                .store(store.as_ref())
                .unwrap()
        })
        .collect();
    let head = authority.install(REF, manifests[0]).unwrap();
    Setup {
        authority,
        worlds,
        manifests,
        head,
    }
}

fn standard(dir: &Path) -> Setup {
    setup(dir, FIXTURE, CheckerEpoch::GAS_PER_LEVEL, |_| None)
}

/// The certificate for moving from `from` to manifest `to`, opened by `switch`.
fn certificate(cas: &dyn Cas, from: Id, to: Id, switch: Id) -> Id {
    let upgrade = Upgrade {
        before: from,
        after: to,
    };
    EpochCertificate {
        upgrade: upgrade.cid().unwrap(),
        switch,
    }
    .store(cas)
    .unwrap()
}

fn field(cas: &dyn Cas, record: Id, name: &str) -> Value {
    let bytes = cas.get(&record.into()).unwrap().unwrap();
    let Value::Map(mut fields) = Value::decode(&bytes).unwrap() else {
        panic!("not a record")
    };
    fields.remove(name).unwrap()
}

#[test]
fn ten_certified_promotions_move_the_checker_from_level_1_to_11() {
    let dir = tempfile::tempdir().unwrap();
    let Setup {
        authority,
        worlds,
        manifests,
        mut head,
    } = standard(dir.path());
    let cas = authority.cas();
    for n in 0..10 {
        let next = &worlds[n + 1];
        let switch = next.1.promotion.unwrap();
        let cert = certificate(cas.as_ref(), head.target, manifests[n + 1], switch);
        let upgrade = Upgrade {
            before: head.target,
            after: manifests[n + 1],
        }
        .cid()
        .unwrap();
        let EpochPromotion::Applied(Promotion::Promoted {
            generation,
            record,
            receipt,
        }) = promote_milawa_epoch(&authority, REF, head, manifests[n + 1], cert).unwrap()
        else {
            panic!("promotion to level {} refused", n + 2);
        };
        assert_eq!(generation, n as u64 + 2);

        // The durable receipt retains the promotion record under its claim.
        let claim = authority
            .claim(&format!("promotion/{upgrade}"))
            .unwrap()
            .unwrap();
        assert_eq!((claim.root, claim.receipt), (record, receipt));
        let receipt = Receipt::load(cas.as_ref(), receipt).unwrap();
        assert_eq!(receipt.root, record);
        assert_eq!(receipt.durability.synchronous, "full");

        // The verdict accepts, and its dependencies are the witness closure.
        let Value::Link(verdict) = field(cas.as_ref(), record, "verdict") else {
            panic!("no verdict link")
        };
        let verdict = Verdict::load(cas.as_ref(), verdict).unwrap();
        assert!(verdict.accepted);
        assert_eq!(verdict.checker, head.target);
        assert_eq!(
            verdict.statement.as_deref(),
            Some(format!("(PEQUAL* (PROOFP-{} X) (PROOFP-{} X))", n + 2, n + 1).as_str())
        );
        let deps = Dependencies::load(cas.as_ref(), verdict.dependencies).unwrap();
        assert_eq!(deps.state, worlds[n].0);

        // The witness archive alone reproduces the same outcome and record.
        let action = ProofAction::Promote { next: next.0 };
        let result = run_proof_action(cas.clone(), worlds[n].0, &action).unwrap();
        let ProofActionOutcome::Accepted { dependencies, .. } = &result.outcome else {
            panic!("not accepted");
        };
        assert_eq!(dependencies.cid().unwrap(), verdict.dependencies);
        assert_eq!(dependencies.blocks, deps.blocks);
        let car = export_witness_car(
            cas.as_ref(),
            &[worlds[n].0, next.0],
            dependencies,
            CarLimits::default(),
        )
        .unwrap();
        let replay =
            replay_from_witness_car(&car, worlds[n].0, &action, CarLimits::default()).unwrap();
        assert!(replay.reproduces(&result));
        let mut tampered = car.clone();
        let block = cas.get(&worlds[n].0.into()).unwrap().unwrap();
        let at = car
            .windows(block.len())
            .position(|w| w == &block[..])
            .unwrap();
        tampered[at + 1] ^= 0x40;
        assert!(
            replay_from_witness_car(&tampered, worlds[n].0, &action, CarLimits::default()).is_err()
        );

        head = authority.head(REF).unwrap().unwrap();
        assert_eq!(head.target, manifests[n + 1]);
    }
    assert_eq!(head.generation, 11);
    let level = Checker::load(cas.as_ref(), head.target).unwrap();
    assert_eq!(level.state, Some(worlds[10].0));
    assert_eq!(
        CheckerEpoch::load(cas.as_ref(), level.theory)
            .unwrap()
            .level,
        11
    );

    // Data writes cannot move it, and the move survives reopening.
    assert!(matches!(
        authority.publish(REF, 11, manifests[0]),
        Err(Error::Protected { .. })
    ));
    drop(cas);
    drop(authority);
    let reopened = Authority::open(dir.path()).unwrap();
    assert_eq!(reopened.head(REF).unwrap(), Some(head));
}

/// Attempt one promotion and check the ref did not move.
fn refused(setup: &Setup, candidate: Id, cert: Id, head: Head) -> EpochRefusal {
    let outcome = certify_milawa_epoch(&setup.authority, REF, head, candidate, cert).unwrap();
    let Err(refusal) = outcome else {
        panic!("certified unexpectedly");
    };
    assert_eq!(setup.authority.head(REF).unwrap(), Some(setup.head));
    refusal
}

#[test]
fn checker_moves_only_by_certified_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let s = standard(dir.path());
    let cas = s.authority.cas();
    let switch = |n: usize| s.worlds[n].1.promotion.unwrap();

    // A level skip, E1 -> E3.
    let skip = certificate(cas.as_ref(), s.head.target, s.manifests[2], switch(2));
    assert!(matches!(
        refused(&s, s.manifests[2], skip, s.head),
        EpochRefusal::Unsupported { .. }
    ));
    // A certificate for an upgrade from another checker.
    let wrong_from = certificate(cas.as_ref(), s.manifests[1], s.manifests[1], switch(1));
    assert!(matches!(
        refused(&s, s.manifests[1], wrong_from, s.head),
        EpochRefusal::Unbound { .. }
    ));
    // A certificate pinning another switch.
    let other = certificate(cas.as_ref(), s.head.target, s.manifests[1], switch(3));
    assert!(matches!(
        refused(&s, s.manifests[1], other, s.head),
        EpochRefusal::Unsupported { .. }
    ));
    // A stale head reads nothing.
    let good = certificate(cas.as_ref(), s.head.target, s.manifests[1], switch(1));
    let stale = Head {
        generation: 2,
        ..s.head
    };
    assert_eq!(
        refused(&s, s.manifests[1], good, stale),
        EpochRefusal::Stale { current: 1 }
    );
    assert!(s.authority.claim("promotion/").unwrap().is_none());

    // The genuine certificate still promotes afterwards.
    assert!(matches!(
        promote_milawa_epoch(&s.authority, REF, s.head, s.manifests[1], good).unwrap(),
        EpochPromotion::Applied(Promotion::Promoted { generation: 2, .. })
    ));
}

#[test]
fn a_false_certificate_is_rejected_with_a_stored_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let text = FIXTURE.replace(
        "(DEFINITION (PEQUAL* (PROOFP-2 X) (PROOFP-1 X)))",
        "(DEFINITION (PEQUAL* (PROOFP-2 X) (PROOFP-2 X)))",
    );
    let s = setup(dir.path(), &text, CheckerEpoch::GAS_PER_LEVEL, |_| None);
    let cas = s.authority.cas();
    let cert = certificate(
        cas.as_ref(),
        s.head.target,
        s.manifests[1],
        s.worlds[1].1.promotion.unwrap(),
    );
    let EpochRefusal::Rejected { reason, verdict } = refused(&s, s.manifests[1], cert, s.head)
    else {
        panic!("expected a rejection");
    };
    assert!(reason.contains("DEFINITION"));
    let verdict = Verdict::load(cas.as_ref(), verdict).unwrap();
    assert!(!verdict.accepted);
    assert_eq!(verdict.reason.as_deref(), Some(reason.as_str()));
    assert!(
        !Dependencies::load(cas.as_ref(), verdict.dependencies)
            .unwrap()
            .blocks
            .is_empty()
    );
}

#[test]
fn missing_corrupt_and_exhausted_runs_decide_nothing() {
    // The candidate's world is absent.
    let dir = tempfile::tempdir().unwrap();
    let s = setup(dir.path(), FIXTURE, CheckerEpoch::GAS_PER_LEVEL, |w| {
        Some(w[1].0)
    });
    let cas = s.authority.cas();
    let cert = certificate(
        cas.as_ref(),
        s.head.target,
        s.manifests[1],
        s.worlds[1].1.promotion.unwrap(),
    );
    assert_eq!(
        refused(&s, s.manifests[1], cert, s.head),
        EpochRefusal::Missing {
            blocks: vec![s.worlds[1].0]
        }
    );

    // A declaration the proof reads has a flipped byte on disk.
    let dir = tempfile::tempdir().unwrap();
    let s = standard(dir.path());
    let cas = s.authority.cas();
    let world = &s.worlds[0].1;
    let decl = covalence_cas_prolly::Map::open(cas.clone(), world.declarations)
        .get(b"PROOFP-2")
        .unwrap()
        .unwrap();
    let Value::Link(decl) = decl else {
        panic!("not a link")
    };
    let mut bytes = cas.get(&decl.into()).unwrap().unwrap().to_vec();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let db = covalence_lib_sqlite::Connection::open(dir.path().join("blocks.sqlite")).unwrap();
    db.execute(
        "UPDATE blobs SET data = ?1 WHERE blobid IN (SELECT blobid FROM hashes WHERE digest = ?2)",
        (&bytes[..], &decl.digest()[..]),
    )
    .unwrap();
    let cert = certificate(
        cas.as_ref(),
        s.head.target,
        s.manifests[1],
        s.worlds[1].1.promotion.unwrap(),
    );
    assert_eq!(
        refused(&s, s.manifests[1], cert, s.head),
        EpochRefusal::Corrupt { blocks: vec![decl] }
    );

    // The current epoch's budget is too small.
    let dir = tempfile::tempdir().unwrap();
    let s = setup(dir.path(), FIXTURE, 40, |_| None);
    let cas = s.authority.cas();
    let cert = certificate(
        cas.as_ref(),
        s.head.target,
        s.manifests[1],
        s.worlds[1].1.promotion.unwrap(),
    );
    assert!(matches!(
        refused(&s, s.manifests[1], cert, s.head),
        EpochRefusal::GasExhausted { limit: 40, used } if used > 40
    ));
}
