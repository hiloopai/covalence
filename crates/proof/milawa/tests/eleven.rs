//! End-to-end: an eleven-level corpus, its worlds, every proof action, and
//! offline replay from witness archives.

use std::collections::BTreeSet;
use std::sync::Arc;

use covalence_cas_car::CarLimits;
use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;
use covalence_proof_milawa::{
    CheckerEpoch, CorpusBuilder, CorpusManifest, DependencyManifest, Event, EventKind, ProofAction,
    ProofActionOutcome, Reader, SyntaxArena, WorldCheckpoint, build_worlds, diff_dependency_cone,
    export_witness_car, replay_from_witness_car, run_proof_action,
};

type Id = Cid<Bdasl>;

const FIXTURE: &str = include_str!("../fixtures/eleven-levels.events");

/// The proof of PROOFP-3-AGREES, stored as its own arena and imported by the
/// level 11 lemma.
const IMPORTED_PROOF: &str = "(TRANSITIVITY (PEQUAL* (PROOFP-3 X) (PROOFP-2 X))
  ((DEFINITION (PEQUAL* (PROOFP-3 X) (IF (QUOTE T) (PROOFP-2 X) (QUOTE NIL))))
   (INSTANTIATION (PEQUAL* (IF (QUOTE T) (PROOFP-2 X) (QUOTE NIL)) (PROOFP-2 X))
     ((AXIOM (PEQUAL* (IF (QUOTE T) Y Z) Y) () IF-TRUE))
     ((Y . (PROOFP-2 X)) (Z . (QUOTE NIL))))))";

struct Fixture {
    corpus: CorpusManifest,
    worlds: Vec<(Id, WorldCheckpoint)>,
    foreign: Id,
    imported: Id,
}

fn read(text: &str, arena: &mut SyntaxArena) -> covalence_proof_milawa::NodeId {
    Reader::new(text).read(arena).unwrap().unwrap()
}

fn build(cas: &Arc<dyn Cas>, text: &str, gas: impl Fn(u8) -> u64) -> Fixture {
    let mut builder = CorpusBuilder::new(cas.clone());
    let mut reader = Reader::new(text);
    let mut arena = SyntaxArena::default();
    while let Some(root) = reader.read(&mut arena).unwrap() {
        builder.push(&Event::new(&arena, root).unwrap()).unwrap();
    }
    let mut proof = SyntaxArena::default();
    let root = read(IMPORTED_PROOF, &mut proof);
    let foreign = proof.store(cas.as_ref(), root).unwrap();
    let mut event = SyntaxArena::default();
    let verify = read(
        "(VERIFY LEMMA-11 (PEQUAL* (PROOFP-3 X) (PROOFP-2 X)))",
        &mut event,
    );
    let (head, args) = event.cons(verify).unwrap();
    let mut items = vec![head];
    items.extend(event.list(args).unwrap());
    items.push(event.intern_import(foreign).unwrap());
    let root = event.intern_list(&items, None).unwrap();
    let imported = builder.push(&Event::new(&event, root).unwrap()).unwrap();
    let corpus = builder.finish().unwrap();
    let worlds = build_worlds(cas.clone(), &corpus, "PROOFP-1", gas).unwrap();
    Fixture {
        corpus,
        worlds,
        foreign,
        imported,
    }
}

fn standard(cas: &Arc<dyn Cas>) -> Fixture {
    build(cas, FIXTURE, |level| {
        CheckerEpoch::GAS_PER_LEVEL * u64::from(level)
    })
}

fn verify_events(cas: &Arc<dyn Cas>, fixture: &Fixture, level: u32) -> Vec<Id> {
    fixture
        .corpus
        .level_events(cas.as_ref(), level)
        .unwrap()
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|&cid| *Event::load(cas.as_ref(), cid).unwrap().kind() == EventKind::Verify)
        .collect()
}

fn dependencies(outcome: &ProofActionOutcome) -> &DependencyManifest {
    match outcome {
        ProofActionOutcome::Accepted { dependencies, .. }
        | ProofActionOutcome::Rejected { dependencies, .. } => dependencies,
        other => panic!("undecided: {other:?}"),
    }
}

