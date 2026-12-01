use std::collections::{BTreeMap, BTreeSet};

use covalence_tcb_kernel::{Error, ReductionLimits, Thm, Tm, TmKind, Ty, Var};

fn eq(left: Tm, right: Tm) -> Tm {
    Tm::eq(vec![left, right]).unwrap()
}

#[test]
fn boolean_modus_ponens_checks_endpoints_and_exact_contexts() {
    let p = Var::new("p", Ty::bool()).unwrap().term();
    let q = Var::new("q", Ty::bool()).unwrap().term();
    let context = Tm::all(vec![eq(p.clone(), q.clone()), p.clone()]).unwrap();
    let assumption = Thm::id(context.clone()).unwrap();
    let equation = assumption.all_elim(0).unwrap();
    let premise = assumption.all_elim(1).unwrap();
    let result = equation.eq_mp(&premise).unwrap();
    assert_eq!(result.seq().lhs, context);
    assert_eq!(result.seq().rhs, q.clone());
    assert!(equation.eq_mp(&Thm::id(p.clone()).unwrap()).is_err());
    assert!(
        equation
            .eq_mp(&Thm::truth(Some(&context)).unwrap())
            .is_err()
    );
    assert!(
        Thm::refl(&Tm::nat(1u8), Some(&p))
            .unwrap()
            .eq_mp(&Thm::id(p).unwrap())
            .is_err()
    );
}

#[test]
fn deduction_and_weakening_preserve_nested_assumptions() {
    let gamma = Var::new("g", Ty::bool()).unwrap().term();
    let p = Var::new("p", Ty::bool()).unwrap().term();
    let context = Tm::all(vec![gamma.clone(), p.clone()]).unwrap();
    let p_proof = Thm::id(context.clone()).unwrap().all_elim(1).unwrap();
    let result = Thm::deduct_antisym(&p_proof, &p_proof).unwrap();
    assert_eq!(result.seq().lhs, gamma);
    assert_eq!(result.seq().rhs, eq(p.clone(), p.clone()));
    let weakened = result.weaken(&p).unwrap();
    assert_eq!(weakened.seq().lhs, context);
    assert_eq!(weakened.seq().rhs, result.seq().rhs);
    let flat = Thm::id(p).unwrap();
    assert!(Thm::deduct_antisym(&p_proof, &flat).is_err());
    let three = Tm::all(vec![gamma.clone(), Tm::bool(true), Tm::bool(true)]).unwrap();
    let wrong = Thm::id(three).unwrap().all_elim(0).unwrap();
    assert!(Thm::deduct_antisym(&wrong, &wrong).is_err());
}

#[test]
fn boolean_cases_require_both_literal_instances_and_freshness() {
    let p = Var::new("p", Ty::bool()).unwrap();
    let proposition = eq(p.term(), p.term());
    let true_case = Thm::refl(&Tm::bool(true), None).unwrap();
    let false_case = Thm::refl(&Tm::bool(false), None).unwrap();
    let theorem = Thm::bool_cases(&p, &proposition, &true_case, &false_case).unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    assert_eq!(theorem.seq().rhs, proposition);
    assert!(Thm::bool_cases(&p, &Tm::bool(false), &true_case, &false_case).is_err());
    let dependent_true = Thm::refl(&Tm::bool(true), Some(&p.term())).unwrap();
    let dependent_false = Thm::refl(&Tm::bool(false), Some(&p.term())).unwrap();
    assert!(Thm::bool_cases(&p, &proposition, &dependent_true, &dependent_false).is_err());
    let n = Var::new("n", Ty::nat()).unwrap();
    assert!(Thm::bool_cases(&n, &proposition, &true_case, &false_case).is_err());
}

