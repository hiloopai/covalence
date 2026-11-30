use std::{cell::RefCell, collections::BTreeMap, num::NonZeroU64, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{
    ArenaId, Commit, Error, ObjectId, ObjectIndex,
    assembly::{
        AssemblyClaim, AssemblyError, AssemblyProfile, AssemblyRule, ByteVerified, Cardinality,
        ChildProfileRule, ChildSelector, MembershipMode, ObservationEquivalence, ObservationLaw,
        RepeatedMode, RoleSpec, encode_assembly, select_child, verify_children,
        verify_parent_claim,
    },
    citation::{
        AliasCitation, AtCutCitation, BindingOutcome, ConflictKind, EntityRef, PayloadProfile,
        verify_binding, verify_binding_with_value,
    },
    plan::{
        DetachedPlan, DetachedPlanBuilder, PlanError, PlanLimits, PlanSource, PlanUsage,
        StagedBlock,
    },
};
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as StoreError, Get, GetExt, Op, Put, map, ready,
};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use serde_json::{Value as Json, json};

const LIMITS: PlanLimits = PlanLimits {
    max_reads: 5_000,
    max_read_bytes: 1_000_000,
    max_writes: 500,
    max_write_bytes: 100_000,
    max_intermediate_writes: 1_000,
    max_intermediate_bytes: 1_000_000,
    max_index_work: 1_000,
};

type BlockId = Cid<Bdasl>;

fn object(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}

fn arena(n: u8) -> ArenaId {
    ArenaId(O256::from_array([n; 32]))
}

fn raw(bytes: &[u8]) -> BlockId {
    Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes)
}

fn write(cas: &dyn Cas, value: &Value) -> BlockId {
    cas.put(value.encode().unwrap().into()).unwrap();
    value.cid().unwrap()
}

// A caller-owned read adapter can borrow a non-Sync transactional view.
#[derive(Clone, Default)]
struct Local(RefCell<BTreeMap<Vec<u8>, Bytes>>);

impl Get for Local {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        Ok(self.0.borrow().get(&key.to_bytes()).cloned())
    }
}

impl PlanSource for Local {
    fn block_size(&self, key: &Cid) -> Result<Option<u64>, StoreError> {
        Ok(self
            .0
            .borrow()
            .get(&key.to_bytes())
            .map(|bytes| bytes.len() as u64))
    }
}

// The in-memory fixture already has resident buffers.
struct Resident<'a>(&'a dyn Cas);

impl Get for Resident<'_> {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        self.0.get_unchecked(key)
    }
}

impl PlanSource for Resident<'_> {
    fn block_size(&self, key: &Cid) -> Result<Option<u64>, StoreError> {
        self.0.size_unchecked(key)
    }
}

impl Local {
    fn install(&self, plan: &DetachedPlan) {
        self.0.borrow_mut().extend(
            plan.writes
                .iter()
                .map(|block| (block.cid().to_bytes(), block.bytes().clone())),
        );
    }
}

fn draft(base: &Local, limits: PlanLimits) -> Result<DetachedPlan, PlanError> {
    let mut builder = DetachedPlanBuilder::new(base, None, 0, limits)?;
    let leaf = builder.stage(StagedBlock::new(raw(b"leaf"), Bytes::from_static(b"leaf"))?)?;
    builder.put(object(1), &Value::Integer(1))?;
    builder.put(object(1), &Value::List(vec![Value::Link(leaf)]))?;
    let board = Value::List(vec![Value::Link(leaf), Value::Link(leaf)]);
    builder.stage(StagedBlock::new(
        board.cid().unwrap(),
        board.encode().unwrap().into(),
    )?)?;
    builder.put(
        object(2),
        &Value::List(vec![Value::Link(board.cid().unwrap())]),
    )?;
    builder.attach(arena(1), object(2))?;
    builder.finish(vec![], Value::Null)
}

fn tight(usage: PlanUsage) -> PlanLimits {
    PlanLimits {
        max_reads: usage.reads,
        max_read_bytes: usage.read_bytes,
        max_writes: usage.writes,
        max_write_bytes: usage.write_bytes,
        max_intermediate_writes: usage.intermediate_writes,
        max_intermediate_bytes: usage.intermediate_bytes,
        max_index_work: usage.index_work,
    }
}