#[test]
fn eleven_levels_replay_offline_from_witness_archives() {
    let cas = MemoryCas::default().into_dyn();
    let fixture = standard(&cas);
    assert_eq!(fixture.corpus.levels.len(), 11);
    assert_eq!(fixture.worlds.len(), 11);
    let mut checked = 0;
    for (index, (world, checkpoint)) in fixture.worlds.iter().enumerate() {
        assert_eq!(usize::from(checkpoint.level), index + 1);
        assert_eq!(
            WorldCheckpoint::load(cas.as_ref(), *world).unwrap(),
            *checkpoint
        );
        let epoch = CheckerEpoch::load(cas.as_ref(), checkpoint.checker_cid).unwrap();
        assert_eq!(epoch.builder, format!("PROOFP-{}", index + 1));
        let mut actions: Vec<ProofAction> = verify_events(&cas, &fixture, index as u32 + 1)
            .into_iter()
            .map(|event| ProofAction::Verify { event })
            .collect();
        if let Some((next, _)) = fixture.worlds.get(index + 1) {
            actions.push(ProofAction::Promote { next: *next });
        }
        assert!(!actions.is_empty());
        for action in actions {
            let result = run_proof_action(cas.clone(), *world, &action).unwrap();
            let ProofActionOutcome::Accepted { dependencies, .. } = &result.outcome else {
                panic!("level {} {action:?}: {:?}", index + 1, result.outcome);
            };
            assert_eq!(dependencies.state, *world);
            assert_eq!(dependencies.commit, fixture.corpus.root);
            assert!(dependencies.blocks.contains(&action.target()));
            dependencies.store(cas.as_ref()).unwrap();
            let car = export_witness_car(
                cas.as_ref(),
                &[*world, action.target()],
                dependencies,
                CarLimits::default(),
            )
            .unwrap();
            let replay =
                replay_from_witness_car(&car, *world, &action, CarLimits::default()).unwrap();
            assert!(replay.reproduces(&result), "level {} {action:?}", index + 1);
            assert_eq!(replay.blocks, dependencies.blocks.len());
            checked += 1;
        }
    }
    // Fourteen theorems, the imported one included, and ten promotions.
    assert_eq!(checked, 24);
}

#[test]
fn imports_are_read_through_the_recorder() {
    let cas = MemoryCas::default().into_dyn();
    let fixture = standard(&cas);
    let (world, _) = fixture.worlds[10];
    let action = ProofAction::Verify {
        event: fixture.imported,
    };
    let result = run_proof_action(cas.clone(), world, &action).unwrap();
    assert!(
        dependencies(&result.outcome)
            .blocks
            .contains(&fixture.foreign)
    );
    let hidden = Faulty::store(cas.clone(), Some(fixture.foreign), None);
    assert_eq!(
        run_proof_action(hidden, world, &action).unwrap().outcome,
        ProofActionOutcome::Missing {
            blocks: vec![fixture.foreign]
        }
    );
}

#[test]
fn alpha_equivalent_declarations_share_one_record() {
    let cas = MemoryCas::default().into_dyn();
    let fixture = standard(&cas);
    let get = |level: usize, name: &str| {
        Map::open(cas.clone(), fixture.worlds[level].1.declarations)
            .get(name.as_bytes())
            .unwrap()
            .unwrap()
    };
    assert_eq!(get(0, "ID-A"), get(0, "ID-B"));
    assert_eq!(get(10, "ID-C"), get(0, "ID-A"));
    assert_ne!(get(0, "ID-A"), get(0, "PROOFP-1"));
    assert_eq!(get(3, "PROOFP-3-AGREES"), get(10, "LEMMA-11"));
}

