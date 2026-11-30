use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use covalence_cas_checked::offline::Archive;
use covalence_cas_checked::{
    Authority, BudgetLimit, Cache, CompletenessEvidence, DescentStep, Error, ExportClaimSet,
    ExportOptions, ExportReceipt, GraphLimits, Hierarchy, Legacy, NativeLinkDispatch, Operation,
    Scope, View, WalkLimits, checked_export, conceal_external, descend_hierarchy,
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;

const LIMITS: GraphLimits = GraphLimits {
    max_blocks: 16,
    max_bytes: 4096,
    max_depth: 8,
    max_references: 16,
    max_links_per_block: 8,
    max_work: 256,
};

fn scope() -> Scope {
    Scope::new(
        "reader".into(),
        "test".into(),
        "cut-1".into(),
        1,
        Instant::now() + Duration::from_secs(60),
    )
    .with_public_id("export-scope-1".into())
    .unwrap()
}

fn allow(_: &Scope, _: Operation, _: &Cid) -> Result<(), Error> {
    Ok(())
}

fn view(cas: Arc<dyn Cas>) -> View {
    View::new(scope(), Arc::new(allow), Arc::new(Legacy::local(cas)))
}

fn value(cas: &dyn Cas, value: Value) -> Cid<Bdasl> {
    cas.put(value.encode().unwrap().into()).unwrap();
    value.cid().unwrap()
}

fn raw(cas: &dyn Cas, bytes: &'static [u8]) -> Cid<Bdasl> {
    cas.put(bytes.into()).unwrap();
    Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes)
}

fn options() -> ExportOptions<'static> {
    ExportOptions {
        additional_roots: &[],
        selector: "fixture closure",
        profile_version: "1",
        policy_id: "test",
        policy_version: "1",
        selection_version: "1",
        safe_cut_id: None,
    }
}

fn export(
    view: &View,
    root: Cid<Bdasl>,
    limits: GraphLimits,
    path: &Path,
) -> Result<(ExportReceipt, covalence_cas_checked::ExtractionReport), Error> {
    checked_export(
        view,
        root,
        limits,
        &NativeLinkDispatch::new(&|tag| tag.is_none(), &|_| true),
        options(),
        path,
    )
}

fn vectors() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/checked-export.json"
    ))
    .unwrap()
}