#[test]
fn congruence_and_extensionality_reject_capture_and_context_mismatch() {
    let x = Var::new("x", Ty::nat()).unwrap();
    let f = Var::new("f", Ty::function(Ty::nat(), Ty::nat()))
        .unwrap()
        .term();
    let g = Var::new("g", Ty::function(Ty::nat(), Ty::nat()))
        .unwrap()
        .term();
    let context = eq(f.clone(), g.clone());
    let functions = Thm::id(context.clone()).unwrap();
    let argument = Thm::refl(&x.term(), Some(&context)).unwrap();
    let applications = functions.app_cong(&argument).unwrap();
    assert_eq!(applications.fun_ext(&x).unwrap().seq().rhs, context);
    assert!(
        functions
            .app_cong(&Thm::refl(&x.term(), None).unwrap())
            .is_err()
    );
    assert!(
        Thm::refl(&x.term(), Some(&eq(x.term(), x.term())))
            .unwrap()
            .lambda_cong(x.clone())
            .is_err()
    );
    let abstraction = Thm::refl(&x.term(), None)
        .unwrap()
        .lambda_cong(x.clone())
        .unwrap();
    assert_eq!(
        abstraction.seq().rhs,
        eq(
            Tm::lambda(x.clone(), x.term()),
            Tm::lambda(x.clone(), x.term())
        )
    );
    let dependent = Tm::lambda(x.clone(), Tm::app(f, x.term()).unwrap());
    let assumption = eq(
        Tm::app(dependent.clone(), x.term()).unwrap(),
        Tm::app(g, x.term()).unwrap(),
    );
    assert!(Thm::id(assumption).unwrap().fun_ext(&x).is_err());
}

#[test]
fn extensionality_checks_both_functions_even_without_assumptions() {
    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let identity = Tm::lambda(y.clone(), y.term());
    let depends_on_x = Tm::lambda(y, x.term());
    let left = Tm::app(identity.clone(), x.term()).unwrap();
    let right = Tm::app(depends_on_x.clone(), x.term()).unwrap();
    // Both functions agree at x, but identity and the constant-x function are
    // unequal in general. Checking only the context or one function is unsound.
    let pointwise = Thm::beta(&left, None)
        .unwrap()
        .trans(&Thm::beta(&right, None).unwrap().symm().unwrap())
        .unwrap();
    assert_eq!(pointwise.seq().lhs, Tm::truth());
    assert_eq!(pointwise.seq().rhs, eq(left, right));
    assert!(pointwise.fun_ext(&x).is_err());
    assert!(pointwise.symm().unwrap().fun_ext(&x).is_err());

    // The same occurrence spelling is safe when bound inside both functions.
    let bound_identity = Tm::lambda(x.clone(), x.term());
    let application = Tm::app(bound_identity.clone(), x.term()).unwrap();
    let result = Thm::refl(&application, None).unwrap().fun_ext(&x).unwrap();
    assert_eq!(result.seq().rhs, eq(bound_identity.clone(), bound_identity));
}

#[test]
fn choice_uses_a_checked_witness_and_keeps_its_assumptions() {
    let n = Var::new("n", Ty::nat()).unwrap();
    let body = eq(n.term(), Tm::nat(0u8));
    let witness = Tm::nat(0u8);
    let gamma = Var::new("p", Ty::bool()).unwrap().term();
    let premise = Thm::refl(&witness, Some(&gamma)).unwrap();
    let chosen = premise.choose(&n, &body, &witness).unwrap();
    assert_eq!(chosen.seq().lhs, gamma);
    assert_eq!(
        chosen.seq().rhs,
        eq(
            Tm::select(n.clone(), body.clone()).unwrap(),
            witness.clone()
        )
    );
    assert!(premise.choose(&n, &body, &Tm::nat(1u8)).is_err());
    assert!(premise.choose(&n, &Tm::bool(false), &witness).is_err());
    assert!(premise.choose(&n, &body, &Tm::bool(true)).is_err());
}

#[test]
fn theorem_type_instantiation_avoids_capture_after_types_merge() {
    let a = Ty::variable("A").unwrap();
    let b = Ty::variable("B").unwrap();
    let bound = Var::new("x", a).unwrap();
    let free = Var::new("x", b).unwrap();
    let term = Tm::lambda(bound.clone(), free.term());
    let theorem = Thm::refl(&term, None).unwrap();
    let instantiated = theorem
        .instantiate_types(&BTreeMap::from([
            ("A".into(), Ty::nat()),
            ("B".into(), Ty::nat()),
        ]))
        .unwrap();
    assert_eq!(
        instantiated.seq().rhs.free_vars(),
        BTreeSet::from([Var::new("x", Ty::nat()).unwrap()])
    );
    let TmKind::Eq(args) = instantiated.seq().rhs.kind() else {
        panic!()
    };
    let TmKind::Lambda { var, body } = args[0].kind() else {
        panic!()
    };
    assert_ne!(var, &Var::new("x", Ty::nat()).unwrap());
    assert_eq!(body, &Var::new("x", Ty::nat()).unwrap().term());
}