#[test]
fn every_plan_budget_and_discard() {
    let base = Local::default();
    let plan = draft(&base, LIMITS).unwrap();
    assert!(base.0.borrow().is_empty());
    assert!(plan.usage.intermediate_writes > plan.usage.writes);
    assert!(plan.usage.intermediate_bytes > plan.usage.write_bytes);
    assert!(
        !plan
            .writes
            .iter()
            .any(|b| b.cid() == Value::Integer(1).cid().unwrap())
    );
    assert!(plan.retained_dependencies.is_empty());
    let exact = tight(plan.usage);
    assert_eq!(draft(&base, exact).unwrap(), plan);
    plan.validate(&base, None, 0, &exact).unwrap();
    for limits in [
        PlanLimits {
            max_reads: exact.max_reads - 1,
            ..exact
        },
        PlanLimits {
            max_read_bytes: exact.max_read_bytes - 1,
            ..exact
        },
        PlanLimits {
            max_writes: exact.max_writes - 1,
            ..exact
        },
        PlanLimits {
            max_write_bytes: exact.max_write_bytes - 1,
            ..exact
        },
        PlanLimits {
            max_intermediate_writes: exact.max_intermediate_writes - 1,
            ..exact
        },
        PlanLimits {
            max_intermediate_bytes: exact.max_intermediate_bytes - 1,
            ..exact
        },
        PlanLimits {
            max_index_work: exact.max_index_work - 1,
            ..exact
        },
    ] {
        assert!(
            matches!(draft(&base, limits), Err(PlanError::Budget)),
            "{limits:?}"
        );
        assert!(matches!(
            plan.validate(&base, None, 0, &limits),
            Err(PlanError::Budget)
        ));
        assert!(base.0.borrow().is_empty());
    }
    let mut duplicate = plan.clone();
    duplicate.writes.insert(0, plan.writes[0].clone());
    assert!(matches!(
        duplicate.validate(&base, None, 0, &LIMITS),
        Err(PlanError::InvalidPlan)
    ));
    let mut reversed = plan.clone();
    reversed.writes.reverse();
    assert!(matches!(
        reversed.validate(&base, None, 0, &LIMITS),
        Err(PlanError::InvalidPlan)
    ));
    let mut builder = DetachedPlanBuilder::new(
        &base,
        None,
        0,
        PlanLimits {
            max_intermediate_writes: 2,
            ..LIMITS
        },
    )
    .unwrap();
    assert!(matches!(
        builder.put(object(1), &Value::Null),
        Err(PlanError::Budget)
    ));
    assert!(matches!(
        builder.finish(vec![], Value::Null),
        Err(PlanError::InvalidPlan)
    ));
    assert!(base.0.borrow().is_empty());
}

fn plan_observation(result: Result<(), PlanError>) -> &'static str {
    match result {
        Ok(()) => "installed",
        Err(PlanError::StaleBase) => "stale_base",
        Err(PlanError::StaleGeneration) => "stale_generation",
        Err(PlanError::InvalidPlan) => "invalid_plan",
        Err(PlanError::Index {
            source: Error::MissingBlock { .. },
        }) => "missing_dependency",
        other => panic!("unexpected admission result {other:?}"),
    }
}

fn replay_admission() -> Json {
    let backing = Local::default();
    let genesis = draft(&backing, LIMITS).unwrap();
    genesis.validate(&backing, None, 0, &LIMITS).unwrap();
    backing.install(&genesis);
    let before = Some(genesis.new_commit);
    let mut builder = DetachedPlanBuilder::new(&backing, before, 3, LIMITS).unwrap();
    let leaf = raw(b"leaf");
    builder
        .stage(StagedBlock::new(leaf, Bytes::from_static(b"leaf")).unwrap())
        .unwrap();
    builder
        .put(
            object(1),
            &Value::List(vec![Value::Link(leaf), Value::Integer(2)]),
        )
        .unwrap();
    builder.bind(object(3), leaf).unwrap();
    let next = builder.finish(vec![], Value::Null).unwrap();
    assert!(next.retained_dependencies.contains(&genesis.new_commit));
    assert!(next.retained_dependencies.contains(&leaf));
    assert!(!next.writes.iter().any(|block| block.cid() == leaf));

    let stale_head = next.validate(&backing, None, 3, &LIMITS);
    let stale_generation = next.validate(&backing, before, 2, &LIMITS);
    let collected = backing.clone();
    collected.0.borrow_mut().remove(&leaf.to_bytes()).unwrap();
    let missing = next.validate(&collected, before, 3, &LIMITS);
    assert!(
        matches!(&missing, Err(PlanError::Index { source: Error::MissingBlock { cid } }) if *cid == leaf)
    );
    let mut omitted = next.clone();
    omitted.retained_dependencies.retain(|cid| *cid != leaf);
    assert!(matches!(
        omitted.validate(&backing, before, 3, &LIMITS),
        Err(PlanError::InvalidPlan)
    ));
    let mut substituted = omitted;
    substituted
        .writes
        .push(StagedBlock::new(leaf, Bytes::from_static(b"leaf")).unwrap());
    substituted
        .writes
        .sort_by_key(|block| block.cid().to_bytes());
    substituted.usage.writes += 1;
    substituted.usage.write_bytes += 4;
    let substituted_missing = substituted.validate(&collected, before, 3, &LIMITS);
    assert!(
        matches!(&substituted_missing, Err(PlanError::Index { source: Error::MissingBlock { cid } }) if *cid == leaf)
    );
    assert!(matches!(
        substituted.validate(&backing, before, 3, &LIMITS),
        Err(PlanError::InvalidPlan)
    ));
    let invalid_genesis = DetachedPlan {
        expected_generation: 1,
        ..genesis.clone()
    };
    let invalid_genesis = invalid_genesis.validate(&backing, None, 1, &LIMITS);
    let invalid_successor = DetachedPlan {
        expected_generation: 0,
        ..next.clone()
    };
    let invalid_successor = invalid_successor.validate(&backing, before, 0, &LIMITS);
    assert!(matches!(
        DetachedPlanBuilder::new(&backing, None, 1, LIMITS),
        Err(PlanError::InvalidPlan)
    ));
    assert!(matches!(
        DetachedPlanBuilder::new(&backing, before, 0, LIMITS),
        Err(PlanError::InvalidPlan)
    ));
    let corrupt = backing.clone();
    corrupt
        .0
        .borrow_mut()
        .insert(leaf.to_bytes(), b"wrong".as_slice().into());
    assert!(matches!(
        next.validate(&corrupt, before, 3, &LIMITS),
        Err(PlanError::Index {
            source: Error::Store {
                source: StoreError::Check { .. }
            }
        })
    ));

    let transaction = backing.clone();
    let intact = next.validate(&transaction, before, 3, &LIMITS);
    assert!(intact.is_ok());
    transaction.install(&next);
    assert!(
        transaction
            .get_unchecked(&next.new_commit.into())
            .unwrap()
            .is_some()
    );
    assert!(
        backing
            .get_unchecked(&next.new_commit.into())
            .unwrap()
            .is_none()
    );
    drop(transaction);

    let intact = next.validate(&backing, before, 3, &LIMITS);
    assert!(intact.is_ok());
    backing.install(&next);
    assert!(backing.get_fact(&next.new_commit.into()).unwrap().is_some());
    json!(
        [
            stale_head,
            stale_generation,
            missing,
            intact,
            invalid_genesis,
            invalid_successor,
            substituted_missing
        ]
        .map(plan_observation)
    )
}