#[test]
fn depth_vectors_cover_a_deep_revisit_and_a_hidden_suffix() {
    let cas = MemoryCas::default().into_dyn();
    let leaf = raw(&*cas, b"leaf");
    let shared = value(&*cas, Value::List(vec![Value::Link(leaf)]));
    let inner = value(&*cas, Value::List(vec![Value::Link(shared)]));
    let outer = value(&*cas, Value::List(vec![Value::Link(inner)]));
    let root = value(
        &*cas,
        Value::List(vec![Value::Link(shared), Value::Link(outer)]),
    );
    let view = view(cas);
    let vectors = vectors();
    let temp = tempfile::tempdir().unwrap();
    for vector in vectors["depth"].as_array().unwrap() {
        let limit = vector["limit"].as_u64().unwrap() as usize;
        let dest = temp.path().join(limit.to_string());
        let result = export(
            &view,
            root,
            GraphLimits {
                max_depth: limit,
                max_links_per_block: 2,
                ..LIMITS
            },
            &dest,
        );
        if vector["accepted"].as_bool().unwrap() {
            let (receipt, report) = result.unwrap();
            assert_eq!(report.usage.max_path_depth, 4);
            assert_eq!(report.usage.blocks, 5);
            assert_eq!(report.usage.references, 5);
            assert_eq!(
                report.enumerated_links,
                vec![
                    (root, shared),
                    (root, outer),
                    (shared, leaf),
                    (outer, inner),
                    (inner, shared),
                ]
            );
            assert!(matches!(
                receipt.claims,
                ExportClaimSet::SelectedRecordsOnly { .. }
            ));
            assert_eq!(
                !matches!(receipt.claims, ExportClaimSet::SelectedRecordsOnly { .. }),
                vectors["selected_implies_complete"].as_bool().unwrap()
            );
            assert_eq!(receipt.declared_blocks, report.declared_blocks);
            assert!(
                receipt
                    .declared_blocks
                    .windows(2)
                    .all(|pair| pair[0] < pair[1])
            );
            let pinned = receipt.cid().unwrap();
            let unchanged = std::fs::read(&dest).unwrap();
            assert!(export(&view, root, LIMITS, &dest).is_err());
            assert_eq!(
                std::fs::read(&dest).unwrap() == unchanged,
                vectors["occupied_preserved"].as_bool().unwrap(),
            );
            let archive = Archive::open(&dest).unwrap();
            assert_eq!(archive.receipt(pinned).unwrap().scope_id, "export-scope-1");
            assert_eq!(archive.receipt(receipt.cid().unwrap()).unwrap(), receipt);
            assert!(matches!(
                archive.extraction_report().unwrap(),
                Value::Map(_)
            ));
        } else {
            assert!(matches!(
                result,
                Err(Error::BudgetExceeded {
                    limit: BudgetLimit::Depth
                })
            ));
            assert_eq!(
                dest.exists(),
                vectors["published_on_failure"].as_bool().unwrap()
            );
        }

        // Exercise the generic walker with the same graph as checked export.
        let walked = view
            .walk(
                &[root.into()],
                WalkLimits {
                    blocks: LIMITS.max_blocks,
                    bytes: LIMITS.max_bytes,
                    depth: limit,
                    references: 10,
                },
                |fact, visit| {
                    for link in Value::from_fact(fact).unwrap().links() {
                        visit(link.into())?;
                    }
                    Ok(())
                },
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>();
        assert_eq!(walked.is_ok(), vector["accepted"].as_bool().unwrap());
    }

    let denied = conceal_external(&Error::Denied);
    let absent = conceal_external(&Error::Absent);
    assert_eq!(denied, absent);
    assert_eq!(
        denied.code(),
        vectors["concealed"]["code"].as_str().unwrap()
    );
    assert_eq!(
        denied.message(),
        vectors["concealed"]["message"].as_str().unwrap()
    );
    assert_ne!(denied, conceal_external(&Error::Incomplete));
}

#[test]
fn every_budget_has_a_distinct_error_and_prevents_publication() {
    let cas = MemoryCas::default().into_dyn();
    let leaf = raw(&*cas, b"leaf");
    let root = value(
        &*cas,
        Value::List(vec![Value::Link(leaf), Value::Link(leaf)]),
    );
    let authority_calls = Arc::new(AtomicUsize::new(0));
    let view = View::new(
        scope(),
        Arc::new({
            let calls = authority_calls.clone();
            move |_: &Scope, _, _: &Cid| {
                calls.fetch_add(1, Relaxed);
                Ok(())
            }
        }),
        Arc::new(Legacy::local(cas)),
    );
    let temp = tempfile::tempdir().unwrap();
    let (_, used) = export(&view, root, LIMITS, &temp.path().join("complete")).unwrap();
    let used = used.usage;
    assert_eq!(used.blocks, 2);
    assert_eq!(used.references, 2);
    // Two source reads, two archive readbacks, two dispatches,
    // one DRISL link extraction and two profile callbacks.
    assert_eq!(used.work, authority_calls.load(Relaxed) + 9);
    assert!(
        export(
            &view,
            root,
            GraphLimits {
                max_blocks: used.blocks,
                max_bytes: used.bytes,
                max_depth: used.max_path_depth,
                max_references: used.references,
                max_links_per_block: 2,
                max_work: used.work,
            },
            &temp.path().join("exact")
        )
        .is_ok()
    );
    for (expected, limits) in [
        (
            BudgetLimit::Blocks,
            GraphLimits {
                max_blocks: used.blocks - 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::Bytes,
            GraphLimits {
                max_bytes: used.bytes - 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::Depth,
            GraphLimits {
                max_depth: 0,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::References,
            GraphLimits {
                max_references: 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::LinksPerBlock,
            GraphLimits {
                max_links_per_block: 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::Work,
            GraphLimits {
                max_work: used.work - 1,
                ..LIMITS
            },
        ),
    ] {
        let path = temp.path().join(format!("{expected:?}"));
        assert!(matches!(export(&view, root, limits, &path),
            Err(Error::BudgetExceeded { limit }) if limit == expected));
        assert!(!path.exists());
    }
    assert_eq!(temp.path().read_dir().unwrap().count(), 2);
}

#[test]
fn generic_decoder_back_edge_is_a_cycle() {
    let cas = MemoryCas::default().into_dyn();
    let a = raw(&*cas, b"a");
    let b = raw(&*cas, b"b");
    let view = view(cas);
    let mut walk = view
        .walk_bounded(&[a.into()], LIMITS, |fact, visit| {
            visit(if *fact.claim() == a.into() {
                b.into()
            } else {
                a.into()
            })
        })
        .unwrap();
    assert!(walk.next().unwrap().is_ok());
    assert!(walk.next().unwrap().is_ok());
    assert!(matches!(walk.next(), Some(Err(Error::Cycle))));
    assert!(walk.next().is_none());
}

#[test]
fn profile_preflight_and_absence_never_publish() {
    let cas = MemoryCas::default().into_dyn();
    let unknown = value(&*cas, map([("$type", Value::String("unknown".into()))]));
    let malformed = value(&*cas, map([("$type", Value::String("known".into()))]));
    let absent = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"absent");
    let incomplete = value(&*cas, Value::List(vec![Value::Link(absent)]));
    let view = view(cas);
    let checked = AtomicUsize::new(0);
    let validate = |_: &Value| {
        checked.fetch_add(1, Relaxed);
        false
    };
    let dispatch = NativeLinkDispatch::new(&|tag| tag == Some("known"), &validate);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("archive");
    assert!(matches!(
        checked_export(&view, unknown, LIMITS, &dispatch, options(), &path),
        Err(Error::UnsupportedProfile { profile }) if profile == "unknown"
    ));
    assert_eq!(checked.load(Relaxed), 0);
    assert!(matches!(
        checked_export(&view, malformed, LIMITS, &dispatch, options(), &path),
        Err(Error::MalformedRecord)
    ));
    assert_eq!(checked.load(Relaxed), 1);
    assert!(matches!(
        export(&view, absent, LIMITS, &path),
        Err(Error::Absent)
    ));
    assert!(matches!(
        export(&view, incomplete, LIMITS, &path),
        Err(Error::MissingDependency)
    ));
    assert!(!path.exists());
}

#[test]
fn warmed_memory_and_disk_exports_recheck_live_grants() {
    let cas = MemoryCas::default().into_dyn();
    let leaf = raw(&*cas, b"leaf");
    let root = value(&*cas, Value::List(vec![Value::Link(leaf)]));
    let revoked = Arc::new(AtomicBool::new(false));
    let authority: Arc<dyn Authority> = Arc::new({
        let revoked = revoked.clone();
        move |_: &Scope, _, key: &Cid| {
            if key == &leaf.into() && revoked.load(Relaxed) {
                return Err(Error::Denied);
            }
            Ok(())
        }
    });
    let temp = tempfile::tempdir().unwrap();
    let legacy = Arc::new(Legacy::local(cas));
    let memory = View::new(
        scope(),
        authority.clone(),
        Arc::new(Cache::new(legacy.clone(), 16, 4096)),
    );
    let disk = View::new(scope(), authority, legacy)
        .with_disk_cache(temp.path().join("cache"), 65536)
        .unwrap();
    for (i, view) in [memory, disk].iter().enumerate() {
        revoked.store(false, Relaxed);
        assert!(view.get(leaf.into(), 4).unwrap().is_some());
        revoked.store(true, Relaxed);
        let path = temp.path().join(i.to_string());
        assert!(matches!(
            export(view, root, LIMITS, &path),
            Err(Error::Denied)
        ));
        assert!(!path.exists());
    }
}

#[test]
fn receipt_rejects_evidence_free_completeness_and_changed_cid() {
    let cas = MemoryCas::default().into_dyn();
    let root = raw(&*cas, b"root");
    let temp = tempfile::tempdir().unwrap();
    let (receipt, _) = export(&view(cas), root, LIMITS, &temp.path().join("archive")).unwrap();
    let Value::Map(mut record) = Value::decode(&receipt.encode().unwrap()).unwrap() else {
        unreachable!()
    };
    record.insert(
        "claims".into(),
        map([("kind", Value::String("complete-visible-set".into()))]),
    );
    assert!(matches!(
        ExportReceipt::decode(&Value::Map(record).encode().unwrap()),
        Err(Error::MalformedRecord)
    ));
    let cid = receipt.cid().unwrap();
    let mut modified = receipt;
    modified.policy_id = "other".into();
    assert!(matches!(modified.verify(cid), Err(Error::Corrupt)));
    modified.safe_cut_id = Some(root.to_string());
    assert!(matches!(modified.encode(), Err(Error::MalformedRecord)));
    modified.safe_cut_id = Some("public_cut_01".into());
    modified.claims = ExportClaimSet::CompleteVisibleSet {
        evidence: CompletenessEvidence {
            proof: root,
            model: "visible-set-v1".into(),
        },
    };
    assert_eq!(
        ExportReceipt::decode(&modified.encode().unwrap()).unwrap(),
        modified
    );
}

fn role<'a>(v: &'a Value, role: &str) -> Option<&'a str> {
    match (v, role) {
        (Value::Map(_), "children") => Some("items"),
        _ => None,
    }
}

#[test]
fn descent_checks_native_occurrences_and_continues_at_one_cut() {
    let cas = MemoryCas::default().into_dyn();
    let id = [42; 32];
    let cut = raw(&*cas, b"cut");
    let wrong_cut = raw(&*cas, b"wrong cut");
    let shared = value(&*cas, map([("id", Value::Bytes(id.to_vec().into()))]));
    let root = value(
        &*cas,
        map([(
            "items",
            Value::List(vec![Value::Link(shared), Value::Link(shared)]),
        )]),
    );
    let terminal = raw(&*cas, b"terminal");
    let repeats_id = raw(&*cas, &[42; 32]);
    let view = view(cas);
    let dispatch = NativeLinkDispatch::new(&|tag| tag.is_none(), &|_| true);
    let run = |steps: &[DescentStep], limits, target| {
        descend_hierarchy(
            &view,
            root,
            steps,
            limits,
            &dispatch,
            Hierarchy {
                cut,
                role: &role,
                resolve: &mut |found, pinned| {
                    assert_eq!((found, pinned), (id, cut));
                    Ok(Some(target))
                },
                selector: "children[1].id",
                profile_version: "1",
            },
        )
    };
    let mut path = vec![
        DescentStep::Role("children".into()),
        DescentStep::Position(1),
        DescentStep::Key("id".into()),
        DescentStep::EntityIdAtCut { id, cut },
    ];
    let (result, report) = run(&path, LIMITS, terminal).unwrap();
    assert_eq!(result, Value::Bytes(b"terminal".as_slice().into()));
    assert_eq!(
        report.enumerated_links,
        vec![(root, shared), (root, shared)]
    );
    assert_eq!(report.usage.blocks, 3);
    assert_eq!(report.usage.max_path_depth, 2);
    assert_eq!(report.usage.references, 3);
    assert_eq!(report.usage.id_resolutions, 1);

    assert!(matches!(run(&path, LIMITS, shared), Err(Error::Cycle)));
    for (budget, limits) in [
        (
            BudgetLimit::Depth,
            GraphLimits {
                max_depth: 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::Blocks,
            GraphLimits {
                max_blocks: 2,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::Bytes,
            GraphLimits {
                max_bytes: report.usage.bytes - 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::References,
            GraphLimits {
                max_references: 2,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::LinksPerBlock,
            GraphLimits {
                max_links_per_block: 1,
                ..LIMITS
            },
        ),
        (
            BudgetLimit::Work,
            GraphLimits {
                max_work: report.usage.work - 1,
                ..LIMITS
            },
        ),
    ] {
        assert!(
            matches!(run(&path, limits, terminal), Err(Error::BudgetExceeded { limit }) if limit == budget)
        );
    }
    path.push(DescentStep::EntityIdAtCut { id, cut });
    assert!(matches!(run(&path, LIMITS, repeats_id), Err(Error::Cycle)));
    path.pop();
    path[3] = DescentStep::EntityIdAtCut { id, cut: wrong_cut };
    assert!(matches!(run(&path, LIMITS, terminal), Err(Error::WrongCut)));
    for step in [
        DescentStep::Role("unknown".into()),
        DescentStep::Key("unknown".into()),
    ] {
        assert!(matches!(
            run(&[step], LIMITS, terminal),
            Err(Error::InvalidStep)
        ));
    }
    path[1] = DescentStep::Position(2);
    assert!(matches!(
        run(&path, LIMITS, terminal),
        Err(Error::InvalidStep)
    ));
}

#[test]
fn final_grant_check_rejects_a_revocation_during_export() {
    let cas = MemoryCas::default().into_dyn();
    let root = raw(&*cas, b"root");
    let extra = value(&*cas, Value::Null);
    let revoked = Arc::new(AtomicBool::new(false));
    let authority: Arc<dyn Authority> = Arc::new({
        let revoked = revoked.clone();
        move |_: &Scope, _, key: &Cid| {
            if key == &root.into() && revoked.load(Relaxed) {
                return Err(Error::Denied);
            }
            Ok(())
        }
    });
    let view = View::new(scope(), authority, Arc::new(Legacy::local(cas)));
    let validate = |_: &Value| {
        revoked.store(true, Relaxed);
        true
    };
    let dispatch = NativeLinkDispatch::new(&|tag| tag.is_none(), &validate);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    assert!(matches!(
        checked_export(
            &view,
            root,
            LIMITS,
            &dispatch,
            ExportOptions {
                additional_roots: &[extra],
                ..options()
            },
            &path,
        ),
        Err(Error::Denied)
    ));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn sensitive_dependency_misses_share_the_denial_wire_response() {
    let cas = MemoryCas::default().into_dyn();
    let missing = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"absent");
    let cut = raw(&*cas, b"cut");
    let id = [22; 32];
    let root = value(
        &*cas,
        map([
            ("target", Value::Link(missing)),
            ("id", Value::Bytes(id.to_vec().into())),
        ]),
    );
    let leaf = raw(&*cas, b"root");
    let provider = Arc::new(Legacy::local(cas));
    let allowed = View::new(scope(), Arc::new(allow), provider.clone());
    let denied = View::new(
        scope(),
        Arc::new(move |_: &Scope, _, cid: &Cid| {
            if *cid == missing.into() {
                Err(Error::Denied)
            } else {
                Ok(())
            }
        }),
        provider,
    );
    let dispatch = NativeLinkDispatch::new(&|tag| tag.is_none(), &|_| true);
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("archive");

    for (view, deny) in [(&allowed, false), (&denied, true)] {
        let auxiliary = checked_export(
            view,
            leaf,
            LIMITS,
            &dispatch,
            ExportOptions {
                additional_roots: &[missing],
                ..options()
            },
            &destination,
        )
        .unwrap_err();
        let target = descend_hierarchy(
            view,
            root,
            &[DescentStep::Key("target".into())],
            LIMITS,
            &dispatch,
            Hierarchy {
                cut,
                role: &role,
                resolve: &mut |_, _| unreachable!(),
                selector: "target",
                profile_version: "1",
            },
        )
        .unwrap_err();
        let binding = descend_hierarchy(
            &allowed,
            root,
            &[
                DescentStep::Key("id".into()),
                DescentStep::EntityIdAtCut { id, cut },
            ],
            LIMITS,
            &dispatch,
            Hierarchy {
                cut,
                role: &role,
                resolve: &mut |_, _| if deny { Err(Error::Denied) } else { Ok(None) },
                selector: "id",
                profile_version: "1",
            },
        )
        .unwrap_err();
        for error in [auxiliary, target, binding] {
            assert!(if deny {
                matches!(error, Error::Denied)
            } else {
                matches!(error, Error::MissingDependency)
            });
            let wire = conceal_external(&error);
            let unavailable = conceal_external(&Error::Denied);
            assert_eq!(
                (wire, wire.code(), wire.message()),
                (unavailable, unavailable.code(), unavailable.message())
            );
        }
        assert!(!destination.exists());
    }
}

#[test]
fn export_metadata_uses_only_an_explicitly_approved_scope_label() {
    let cas = MemoryCas::default().into_dyn();
    let root = raw(&*cas, b"root");
    let private = "private-grant-snapshot-fixture";
    let mut scope = Scope::new(
        "reader".into(),
        "test".into(),
        private.into(),
        1,
        Instant::now() + Duration::from_secs(60),
    );
    assert!(matches!(
        scope.clone().with_public_id(private.into()),
        Err(Error::Denied)
    ));
    let provider = Arc::new(Legacy::local(cas));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    let view = View::new(scope.clone(), Arc::new(allow), provider.clone());
    assert!(matches!(
        export(&view, root, LIMITS, &path),
        Err(Error::Denied)
    ));
    assert!(!path.exists());

    scope = scope
        .with_public_id("public-projection-scope".into())
        .unwrap();
    let authority = move |scope: &Scope, _, _: &Cid| {
        assert_eq!(scope.snapshot(), private);
        Ok(())
    };
    let view = View::new(scope, Arc::new(authority), provider);
    let (receipt, report) = export(&view, root, LIMITS, &path).unwrap();
    assert_eq!(receipt.scope_id, "public-projection-scope");
    assert_eq!(report.scope_id, receipt.scope_id);
    assert_eq!(receipt.safe_cut_id, None);
    let archive = Archive::open(path).unwrap();
    let Value::Map(report) = archive.extraction_report().unwrap() else {
        unreachable!()
    };
    assert_eq!(report["scope_id"], Value::String(receipt.scope_id.clone()));
    assert!(
        !receipt
            .encode()
            .unwrap()
            .windows(private.len())
            .any(|part| part == private.as_bytes())
    );
}