#[test]
fn dependency_cones_follow_redefinitions() {
    let cas = MemoryCas::default().into_dyn();
    let fixture = standard(&cas);
    let world = |n: usize| &fixture.worlds[n - 1].1;
    let cone = diff_dependency_cone(cas.clone(), world(1), world(2)).unwrap();
    let names = |changes: &[covalence_proof_milawa::DeclarationChange]| {
        changes.iter().map(|c| c.name.clone()).collect::<Vec<_>>()
    };
    assert_eq!(names(&cone.added), ["LEMMA-2", "PROOFP-3"]);
    assert_eq!(names(&cone.modified), ["EPOCH-TAG"]);
    assert!(cone.removed.is_empty());
    assert_eq!(
        cone.affected,
        ["EPOCH-TAG", "LEMMA-2", "PROOFP-3", "USES-TAG"]
            .map(String::from)
            .into()
    );
    assert_eq!(
        cone.requires,
        ["EPOCH-TAG", "PROOFP-1", "PROOFP-2", "USES-TAG"]
            .map(String::from)
            .into()
    );
    assert_eq!(
        diff_dependency_cone(cas.clone(), world(4), world(4)).unwrap(),
        Default::default()
    );
    let reverse = diff_dependency_cone(cas.clone(), world(11), world(1)).unwrap();
    assert!(reverse.added.is_empty());
    // LEMMA-2 is about EPOCH-TAG as level 2 binds it; level 3 rebinds
    // EPOCH-TAG, so LEMMA-2 leaves the world there.
    assert_eq!(reverse.removed.len(), 21);
    let dropped = diff_dependency_cone(cas.clone(), world(2), world(3)).unwrap();
    assert_eq!(names(&dropped.removed), ["LEMMA-2"]);
    assert!(reverse.affected.contains("USES-TAG"));
}

#[test]
fn adversarial_actions_never_accept() {
    let cas = MemoryCas::default().into_dyn();
    let fixture = standard(&cas);
    let (w1, _) = fixture.worlds[0];
    let (w2, _) = fixture.worlds[1];
    let (w3, _) = fixture.worlds[2];
    let promote = ProofAction::Promote { next: w2 };

    // A level skip and a foreign event are rejections with dependencies.
    let skip = run_proof_action(cas.clone(), w1, &ProofAction::Promote { next: w3 }).unwrap();
    assert!(
        matches!(skip.outcome, ProofActionOutcome::Rejected { ref reason, .. }
        if reason.contains("successor"))
    );
    let foreign = verify_events(&cas, &fixture, 2)[0];
    let outside = run_proof_action(cas.clone(), w1, &ProofAction::Verify { event: foreign });
    assert!(matches!(
        outside.unwrap().outcome,
        ProofActionOutcome::Rejected { .. }
    ));

    // A successor world with a smuggled axiom is not the corpus's next level.
    let mut forged = fixture.worlds[1].1.clone();
    let mut arena = SyntaxArena::default();
    let root = read("(AXIOM FALSE (PEQUAL* (QUOTE T) (QUOTE NIL)))", &mut arena);
    let axiom = covalence_proof_milawa::declaration(&Event::new(&arena, root).unwrap())
        .unwrap()
        .unwrap()
        .store(cas.as_ref())
        .unwrap();
    forged.declarations = Map::open(cas.clone(), forged.declarations)
        .insert("FALSE".into(), covalence_lib_dasl::Value::Link(axiom))
        .unwrap()
        .root();
    let forged = forged.store(cas.as_ref()).unwrap();
    let result = run_proof_action(cas.clone(), w1, &ProofAction::Promote { next: forged }).unwrap();
    assert!(
        matches!(result.outcome, ProofActionOutcome::Rejected { ref reason, .. }
        if reason.contains("next level"))
    );

    // A wrong certificate is rejected.
    let bad = MemoryCas::default().into_dyn();
    let wrong = build(
        &bad,
        &FIXTURE.replace(
            "(DEFINITION (PEQUAL* (PROOFP-2 X) (PROOFP-1 X)))",
            "(DEFINITION (PEQUAL* (PROOFP-2 X) (PROOFP-2 X)))",
        ),
        |l| CheckerEpoch::GAS_PER_LEVEL * u64::from(l),
    );
    let result = run_proof_action(
        bad.clone(),
        wrong.worlds[0].0,
        &ProofAction::Promote {
            next: wrong.worlds[1].0,
        },
    )
    .unwrap();
    assert!(matches!(
        result.outcome,
        ProofActionOutcome::Rejected { .. }
    ));

    // A flipped byte is corrupt, a hidden block is missing.
    let record = WorldCheckpoint::load(cas.as_ref(), w1).unwrap().checker_cid;
    let flipped = Faulty::store(cas.clone(), None, Some(record));
    assert_eq!(
        run_proof_action(flipped, w1, &promote).unwrap().outcome,
        ProofActionOutcome::Corrupt {
            blocks: vec![record]
        }
    );
    let hidden = Faulty::store(cas.clone(), Some(w2), None);
    assert_eq!(
        run_proof_action(hidden, w1, &promote).unwrap().outcome,
        ProofActionOutcome::Missing { blocks: vec![w2] }
    );

    // A tiny budget runs out.
    let tight = MemoryCas::default().into_dyn();
    let starved = build(&tight, FIXTURE, |_| 40);
    let result = run_proof_action(
        tight,
        starved.worlds[0].0,
        &ProofAction::Promote {
            next: starved.worlds[1].0,
        },
    )
    .unwrap();
    assert!(matches!(
        result.outcome,
        ProofActionOutcome::GasExhausted { limit: 40, used } if used > 40
    ));
}