struct Altered {
    source: Arc<dyn Cas>,
    key: BlockId,
    bytes: Option<Bytes>,
}

impl Get for Altered {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        if *key == Cid::from(self.key) {
            Ok(self.bytes.clone())
        } else {
            self.source.get_unchecked(key)
        }
    }
}

impl AsyncGet for Altered {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Altered {
    fn put(&self, _: Bytes) -> Result<Cid, StoreError> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncPut for Altered {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Altered {}

fn profile(tag: &'static str) -> Value {
    map([("$type", Value::String(tag.into()))])
}

fn binding_name(outcome: BindingOutcome) -> &'static str {
    match outcome {
        BindingOutcome::Unbound => "unbound",
        BindingOutcome::PresentNull => "null",
        BindingOutcome::MissingBlock { .. } => "missing",
        BindingOutcome::CorruptBlock { .. } => "corrupt",
        BindingOutcome::UnsupportedProfile { .. } => "unsupported",
        BindingOutcome::Mismatch { .. } => "mismatch",
        BindingOutcome::MalformedRecord { .. } => "malformed",
        BindingOutcome::Verified => "verified",
        other => panic!("unexpected binding outcome {other:?}"),
    }
}

fn replay_binding() -> Json {
    let store = MemoryCas::default().into_dyn();
    let empty = ObjectIndex::empty(store.clone()).unwrap();
    let prior = Commit {
        state: empty.root(),
        parents: vec![],
        metadata: Value::Null,
    }
    .store(&*store)
    .unwrap();
    let other = Commit {
        state: empty.root(),
        parents: vec![],
        metadata: Value::Bool(true),
    }
    .store(&*store)
    .unwrap();
    let base = Resident(&*store);
    let mut builder = DetachedPlanBuilder::new(&base, Some(prior), 5, LIMITS).unwrap();
    let unknown = profile("unknown.v1");
    let malformed = profile("known.v1");
    let valid = map([
        ("$type", Value::String("known.v1".into())),
        ("data", Value::Null),
    ]);
    for (id, value) in [
        (1, &Value::Null),
        (2, &Value::Null),
        (3, &unknown),
        (4, &malformed),
        (5, &valid),
    ] {
        builder.put(object(id), value).unwrap();
    }
    let raw = builder
        .stage(StagedBlock::new(raw(&[0xf6]), [0xf6].as_slice().into()).unwrap())
        .unwrap();
    builder.bind(object(6), raw).unwrap();
    let alias = builder.attach(arena(1), object(1)).unwrap();
    assert_eq!(alias, NonZeroU64::MIN);
    assert_eq!(builder.attach(arena(2), object(2)).unwrap(), alias);
    let plan = builder.finish(vec![other], Value::Null).unwrap();
    plan.validate(&base, Some(prior), 5, &LIMITS).unwrap();
    for block in plan.writes {
        store.put(block.bytes().clone()).unwrap();
    }
    let cut = plan.new_commit;
    let header = Commit::open(&*store, cut).unwrap();
    assert_eq!(header.parents, [prior, other]);
    let reverse = Commit {
        parents: vec![other, prior],
        ..header.clone()
    }
    .store(&*store)
    .unwrap();
    assert_ne!(reverse, cut);
    let entity = EntityRef {
        object: object(1),
        expected_profile: None,
    };
    assert_eq!(EntityRef::from_value(entity.to_value()).unwrap(), entity);
    assert!(EntityRef::from_value(Value::Link(cut)).is_err());
    assert!(EntityRef::from_value(Value::Bytes([1u8; 32].as_slice().into())).is_err());
    for (scope, id) in [(1, 1), (2, 2)] {
        assert_eq!(
            AliasCitation {
                commit: cut,
                arena: arena(scope),
                number: alias
            }
            .resolve(store.clone())
            .unwrap(),
            Some(object(id))
        );
    }
    let citation = |n, value| AtCutCitation {
        commit: cut,
        object: object(n),
        value,
        profile: None,
    };
    let null = Value::Null.cid().unwrap();
    let first = citation(1, null);
    let second = citation(2, null);
    assert_ne!(first, second);
    assert_eq!(AtCutCitation::from_value(first.to_value()).unwrap(), first);
    assert_eq!(
        verify_binding(store.clone(), &first).unwrap(),
        BindingOutcome::Verified
    );
    assert_eq!(
        verify_binding(store.clone(), &second).unwrap(),
        BindingOutcome::Verified
    );
    let schemas = [PayloadProfile {
        tag: "known.v1",
        validate: |value| matches!(value, Value::Map(fields) if fields.get("data") == Some(&Value::Null)),
    }];
    let verify = |store, citation: &AtCutCitation| {
        verify_binding_with_value(store, citation, Codec::Drisl, &schemas).unwrap()
    };
    let altered = |key, bytes| -> Arc<dyn Cas> {
        Arc::new(Altered {
            source: store.clone(),
            key,
            bytes,
        })
    };
    let index = ObjectIndex::open(store.clone(), header.state).unwrap();
    assert_eq!(
        index.get(object(6)).unwrap(),
        Some(Value::Bytes([0xf6].as_slice().into()))
    );
    for cid in [cut, header.state, index.objects_root(), null] {
        assert_eq!(
            verify(altered(cid, None), &first),
            BindingOutcome::MissingBlock { cid }
        );
        assert_eq!(
            verify(altered(cid, Some("corrupt".into())), &first),
            BindingOutcome::CorruptBlock { cid }
        );
    }
    assert!(matches!(
        verify(store.clone(), &citation(6, raw)),
        BindingOutcome::CodecMismatch { .. }
    ));
    assert_eq!(
        verify_binding_with_value(store.clone(), &citation(6, raw), Codec::Raw, &[]).unwrap(),
        BindingOutcome::Verified
    );
    assert!(
        matches!(verify(store.clone(), &citation(6, null)), BindingOutcome::Mismatch { actual, .. } if actual == raw)
    );
    let conflicts = [
        ConflictKind::StaleGeneration,
        ConflictKind::ChangedRequest,
        ConflictKind::UnresolvedMerge,
    ]
    .map(BindingOutcome::Conflict);
    assert_ne!(conflicts[0], conflicts[1]);
    assert_ne!(conflicts[0], conflicts[2]);
    assert_ne!(conflicts[1], conflicts[2]);

    let constrained_null = AtCutCitation {
        profile: Some("known.v1".into()),
        ..first.clone()
    };
    json!(
        [
            verify(store.clone(), &citation(99, null)),
            verify(store.clone(), &first),
            verify(altered(null, None), &first),
            verify(altered(null, Some("corrupt".into())), &first),
            verify(store.clone(), &citation(3, unknown.cid().unwrap())),
            verify(store.clone(), &citation(1, raw)),
            verify(store.clone(), &citation(4, malformed.cid().unwrap())),
            verify(store.clone(), &citation(5, valid.cid().unwrap())),
            verify(store.clone(), &constrained_null),
        ]
        .map(binding_name)
    )
}

#[test]
fn correctly_addressed_invalid_drisl_is_a_corrupt_payload() {
    let cas = MemoryCas::default().into_dyn();
    let invalid = Bytes::from_static(&[0xff]);
    let value = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &invalid);
    cas.put(invalid).unwrap();
    let id = object(1);
    let map_key = Bytes::copy_from_slice(id.0.as_bytes());
    let objects =
        covalence_cas_prolly::Map::build(cas.clone(), [(map_key, Value::Link(value))]).unwrap();
    let empty = ObjectIndex::empty(cas.clone()).unwrap();
    let state = write(
        &*cas,
        &map([
            ("$type", Value::String("vc.cov.object-index.v1".into())),
            ("objects", Value::Link(objects.root())),
            ("names", Value::Link(empty.objects_root())),
        ]),
    );
    let commit = Commit {
        state,
        parents: vec![],
        metadata: Value::Null,
    }
    .store(&*cas)
    .unwrap();
    let citation = AtCutCitation {
        commit,
        object: id,
        value,
        profile: None,
    };
    assert_eq!(
        verify_binding(cas.clone(), &citation).unwrap(),
        BindingOutcome::Verified
    );
    assert_eq!(
        verify_binding_with_value(cas, &citation, Codec::Drisl, &[]).unwrap(),
        BindingOutcome::CorruptBlock { cid: value }
    );
}

fn assembly_value(
    profile: &AssemblyProfile<'_>,
    kind: &str,
    parts: impl IntoIterator<Item = BlockId>,
) -> Value {
    encode_assembly(
        profile,
        BTreeMap::from([
            ("kind".into(), Value::String(kind.into())),
            (
                "parts".into(),
                Value::List(parts.into_iter().map(Value::Link).collect()),
            ),
        ]),
    )
    .unwrap()
}

const PARTS: &str = "hiloop.test.parts.v1";
const CARDINALITY: Cardinality = Cardinality { min: 0, max: 16 };

#[test]
fn exact_hierarchical_wire_cids_and_observation_law() {
    let cas = MemoryCas::default();
    let leaf = |s: &str| {
        let _: Cid = cas.put(Bytes::copy_from_slice(s.as_bytes())).unwrap();
        raw(s.as_bytes())
    };
    let shared = leaf("shared");
    let local_part = [ChildProfileRule::Record(PayloadProfile {
        tag: PARTS,
        validate: |value| matches!(value, Value::Map(fields) if fields.len() == 3),
    })];
    let profile = AssemblyProfile {
        profile_id: PARTS,
        identity_metadata_keys: &["kind"],
        roles: &[RoleSpec {
            name: "parts",
            allowed_child_profiles: &local_part,
            cardinality: CARDINALITY,
            membership: MembershipMode::Ordered,
        }],
    };
    let node = |kind, parts| write(&cas, &assembly_value(&profile, kind, parts));
    let channel = |value| {
        let message = node("message", vec![leaf(value), shared]);
        let thread = node("thread", vec![message]);
        node("channel", vec![thread])
    };
    let a = channel("A");
    let b = channel("B");
    let a2 = channel("A2");
    let board = node("board", vec![a, b]);
    let edited = node("board", vec![a2, b]);
    let workspace = node("workspace", vec![board]);
    let edited_workspace = node("workspace", vec![edited]);
    let swapped = node("board", vec![b, a]);
    let repeated = node("board", vec![a, b, b]);
    let expected = [
        "bafkr4ifem7tsl7felz7u65syjm23hhlrrtkdzddz4nhiqacfyvhyrfpkxu",
        "bafyr4ial3b3us2p7sfvt2e34yxqgmdhi3sme65mwdeuxvvitesmtaagvuu",
        "bafyr4icb4sdw3r5cztyafzo56t7abnsrqc4u3hw4eja2ikwib4iqlz4ria",
        "bafyr4idqr22slw7tdr4x235onho6dzg2o6ywph6vsczwlrhgagol2fglwm",
        "bafyr4igl7mdrjms2edb3gp235syjr5qapxtr65nsvtmq6atc5ev4obglky",
        "bafyr4ibqof6n36o3ladhljffvy5qyhprekdtz27wsp6s32wicf6pdlucj4",
        "bafyr4iatehut4mdvvsdjkbeqxi2bbmwabuohaddnlxxqahwl55b3wzple4",
        "bafyr4ick4vzdzbtnxgiq6t4yaj3md44d42r4atnr6r2ctpvqbpzr2f5jju",
    ];
    assert_eq!(
        [
            shared,
            b,
            board,
            edited,
            workspace,
            edited_workspace,
            swapped,
            repeated
        ]
        .map(|cid| cid.to_string()),
        expected
    );
    let verified =
        |cid| verify_children(&cas, &profile, ByteVerified::open(&cas, cid).unwrap()).unwrap();
    let board = verified(board);
    let swapped = verified(swapped);
    let repeated = verified(repeated);
    let chosen = |node: &covalence_cas_object_index::assembly::ChildrenVerified<'_>| {
        select_child(
            &profile,
            node.assembly().value(),
            "parts",
            ChildSelector::Position(1),
        )
        .unwrap()
    };
    assert_eq!(chosen(&board), Some(b));
    assert_eq!(chosen(&swapped), Some(a));
    let law = ObservationLaw {
        observation: "board.channel-multiset.v1",
        evaluate: |left, right| {
            let observe =
                |children: &covalence_cas_object_index::assembly::ChildrenVerified<'_>| {
                    let Value::Map(fields) = children.assembly().value() else {
                        unreachable!()
                    };
                    let mut occurrences: Vec<_> =
                        fields["parts"].links().map(|cid| cid.to_bytes()).collect();
                    occurrences.sort();
                    (
                        children.profile().to_owned(),
                        fields["kind"].clone(),
                        occurrences,
                    )
                };
            observe(left) == observe(right)
        },
    };
    let equivalent = ObservationEquivalence::check(&law, &board, &swapped).unwrap();
    assert_eq!(equivalent.observation(), law.observation);
    assert_ne!(equivalent.layouts()[0], equivalent.layouts()[1]);
    assert!(matches!(
        ObservationEquivalence::check(&law, &board, &repeated),
        Err(AssemblyError::ObservationRejected)
    ));
}

