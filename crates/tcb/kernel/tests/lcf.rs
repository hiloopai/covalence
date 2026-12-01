use std::collections::{BTreeMap, BTreeSet};

use covalence_tcb_kernel::{Nat, Thm, Tm, TmKind, Ty, Value, Var};

#[test]
fn theorems_are_store_independent_and_keep_their_sequents() {
    let x = Var::new("x", Ty::nat()).unwrap();
    let reflexive = Thm::refl(&x.term(), None).unwrap();
    let quantified = reflexive.forall_intro(x.clone()).unwrap();
    let instantiated = quantified.forall_elim(&Tm::nat(3u8)).unwrap();
    assert_eq!(instantiated.seq().lhs, Tm::truth());
    assert_eq!(
        instantiated.seq().rhs,
        Tm::eq(vec![Tm::nat(3u8), Tm::nat(3u8)]).unwrap()
    );
    assert_eq!(
        reflexive.symm().unwrap().trans(&reflexive).unwrap(),
        reflexive
    );
}

#[test]
fn named_substitution_avoids_capture_and_repeated_binder_names() {
    let x = Var::new("x", Ty::nat()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let inner = Tm::forall(y.clone(), Tm::eq(vec![x.term(), y.term()]).unwrap()).unwrap();
    let result = inner.substitute(&x, &y.term()).unwrap();
    assert_eq!(result.free_vars(), BTreeSet::from([y.clone()]));
    let TmKind::Forall { var, body } = result.kind() else {
        panic!()
    };
    assert_ne!(var, &y);
    assert_eq!(body, &Tm::eq(vec![y.term(), var.term()]).unwrap());
    let shadow = Tm::forall(x.clone(), Tm::eq(vec![x.term(), x.term()]).unwrap()).unwrap();
    assert_eq!(shadow.substitute(&x, &y.term()).unwrap(), shadow);
    assert!(inner.substitute(&x, &Tm::bool(true)).is_err());
}

#[test]
fn nary_equality_has_a_typed_nonempty_contract_and_selectable_members() {
    assert!(Tm::eq(vec![]).is_err());
    assert!(Tm::eq(vec![Tm::nat(1u8)]).is_err());
    assert!(Tm::eq(vec![Tm::nat(1u8), Tm::bool(true)]).is_err());
    let equation = Tm::eq(vec![Tm::nat(1u8), Tm::nat(2u8), Tm::nat(3u8)]).unwrap();
    let assumed = Thm::id(equation.clone()).unwrap();
    let selected = assumed.eq_select(2, 0).unwrap();
    assert_eq!(selected.seq().lhs, equation);
    assert_eq!(
        selected.seq().rhs,
        Tm::eq(vec![Tm::nat(3u8), Tm::nat(1u8)]).unwrap()
    );
    assert!(assumed.eq_select(3, 0).is_err());
}

#[test]
fn mismatched_contexts_and_binder_rewrite_paths_are_refused() {
    let one = Tm::nat(1u8);
    let p = Var::new("p", Ty::bool()).unwrap().term();
    let q = Var::new("q", Ty::bool()).unwrap().term();
    let a = Thm::refl(&one, Some(&p)).unwrap();
    let b = Thm::refl(&one, Some(&q)).unwrap();
    assert!(a.trans(&b).is_err());
    assert!(Thm::all_intro(&[a.clone(), b]).is_err());
    let x = Var::new("x", Ty::nat()).unwrap();
    let binder = Tm::forall(x.clone(), Tm::eq(vec![one.clone(), x.term()]).unwrap()).unwrap();
    assert!(
        a.rewrite(&binder, &[Value::String("body".into()), Value::Integer(0)])
            .is_err()
    );
    assert!(Thm::refl(&one, Some(&one)).is_err());
}

#[test]
fn type_variables_are_immutable_values_and_substitution_keeps_nominal_types() {
    let alpha = Ty::variable("a").unwrap();
    let function = Ty::function(alpha.clone(), alpha);
    let instantiated = function.instantiate(&BTreeMap::from([("a".into(), Ty::nat())]));
    assert_eq!(instantiated, Ty::function(Ty::nat(), Ty::nat()));
    let argument = Tm::nat(2u8);
    assert!(Tm::app(argument.clone(), argument).is_err());
    assert!(Ty::variable("").is_err());
}

#[test]
fn primitive_recursion_and_beta_reduction_check_types_and_exact_one_step() {
    let index = Var::new("i", Ty::nat()).unwrap();
    let acc = Var::new("r", Ty::nat()).unwrap();
    let step = Tm::lambda(
        index,
        Tm::lambda(acc.clone(), Tm::succ(acc.term()).unwrap()),
    );
    let recurse = Tm::natrec(Tm::nat(4u8), step.clone(), Tm::nat(3u8)).unwrap();
    let reduced = Thm::nat_reduce(&recurse, None).unwrap();
    assert_eq!(
        reduced.seq().rhs,
        Tm::eq(vec![recurse.clone(), Tm::nat(7u8)]).unwrap()
    );
    let single = Thm::natrec_reduce(&recurse, None).unwrap();
    let TmKind::Eq(args) = single.seq().rhs.kind() else {
        panic!()
    };
    assert!(matches!(args[1].kind(), TmKind::App(_, _)));
    let identity = Tm::lambda(acc.clone(), acc.term());
    let app = Tm::app(identity, Tm::nat(3u8)).unwrap();
    assert_eq!(
        Thm::beta(&app, None).unwrap().seq().rhs,
        Tm::eq(vec![app, Tm::nat(3u8)]).unwrap()
    );
    assert!(Tm::natrec(Tm::nat(4u8), step, Tm::bool(true)).is_err());
    assert!(Thm::natrec_reduce(&Tm::nat(3u8), None).is_err());
    assert!(Thm::nat_reduce(&Tm::nat(Nat::from(3u8)), None).is_err());
}

#[test]
fn affine_acceleration_does_not_ignore_a_step_that_uses_the_index() {
    let index = Var::new("i", Ty::nat()).unwrap();
    let acc = Var::new("r", Ty::nat()).unwrap();
    let step = Tm::lambda(
        index.clone(),
        Tm::lambda(acc, Tm::succ(index.term()).unwrap()),
    );
    let recurse = Tm::natrec(Tm::nat(100u8), step, Tm::nat(3u8)).unwrap();
    assert_eq!(
        Thm::nat_reduce(&recurse, None).unwrap().seq().rhs,
        Tm::eq(vec![recurse, Tm::nat(3u8)]).unwrap()
    );
}