fn promote_level_1(text: &str) -> ProofActionOutcome {
    let cas = MemoryCas::default().into_dyn();
    let fixture = build(&cas, text, |l| CheckerEpoch::GAS_PER_LEVEL * u64::from(l));
    let action = ProofAction::Promote {
        next: fixture.worlds[1].0,
    };
    run_proof_action(cas, fixture.worlds[0].0, &action)
        .unwrap()
        .outcome
}

#[test]
fn promotion_closes_the_level_and_admits_only_sound_steps() {
    let reason = |outcome: ProofActionOutcome| match outcome {
        ProofActionOutcome::Rejected { reason, .. } => reason,
        other => panic!("expected a rejection: {other:?}"),
    };
    // An unproved theorem cannot carry the certificate.
    let unproved = FIXTURE
        .replace(
            "(SWITCH 2 PROOFP-2",
            "(THEOREM FID (PEQUAL* (PROOFP-2 X) (PROOFP-1 X)))\n(SWITCH 2 PROOFP-2",
        )
        .replace(
            "(DEFINITION (PEQUAL* (PROOFP-2 X) (PROOFP-1 X)))",
            "(THEOREM (PEQUAL* (PROOFP-2 X) (PROOFP-1 X)) () FID)",
        );
    assert!(reason(promote_level_1(&unproved)).contains("theorem FID"));
    // A wrong proof anywhere in the level blocks the switch.
    let wrong = FIXTURE.replace(
        "(EXPANSION (POR* #1# #1#) (#2=(REFLEXIVITY #1#))))",
        "(EXPANSION (POR* #1# #1#) (#2=(REFLEXIVITY (PEQUAL* Y Y)))))",
    );
    assert!(reason(promote_level_1(&wrong)).contains("theorem LEMMA-1-SHARED"));
    // The switch must name a new builder.
    let same = FIXTURE.replace(
        "(SWITCH 2 PROOFP-2\n  (CERTIFY-CHECKER PROOFP-1 PROOFP-2\n    (DEFINITION (PEQUAL* (PROOFP-2 X) (PROOFP-1 X)))))",
        "(SWITCH 2 PROOFP-1 (CERTIFY-CHECKER PROOFP-1 PROOFP-1 (REFLEXIVITY (PEQUAL* (PROOFP-1 X) (PROOFP-1 X)))))",
    );
    assert!(reason(promote_level_1(&same)).contains("new builder"));

    // A theorem about a function a later level rebinds cannot be cited there.
    let cas = MemoryCas::default().into_dyn();
    let stale = FIXTURE
        .replace(
            "(SWITCH 2 PROOFP-2",
            "(VERIFY T1 (PEQUAL* (EPOCH-TAG X) (CONS X (QUOTE 1)))
               (DEFINITION (PEQUAL* (EPOCH-TAG X) (CONS X (QUOTE 1)))))\n(SWITCH 2 PROOFP-2",
        )
        .replace(
            "(DEFUN PROOFP-3 (X)",
            "(VERIFY BAD (PEQUAL* (CONS X (QUOTE 2)) (CONS X (QUOTE 1)))
               (REWRITE (PEQUAL* (CONS X (QUOTE 2)) (CONS X (QUOTE 1)))
                 ((DEFINITION (PEQUAL* (EPOCH-TAG X) (CONS X (QUOTE 2))))
                  (THEOREM (PEQUAL* (EPOCH-TAG X) (CONS X (QUOTE 1))) () T1))))
             (DEFUN PROOFP-3 (X)",
        );
    let fixture = build(&cas, &stale, |l| CheckerEpoch::GAS_PER_LEVEL * u64::from(l));
    let bad = verify_events(&cas, &fixture, 2)
        .into_iter()
        .find(|&cid| Event::load(cas.as_ref(), cid).unwrap().name() == Some("BAD"))
        .unwrap();
    let outcome = run_proof_action(
        cas.clone(),
        fixture.worlds[1].0,
        &ProofAction::Verify { event: bad },
    )
    .unwrap()
    .outcome;
    assert!(reason(outcome).contains("T1 is not a citeable declaration"));
}