#[test]
fn canonical_membership_rejects_noncanonical_input() {
    let mut ids = [raw(b"a"), raw(b"b")];
    ids.sort_by_key(Cid::to_bytes);
    let [a, b] = ids.map(Value::Link);
    let keyed = |key: &[u8], value: &Value| {
        Value::List(vec![
            Value::Bytes(Bytes::copy_from_slice(key)),
            value.clone(),
        ])
    };
    let counted = |value: &Value, n| Value::List(vec![value.clone(), Value::Integer(n)]);
    let cases = [
        (
            MembershipMode::Keyed,
            vec![keyed(b"a", &a), keyed(b"b", &b)],
            vec![
                vec![keyed(b"b", &b), keyed(b"a", &a)],
                vec![keyed(b"a", &a), keyed(b"a", &b)],
                vec![Value::List(vec![Value::String("a".into()), a.clone()])],
            ],
            ChildSelector::Key(b"b"),
        ),
        (
            MembershipMode::Set,
            vec![a.clone(), b.clone()],
            vec![vec![b.clone(), a.clone()], vec![a.clone(), a.clone()]],
            ChildSelector::Member(ids[1]),
        ),
        (
            MembershipMode::Repeated(RepeatedMode::Multiset),
            vec![counted(&a, 2), counted(&b, 1)],
            vec![
                vec![counted(&b, 1), counted(&a, 2)],
                vec![counted(&a, 1), counted(&a, 2)],
                vec![counted(&a, 0)],
                vec![counted(&a, -1)],
                vec![counted(&a, 4)],
            ],
            ChildSelector::Member(ids[1]),
        ),
        (
            MembershipMode::Repeated(RepeatedMode::Sequence),
            vec![a.clone(), b.clone(), b.clone()],
            vec![vec![a.clone(), b.clone(), b.clone(), b.clone()]],
            ChildSelector::Position(2),
        ),
    ];
    for (membership, valid, invalid, selector) in cases {
        let profile = AssemblyProfile {
            profile_id: PARTS,
            identity_metadata_keys: &[],
            roles: &[RoleSpec {
                name: "parts",
                cardinality: Cardinality { min: 1, max: 3 },
                membership,
                allowed_child_profiles: &[ChildProfileRule::Raw],
            }],
        };
        let encode = |items| {
            encode_assembly(
                &profile,
                BTreeMap::from([("parts".into(), Value::List(items))]),
            )
        };
        let good = encode(valid).unwrap();
        assert_eq!(
            select_child(&profile, &good, "parts", selector).unwrap(),
            Some(ids[1])
        );
        assert!(encode(vec![]).is_err());
        for invalid in invalid {
            assert!(encode(invalid).is_err(), "{membership:?}");
        }
    }
}

