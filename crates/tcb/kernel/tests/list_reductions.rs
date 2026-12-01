use covalence_tcb_kernel::{Error, ListOp, Nat, ReductionLimits, Thm, Tm, TmKind, Ty, Var};

fn call(op: ListOp, element: Ty, accumulator: Option<Ty>, args: &[Tm]) -> Tm {
    args.iter()
        .fold(Tm::list_op(op, element, accumulator).unwrap(), |f, x| {
            Tm::app(f, x.clone()).unwrap()
        })
}
fn output(term: &Tm) -> Tm {
    let proof = Thm::reduce(term, None).unwrap();
    assert_eq!(proof.seq().lhs, Tm::truth());
    let TmKind::Eq(args) = proof.seq().rhs.kind() else {
        panic!("computed equality")
    };
    assert_eq!(&args[0], term);
    args[1].clone()
}
#[test]
fn literal_length_index_and_concat_keep_large_lists_compact_and_bounds_checked() {
    let items = (0..100_000usize).map(|n| Tm::nat(Nat::from(n))).collect();
    let xs = Tm::list(Ty::nat(), items).unwrap();
    let len = call(ListOp::Len, Ty::nat(), None, std::slice::from_ref(&xs));
    let limits = ReductionLimits {
        max_work: 4,
        ..Default::default()
    };
    let proof = Thm::reduce_with_limits(&len, None, limits).unwrap();
    assert_eq!(
        proof.seq().rhs,
        Tm::eq(vec![len, Tm::nat(100_000usize)]).unwrap()
    );
    assert_eq!(
        output(&call(
            ListOp::At,
            Ty::nat(),
            None,
            &[xs.clone(), Tm::nat(99_999usize)]
        )),
        Tm::nat(99_999usize)
    );
    assert!(
        Thm::reduce(
            &call(
                ListOp::At,
                Ty::nat(),
                None,
                &[xs.clone(), Tm::nat(100_000usize)]
            ),
            None
        )
        .is_err()
    );
    assert!(
        Thm::reduce(
            &call(
                ListOp::At,
                Ty::nat(),
                None,
                &[xs.clone(), Tm::nat(Nat::from(2u8).pow(256))]
            ),
            None
        )
        .is_err()
    );
    let tail = Tm::list(Ty::nat(), vec![Tm::nat(100_000usize)]).unwrap();
    let cat = call(ListOp::Cat, Ty::nat(), None, &[xs, tail]);
    let result = output(&cat);
    assert!(matches!(result.kind(), TmKind::List { items, .. } if items.len()==100_001));
    assert!(matches!(
        Thm::reduce_with_limits(
            &cat,
            None,
            ReductionLimits {
                max_list_elements: 100_000,
                ..Default::default()
            }
        ),
        Err(Error::Limit)
    ));
}
#[test]
fn folds_have_independent_types_and_distinguish_left_from_right_order() {
    let element = Var::new("b", Ty::bool()).unwrap();
    let acc = Var::new("n", Ty::nat()).unwrap();
    let xs = Tm::list(
        Ty::bool(),
        vec![Tm::bool(true), Tm::bool(false), Tm::bool(true)],
    )
    .unwrap();
    let body = Tm::if_then_else(element.term(), Tm::succ(acc.term()).unwrap(), acc.term()).unwrap();
    let left = Tm::lambda(acc.clone(), Tm::lambda(element.clone(), body.clone()));
    let right = Tm::lambda(element, Tm::lambda(acc, body));
    for (op, f) in [(ListOp::Foldl, left), (ListOp::Foldr, right)] {
        assert_eq!(
            output(&call(
                op,
                Ty::bool(),
                Some(Ty::nat()),
                &[f, Tm::nat(0u8), xs.clone()]
            )),
            Tm::nat(2u8)
        );
    }
    let xs = Tm::list(Ty::nat(), vec![Tm::nat(1u8), Tm::nat(2u8), Tm::nat(3u8)]).unwrap();
    let x = Var::new("x", Ty::nat()).unwrap();
    let acc = Var::new("acc", Ty::list(Ty::nat())).unwrap();
    let body = Tm::cons(x.term(), acc.term()).unwrap();
    let left = Tm::lambda(acc.clone(), Tm::lambda(x.clone(), body.clone()));
    let right = Tm::lambda(x, Tm::lambda(acc, body));
    let empty = Tm::list(Ty::nat(), vec![]).unwrap();
    assert_eq!(
        output(&call(
            ListOp::Foldr,
            Ty::nat(),
            Some(Ty::list(Ty::nat())),
            &[right, empty.clone(), xs.clone()]
        )),
        xs
    );
    assert_eq!(
        output(&call(
            ListOp::Foldl,
            Ty::nat(),
            Some(Ty::list(Ty::nat())),
            &[left, empty, xs]
        )),
        Tm::list(Ty::nat(), vec![Tm::nat(3u8), Tm::nat(2u8), Tm::nat(1u8)]).unwrap()
    );
}
#[test]
fn flatten_preserves_segment_order_and_folds_refuse_exhausted_work() {
    let a = Tm::list(Ty::nat(), vec![Tm::nat(7u8), Tm::nat(8u8)]).unwrap();
    let nil = Tm::list(Ty::nat(), vec![]).unwrap();
    let b = Tm::list(Ty::nat(), vec![Tm::nat(9u8)]).unwrap();
    let nested = Tm::list(Ty::list(Ty::nat()), vec![a, nil.clone(), b]).unwrap();
    assert_eq!(
        output(&call(ListOp::Flatten, Ty::nat(), None, &[nested])),
        Tm::list(Ty::nat(), vec![Tm::nat(7u8), Tm::nat(8u8), Tm::nat(9u8)]).unwrap()
    );
    let i = Var::new("i", Ty::nat()).unwrap();
    let n = Var::new("n", Ty::nat()).unwrap();
    let fold = call(
        ListOp::Foldl,
        Ty::nat(),
        Some(Ty::nat()),
        &[
            Tm::lambda(n.clone(), Tm::lambda(i, n.term())),
            Tm::nat(0u8),
            Tm::list(Ty::nat(), vec![Tm::nat(1u8); 100]).unwrap(),
        ],
    );
    assert!(matches!(
        Thm::reduce_with_limits(
            &fold,
            None,
            ReductionLimits {
                max_work: 10,
                ..Default::default()
            }
        ),
        Err(Error::Limit)
    ));
    assert!(
        Thm::reduce(
            &call(ListOp::At, Ty::nat(), None, &[nil, Tm::nat(0u8)]),
            None
        )
        .is_err()
    );
}
#[test]
fn checked_list_induction_rejects_forged_cases_and_nonfresh_contexts() {
    let xs = Var::new("xs", Ty::list(Ty::nat())).unwrap();
    let h = Var::new("h", Ty::nat()).unwrap();
    let t = Var::new("t", xs.ty().clone()).unwrap();
    let p = Tm::eq(vec![xs.term(), xs.term()]).unwrap();
    let nil = Tm::list(Ty::nat(), vec![]).unwrap();
    let base = Thm::refl(&nil, None).unwrap();
    let ih = p.substitute(&xs, &t.term()).unwrap();
    let context = Tm::all(vec![Tm::truth(), ih.clone()]).unwrap();
    let cons = Tm::cons(h.term(), t.term()).unwrap();
    let step = Thm::refl(&cons, Some(&context)).unwrap();
    let theorem = Thm::list_induct(&xs, &h, &t, &p, &base, &step)
        .unwrap()
        .forall_intro(xs.clone())
        .unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    assert_eq!(
        theorem.seq().rhs,
        Tm::forall(xs.clone(), p.clone()).unwrap()
    );
    let wrong_context = Thm::refl(&cons, Some(&ih)).unwrap();
    assert!(Thm::list_induct(&xs, &h, &t, &p, &base, &wrong_context).is_err());
    assert!(Thm::list_induct(&xs, &h, &xs, &p, &base, &step).is_err());
    let sensitive = Tm::eq(vec![h.term(), h.term()]).unwrap();
    let base_sensitive = Thm::refl(&h.term(), None).unwrap();
    let context_sensitive = Tm::all(vec![Tm::truth(), sensitive.clone()]).unwrap();
    let step_sensitive = Thm::refl(&h.term(), Some(&context_sensitive)).unwrap();
    assert!(Thm::list_induct(&xs, &h, &t, &sensitive, &base_sensitive, &step_sensitive).is_err());
    let false_property = Tm::eq(vec![xs.term(), nil.clone()]).unwrap();
    let assumed_step = Thm::id(false_property.substitute(&xs, &cons).unwrap()).unwrap();
    assert!(Thm::list_induct(&xs, &h, &t, &false_property, &base, &assumed_step).is_err());
    let gamma = Tm::eq(vec![h.term(), h.term()]).unwrap();
    let base_gamma = Thm::refl(&nil, Some(&gamma)).unwrap();
    let step_gamma = Thm::refl(&cons, Some(&Tm::all(vec![gamma, ih]).unwrap())).unwrap();
    assert!(Thm::list_induct(&xs, &h, &t, &p, &base_gamma, &step_gamma).is_err());
}
#[test]
fn natural_induction_and_symbolic_successor_equation_check_exact_cases() {
    let n = Var::new("n", Ty::nat()).unwrap();
    let k = Var::new("k", Ty::nat()).unwrap();
    let p = Tm::eq(vec![n.term(), n.term()]).unwrap();
    let base = Thm::refl(&Tm::nat(0u8), None).unwrap();
    let context = Tm::all(vec![Tm::truth(), p.substitute(&n, &k.term()).unwrap()]).unwrap();
    let step = Thm::refl(&Tm::succ(k.term()).unwrap(), Some(&context)).unwrap();
    assert_eq!(
        Thm::nat_induct(&n, &k, &p, &base, &step).unwrap().seq().rhs,
        p
    );
    assert!(Thm::nat_induct(&n, &n, &p, &base, &step).is_err());
    assert!(
        Thm::nat_induct(
            &n,
            &k,
            &Tm::eq(vec![n.term(), k.term()]).unwrap(),
            &base,
            &step
        )
        .is_err()
    );
    let acc = Var::new("a", Ty::nat()).unwrap();
    let f = Tm::lambda(
        k.clone(),
        Tm::lambda(acc.clone(), Tm::succ(acc.term()).unwrap()),
    );
    let rec = Tm::natrec(Tm::nat(0u8), f.clone(), Tm::succ(n.term()).unwrap()).unwrap();
    let rhs = Tm::app(
        Tm::app(f.clone(), n.term()).unwrap(),
        Tm::natrec(Tm::nat(0u8), f, n.term()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        Thm::natrec_reduce(&rec, None).unwrap().seq().rhs,
        Tm::eq(vec![rec, rhs]).unwrap()
    );
}

#[test]
fn discarded_recursion_and_structural_predecessor_iteration_have_exact_meaning() {
    let i = Var::new("i", Ty::nat()).unwrap();
    let r = Var::new("r", Ty::nat()).unwrap();
    let b = Var::new("b", Ty::bool()).unwrap();
    let constant = Tm::lambda(i.clone(), Tm::lambda(b, Tm::bool(false)));
    let rec = Tm::natrec(Tm::bool(true), constant, Tm::nat(1_000_000usize)).unwrap();
    assert_eq!(output(&rec), Tm::bool(false));
    let j = Var::new("j", Ty::nat()).unwrap();
    let s = Var::new("s", Ty::nat()).unwrap();
    let predecessor = Tm::lambda(j.clone(), Tm::lambda(s.clone(), j.term()));
    let step = Tm::lambda(
        i.clone(),
        Tm::lambda(
            r.clone(),
            Tm::natrec(Tm::nat(0u8), predecessor, r.term()).unwrap(),
        ),
    );
    for (base, count, result) in [
        (256u16, 255u16, 1u16),
        (256, 256, 0),
        (256, 257, 0),
        (255, 0, 255),
        (65_535, 256, 65_279),
    ] {
        let term = Tm::natrec(Tm::nat(base), step.clone(), Tm::nat(count)).unwrap();
        if count == 0 {
            assert_eq!(output(&term), Tm::nat(base));
        } else {
            assert_eq!(output(&term), Tm::nat(result));
        }
    }
    // Identical inner binder identities make this the identity step, not pred.
    let shadowed = Tm::lambda(j.clone(), Tm::lambda(j.clone(), j.term()));
    let step = Tm::lambda(
        i.clone(),
        Tm::lambda(
            r.clone(),
            Tm::natrec(Tm::nat(0u8), shadowed, r.term()).unwrap(),
        ),
    );
    assert_eq!(
        output(&Tm::natrec(Tm::nat(2u8), step, Tm::nat(1u8)).unwrap()),
        Tm::nat(0u8)
    );
    // A dependence on the outer index must prevent saturation acceleration.
    let step = Tm::lambda(
        i.clone(),
        Tm::lambda(
            r,
            Tm::natrec(
                Tm::nat(0u8),
                Tm::lambda(j, Tm::lambda(s, i.term())),
                Tm::nat(1u8),
            )
            .unwrap(),
        ),
    );
    assert_eq!(
        output(&Tm::natrec(Tm::nat(256u16), step, Tm::nat(3u8)).unwrap()),
        Tm::nat(2u8)
    );
}
#[test]
fn every_new_literal_construction_respects_its_execution_profile() {
    let xs = Tm::list(Ty::nat(), vec![Tm::nat(1u8), Tm::nat(2u8)]).unwrap();
    let ys = Var::new("ys", Ty::list(Ty::nat())).unwrap();
    let term = call(ListOp::Cat, Ty::nat(), None, &[xs.clone(), ys.term()]);
    assert!(matches!(
        Thm::list_reduce_with_limits(
            &term,
            None,
            ReductionLimits {
                max_list_elements: 0,
                ..Default::default()
            }
        ),
        Err(Error::Limit)
    ));
    let len = call(ListOp::Len, Ty::nat(), None, &[xs]);
    assert!(matches!(
        Thm::reduce_with_limits(
            &len,
            None,
            ReductionLimits {
                max_nat_bits: 0,
                ..Default::default()
            }
        ),
        Err(Error::Limit)
    ));
    let n = Var::new("n", Ty::nat()).unwrap();
    let packed =
        Tm::packed_bytes(Tm::lambda(n.clone(), n.term()), Vec::<u8>::new().into()).unwrap();
    for limits in [
        ReductionLimits {
            max_depth: 0,
            ..Default::default()
        },
        ReductionLimits {
            max_work: 0,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            Thm::packed_expand(&packed, None, limits),
            Err(Error::Limit)
        ));
    }
    let packed = Tm::packed_bytes(Tm::lambda(n.clone(), n.term()), vec![0u8, 255].into()).unwrap();
    assert!(matches!(
        Thm::packed_expand(
            &packed,
            None,
            ReductionLimits {
                max_work: 1,
                ..Default::default()
            }
        ),
        Err(Error::Limit)
    ));
}