#[test]
fn tampered_or_incomplete_witness_archives_do_not_reproduce() {
    let cas = MemoryCas::default().into_dyn();
    let fixture = standard(&cas);
    let (w1, _) = fixture.worlds[0];
    let action = ProofAction::Promote {
        next: fixture.worlds[1].0,
    };
    let result = run_proof_action(cas.clone(), w1, &action).unwrap();
    let deps = dependencies(&result.outcome).clone();
    let car = export_witness_car(cas.as_ref(), &[w1], &deps, CarLimits::default()).unwrap();

    // Flip one byte inside the world record's block.
    let block = cas.get_unchecked(&w1.into()).unwrap().unwrap();
    let at = car
        .windows(block.len())
        .position(|w| w == &block[..])
        .unwrap();
    let mut tampered = car.clone();
    tampered[at + block.len() / 2] ^= 1;
    assert!(replay_from_witness_car(&tampered, w1, &action, CarLimits::default()).is_err());

    // Drop one block: the replay is missing it.
    let dropped = deps.blocks[0];
    let partial = DependencyManifest {
        blocks: deps.blocks[1..].to_vec(),
        ..deps.clone()
    };
    let car = export_witness_car(cas.as_ref(), &[w1], &partial, CarLimits::default()).unwrap();
    let replay = replay_from_witness_car(&car, w1, &action, CarLimits::default()).unwrap();
    assert!(!replay.reproduces(&result));
    assert_eq!(
        replay.result.outcome,
        ProofActionOutcome::Missing {
            blocks: vec![dropped]
        }
    );

    // A bounded export refuses an oversized witness.
    let limits = CarLimits {
        max_blocks: 2,
        ..CarLimits::default()
    };
    assert!(export_witness_car(cas.as_ref(), &[w1], &deps, limits).is_err());
}

/// A store that hides one block and corrupts another.
struct Faulty {
    inner: Arc<dyn Cas>,
    hide: Option<Id>,
    flip: Option<Id>,
}

impl Faulty {
    fn store(inner: Arc<dyn Cas>, hide: Option<Id>, flip: Option<Id>) -> Arc<dyn Cas> {
        Arc::new(Self { inner, hide, flip })
    }
}

impl Get for Faulty {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        let cid = Id::try_from(*key).ok();
        if cid.is_some() && cid == self.hide {
            return Ok(None);
        }
        let found = self.inner.get_unchecked(key)?;
        if cid.is_some() && cid == self.flip {
            return Ok(found.map(|bytes| {
                let mut bytes = bytes.to_vec();
                let last = bytes.len() - 1;
                bytes[last] ^= 1;
                Bytes::from(bytes)
            }));
        }
        Ok(found)
    }
}

impl AsyncGet for Faulty {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Faulty {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for Faulty {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Faulty {}