fn claim_name(
    result: Result<covalence_cas_object_index::assembly::ParentClaimVerified<'_>, AssemblyError>,
) -> &'static str {
    match result {
        Ok(_) => "verified",
        Err(AssemblyError::RootMismatch) => "root",
        Err(AssemblyError::ProfileMismatch) => "profile",
        Err(AssemblyError::RuleMismatch) => "rule",
        Err(AssemblyError::RuleVersionMismatch) => "version",
        Err(AssemblyError::ContextMismatch) => "context",
        Err(AssemblyError::RuleRejected) => "rejected",
        other => panic!("unexpected claim check {other:?}"),
    }
}

fn replay_claim() -> Json {
    let cas = MemoryCas::default().into_dyn();
    let state = ObjectIndex::empty(cas.clone()).unwrap().root();
    let cut = Commit {
        state,
        parents: vec![],
        metadata: Value::String("thread-1".into()),
    }
    .store(&*cas)
    .unwrap();
    let reply = |target: &str| {
        write(
            &*cas,
            &map([
                ("$type", Value::String("reply.v1".into())),
                ("target", Value::String(target.into())),
            ]),
        )
    };
    let target = reply("thread-1");
    let stray = reply("thread-2");
    let thread_profile = AssemblyProfile {
        profile_id: "thread.v1",
        identity_metadata_keys: &["kind"],
        roles: &[RoleSpec {
            name: "parts",
            allowed_child_profiles: &[ChildProfileRule::Record(PayloadProfile {
                tag: "reply.v1",
                validate: |v| matches!(v, Value::Map(f) if matches!(f.get("target"), Some(Value::String(_)))),
            })],
            cardinality: CARDINALITY,
            membership: MembershipMode::Ordered,
        }],
    };
    let thread = |parts| {
        let cid = write(&*cas, &assembly_value(&thread_profile, "thread-1", parts));
        verify_children(
            &*cas,
            &thread_profile,
            ByteVerified::open(&*cas, cid).unwrap(),
        )
        .unwrap()
    };
    let good = thread(vec![target, target]);
    let bad = thread(vec![target, stray]);
    let evidence = write(&*cas, &Value::String("thread-1".into()));
    let rule = AssemblyRule {
        profile: &thread_profile,
        child_rules: &[],
        rule_id: "same-thread",
        rule_version: "v1",
        evaluate: |input| {
            let Value::Map(assembly) = input.children.assembly().value() else {
                return false;
            };
            let [evidence] = input.evidence else {
                return false;
            };
            let kind = &assembly["kind"];
            input.claim.conclusion == Value::Bool(true)
                && input.context.metadata == *kind
                && Value::from_fact(evidence).ok().as_ref() == Some(kind)
                && assembly["parts"].links().all(|cid| {
                    let fact = input.children.child(cid).unwrap();
                    matches!(Value::from_fact(fact), Ok(Value::Map(fields)) if fields.get("target") == Some(kind))
                })
        },
    };
    let mut claim = AssemblyClaim {
        assembly_root: good.assembly().cid(),
        profile_version: "thread.v1".into(),
        rule_id: "same-thread".into(),
        rule_version: "v1".into(),
        context_cut: cut,
        conclusion: Value::Bool(true),
        evidence: vec![evidence],
        child_claims: vec![],
    };
    assert_eq!(AssemblyClaim::from_value(claim.to_value()).unwrap(), claim);
    let verify = |claim| verify_parent_claim(&*cas, &good, &rule, cut, claim, &[]);
    let results = [
        verify(AssemblyClaim {
            assembly_root: bad.assembly().cid(),
            ..claim.clone()
        }),
        verify(AssemblyClaim {
            profile_version: "thread.v2".into(),
            ..claim.clone()
        }),
        verify(AssemblyClaim {
            rule_id: "other".into(),
            ..claim.clone()
        }),
        verify(AssemblyClaim {
            rule_version: "v2".into(),
            ..claim.clone()
        }),
        verify(AssemblyClaim {
            context_cut: evidence,
            ..claim.clone()
        }),
        verify_parent_claim(
            &*cas,
            &bad,
            &rule,
            cut,
            AssemblyClaim {
                assembly_root: bad.assembly().cid(),
                ..claim.clone()
            },
            &[],
        ),
        verify(claim.clone()),
    ];
    let result = results.map(claim_name);
    claim.evidence = vec![raw(b"omitted")];
    assert!(matches!(
        verify(claim.clone()),
        Err(AssemblyError::Index {
            source: Error::MissingBlock { .. }
        })
    ));
    claim.evidence = vec![evidence];
    let proof = verify(claim).unwrap();
    let channel_profile = AssemblyProfile {
        profile_id: "channel.v1",
        identity_metadata_keys: &["kind"],
        roles: &[RoleSpec {
            name: "parts",
            allowed_child_profiles: &[ChildProfileRule::Assembly(&thread_profile)],
            cardinality: Cardinality { min: 1, max: 1 },
            membership: MembershipMode::Ordered,
        }],
    };
    let channel = write(
        &*cas,
        &assembly_value(&channel_profile, "channel", [good.assembly().cid()]),
    );
    let channel = verify_children(
        &*cas,
        &channel_profile,
        ByteVerified::open(&*cas, channel).unwrap(),
    )
    .unwrap();
    let channel_rule = AssemblyRule {
        profile: &channel_profile,
        child_rules: &[&rule],
        rule_id: "all-threads",
        rule_version: "v1",
        evaluate: |input| {
            let [proof] = input.child_claims else {
                return false;
            };
            let [fact] = input.evidence else { return false };
            proof.claim().profile_version == "thread.v1"
                && proof.claim().rule_id == "same-thread"
                && proof.claim().rule_version == "v1"
                && proof.claim().conclusion == input.claim.conclusion
                && proof.claim().evidence == [fact.claim().cast::<Bdasl>().unwrap()]
        },
    };
    let channel_claim = AssemblyClaim {
        assembly_root: channel.assembly().cid(),
        profile_version: "channel.v1".into(),
        rule_id: "all-threads".into(),
        rule_version: "v1".into(),
        context_cut: cut,
        conclusion: Value::Bool(true),
        evidence: vec![evidence],
        child_claims: vec![proof.cid()],
    };
    let bad_lift = verify_parent_claim(
        &*cas,
        &channel,
        &channel_rule,
        cut,
        channel_claim.clone(),
        &[],
    );
    assert!(matches!(bad_lift, Err(AssemblyError::ChildClaimMismatch)));
    let counterfeit = AssemblyRule {
        evaluate: |_| true,
        ..rule
    };
    let foreign =
        verify_parent_claim(&*cas, &good, &counterfeit, cut, proof.claim().clone(), &[]).unwrap();
    assert_eq!(foreign.cid(), proof.cid());
    assert!(matches!(
        verify_parent_claim(
            &*cas,
            &channel,
            &channel_rule,
            cut,
            channel_claim.clone(),
            &[&foreign]
        ),
        Err(AssemblyError::ChildClaimMismatch)
    ));
    let lifted = verify_parent_claim(
        &*cas,
        &channel,
        &channel_rule,
        cut,
        channel_claim,
        &[&proof],
    )
    .unwrap();
    assert_eq!(lifted.claim().child_claims, [proof.cid()]);
    assert_eq!(lifted.claim().evidence, [evidence]);
    json!(result)
}