#[test]
fn literal_computation_does_not_decide_symbolic_equality() {
    let p = Var::new("p", Ty::bool()).unwrap().term();
    let q = Var::new("q", Ty::bool()).unwrap().term();
    assert!(Thm::reduce(&eq(p.clone(), q), None).is_err());
    let empty = Tm::truth();
    assert_eq!(
        Thm::reduce(&empty, None).unwrap().seq().rhs,
        eq(empty, Tm::bool(true))
    );
    let unequal = eq(Tm::nat(2u8), Tm::nat(3u8));
    assert_eq!(
        Thm::reduce(&unequal, None).unwrap().seq().rhs,
        eq(unequal, Tm::bool(false))
    );
    let conjunction = Tm::all(vec![p, Tm::bool(false)]).unwrap();
    assert_eq!(
        Thm::reduce(&conjunction, None).unwrap().seq().rhs,
        eq(conjunction, Tm::bool(false))
    );
}

#[test]
fn execution_limits_fail_without_becoming_logical_evidence() {
    let term = Tm::succ(Tm::nat(1u8)).unwrap();
    for limits in [
        ReductionLimits {
            max_work: 0,
            ..Default::default()
        },
        ReductionLimits {
            max_depth: 1,
            ..Default::default()
        },
        ReductionLimits {
            max_nat_bits: 1,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            Thm::reduce_with_limits(&term, None, limits),
            Err(Error::Limit)
        ));
    }
    let i = Var::new("i", Ty::nat()).unwrap();
    let r = Var::new("r", Ty::nat()).unwrap();
    let body = Tm::if_then_else(
        Tm::eq(vec![i.term(), Tm::nat(0u8)]).unwrap(),
        r.term(),
        i.term(),
    )
    .unwrap();
    let step = Tm::lambda(i.clone(), Tm::lambda(r, body));
    let recursion = Tm::natrec(Tm::nat(0u8), step, Tm::nat(2u8)).unwrap();
    assert!(matches!(
        Thm::reduce_with_limits(
            &recursion,
            None,
            ReductionLimits {
                max_unaccelerated_recursions: 1,
                ..Default::default()
            }
        ),
        Err(Error::Limit)
    ));
    let unused = Tm::if_then_else(Tm::bool(true), Tm::nat(0u8), term).unwrap();
    let selected = Thm::reduce_with_limits(
        &unused,
        None,
        ReductionLimits {
            max_nat_bits: 0,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(selected.seq().rhs, eq(unused, Tm::nat(0u8)));
}

#[test]
fn curried_applications_select_a_branch_before_normalizing_the_function_body() {
    let a = Var::new("a", Ty::nat()).unwrap();
    let b = Var::new("b", Ty::bool()).unwrap();
    let oversized = Tm::succ(Tm::nat(255u16)).unwrap();
    let body = Tm::if_then_else(b.term(), a.term(), oversized.clone()).unwrap();
    let function = Tm::lambda(a, Tm::lambda(b.clone(), body));
    let partially_applied = Tm::app(function, Tm::nat(7u8)).unwrap();
    let application = Tm::app(partially_applied.clone(), Tm::bool(true)).unwrap();
    let limits = ReductionLimits {
        max_nat_bits: 8,
        ..Default::default()
    };
    assert_eq!(
        Thm::reduce_with_limits(&application, None, limits)
            .unwrap()
            .seq()
            .rhs,
        eq(application, Tm::nat(7u8))
    );
    let other_branch = Tm::app(partially_applied, Tm::bool(false)).unwrap();
    assert!(matches!(
        Thm::reduce_with_limits(&other_branch, None, limits),
        Err(Error::Limit)
    ));
    let symbolic = Tm::if_then_else(b.term(), oversized.clone(), oversized).unwrap();
    assert!(matches!(
        Thm::reduce_with_limits(&symbolic, None, limits),
        Err(Error::Invalid { .. })
    ));
}