#[test]
fn replays_every_board_contract_vector() {
    let expected: Json = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/board-contract.json"
    ))
    .unwrap();
    assert_eq!(
        json!({
            "admission": replay_admission(),
            "binding": replay_binding(),
            "claim": replay_claim(),
        }),
        expected
    );
}

#[cfg(feature = "retention")]
#[test]
fn caller_owned_sqlite_transaction_installs_or_rolls_back_the_whole_plan()
-> Result<(), Box<dyn std::error::Error>> {
    use covalence_lib_sqlite::{Connection, OptionalExtension, rusqlite::params};

    struct TransactionReader<'a>(&'a Connection);

    impl Get for TransactionReader<'_> {
        fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
            self.0
                .query_row(
                    "SELECT bytes FROM blocks WHERE cid = ?1",
                    [key.to_bytes()],
                    |row| row.get::<_, Vec<u8>>(0).map(Bytes::from),
                )
                .optional()
                .map_err(|source| StoreError::Backend {
                    source: Box::new(source),
                })
        }
    }

    impl PlanSource for TransactionReader<'_> {
        fn block_size(&self, key: &Cid) -> Result<Option<u64>, StoreError> {
            self.0
                .query_row(
                    "SELECT length(bytes) FROM blocks WHERE cid = ?1",
                    [key.to_bytes()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map(|size| size.map(|size| size as u64))
                .map_err(|source| StoreError::Backend {
                    source: Box::new(source),
                })
        }
    }

    let mut db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE blocks (cid BLOB PRIMARY KEY, bytes BLOB NOT NULL);
         CREATE TABLE head (generation INTEGER PRIMARY KEY, cid BLOB);
         INSERT INTO head VALUES (0, NULL);
         CREATE TABLE outbox (cid BLOB PRIMARY KEY);",
    )?;
    let base = TransactionReader(&db);
    let mut builder = DetachedPlanBuilder::new(&base, None, 0, LIMITS)?;
    builder.put(object(1), &Value::Null)?;
    let plan = builder.finish(vec![], Value::Null)?;
    for commit in [false, true] {
        let tx = db.transaction()?;
        let (generation, head) = tx.query_row("SELECT generation, cid FROM head", [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?;
        let head = head.as_deref().map(BlockId::from_bytes).transpose()?;
        plan.validate(
            &TransactionReader(&tx),
            head,
            u64::try_from(generation)?,
            &LIMITS,
        )?;
        for block in &plan.writes {
            tx.execute(
                "INSERT INTO blocks VALUES (?1, ?2)",
                params![block.cid().to_bytes(), block.bytes().as_ref()],
            )?;
        }
        tx.execute(
            "UPDATE head SET generation = ?1, cid = ?2",
            params![generation + 1, plan.new_commit.to_bytes()],
        )?;
        tx.execute(
            "INSERT INTO outbox VALUES (?1)",
            [plan.new_commit.to_bytes()],
        )?;
        if commit {
            tx.commit()?;
        } else {
            tx.rollback()?;
        }
        let counts = db.query_row(
            "SELECT (SELECT count(*) FROM blocks), (SELECT generation FROM head), (SELECT count(*) FROM outbox)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )?;
        assert_eq!(
            counts,
            if commit {
                (i64::try_from(plan.writes.len())?, 1, 1)
            } else {
                (0, 0, 0)
            }
        );
    }
    Ok(())
}

#[test]
fn detached_plan_preserves_staged_and_backing_sha256_links() {
    let base = Local::default();
    let raw_bytes = Bytes::from_static(b"imported raw");
    let native_raw = BlockId::of(Codec::Raw, HashFn::Sha256, &raw_bytes);
    let record = Value::List(vec![Value::Link(native_raw)]);
    let record_bytes = Bytes::from(record.encode().unwrap());
    let native_drisl = BlockId::of(Codec::Drisl, HashFn::Sha256, &record_bytes);
    base.0
        .borrow_mut()
        .insert(native_raw.to_bytes(), raw_bytes.clone());

    let mut builder = DetachedPlanBuilder::new(&base, None, 0, LIMITS).unwrap();
    builder
        .stage(StagedBlock::new(native_drisl, record_bytes).unwrap())
        .unwrap();
    builder.put(object(1), &Value::Link(native_drisl)).unwrap();
    let plan = builder.finish(vec![], Value::Null).unwrap();
    assert!(plan.retained_dependencies.contains(&native_raw));
    assert!(plan.writes.iter().any(|block| block.cid() == native_drisl));
    plan.validate(&base, None, 0, &LIMITS).unwrap();
    for cid in [native_raw, native_drisl] {
        assert!(matches!(
            StagedBlock::new(cid, Bytes::from_static(b"wrong SHA-256 bytes")),
            Err(PlanError::InvalidBlock { cid: actual }) if actual == cid
        ));
    }
    let corrupt = base.clone();
    corrupt.0.borrow_mut().insert(
        native_raw.to_bytes(),
        Bytes::from_static(b"wrong SHA-256 bytes"),
    );
    assert!(matches!(
        plan.validate(&corrupt, None, 0, &LIMITS),
        Err(PlanError::Index {
            source: Error::Store {
                source: StoreError::Check { .. }
            }
        })
    ));
    let invalid_drisl = Bytes::from_static(&[0xff]);
    let wrong_codec = BlockId::of(Codec::Drisl, HashFn::Sha256, &invalid_drisl);
    assert!(matches!(
        StagedBlock::new(wrong_codec, invalid_drisl.clone()),
        Err(PlanError::InvalidBlock { cid }) if cid == wrong_codec
    ));
    let foreign = Local::default();
    foreign
        .0
        .borrow_mut()
        .insert(wrong_codec.to_bytes(), invalid_drisl);
    let mut candidate = DetachedPlanBuilder::new(&foreign, None, 0, LIMITS).unwrap();
    candidate.put(object(1), &Value::Link(wrong_codec)).unwrap();
    assert!(matches!(
        candidate.finish(vec![], Value::Null),
        Err(PlanError::Index {
            source: Error::Codec { .. }
        })
    ));
    base.install(&plan);

    let mut builder = DetachedPlanBuilder::new(&base, Some(plan.new_commit), 1, LIMITS).unwrap();
    builder.bind(object(2), native_raw).unwrap();
    let next = builder.finish(vec![], Value::Null).unwrap();
    assert!(next.retained_dependencies.contains(&native_raw));
    assert!(next.retained_dependencies.contains(&native_drisl));
    next.validate(&base, Some(plan.new_commit), 1, &tight(next.usage))
        .unwrap();
}

#[test]
fn oversized_backing_block_is_rejected_before_loading_its_bytes() {
    struct SizeOnly;

    impl Get for SizeOnly {
        fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, StoreError> {
            panic!("over-budget block must never be loaded")
        }
    }

    impl PlanSource for SizeOnly {
        fn block_size(&self, _: &Cid) -> Result<Option<u64>, StoreError> {
            Ok(Some(LIMITS.max_read_bytes + 1))
        }
    }

    let base = Local::default();
    let genesis = draft(&base, LIMITS).unwrap();
    base.install(&genesis);
    let head = Some(genesis.new_commit);
    let successor = DetachedPlanBuilder::new(&base, head, 1, LIMITS)
        .unwrap()
        .finish(vec![], Value::Null)
        .unwrap();
    assert!(matches!(
        DetachedPlanBuilder::new(&SizeOnly, head, 1, LIMITS),
        Err(PlanError::Budget)
    ));
    assert!(matches!(
        successor.validate(&SizeOnly, head, 1, &LIMITS),
        Err(PlanError::Budget)
    ));
}
