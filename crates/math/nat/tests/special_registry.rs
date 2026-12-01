use covalence_cas_memory::MemoryCas;
use covalence_math_nat::{
    BoolDefinitions, InstallError, Nat, NatDefinitions, StandardDefinitions, bool_literal, literal,
    special,
};
use covalence_tcb_kernel::{Definition, ReductionLimits, Thm, Tm, TmKind, Ty, Value, define};

fn decode(cas: &MemoryCas, value: &serde_json::Value) -> Tm {
    Tm::decode(cas, &Value::from_json(&value.to_string()).unwrap()).unwrap()
}

fn installed(cas: &MemoryCas) -> (StandardDefinitions, Vec<Definition>) {
    let mut checked = vec![];
    let standard = StandardDefinitions::install(|body| {
        let body = Tm::decode(cas, &Value::from_json(body)?)?;
        let definition = define(cas, &body)?;
        let cid = definition.cid.to_string();
        checked.push(definition);
        Ok::<_, covalence_tcb_kernel::Error>(cid)
    })
    .unwrap();
    (standard, checked)
}

#[test]
fn canonical_builder_definition_identity_matches_checked_alpha_identity() {
    use covalence_math_nat::variable;
    fn lambda(var: &serde_json::Value, body: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"$type":"vc.cov.tm#lambda","var":var,"body":body})
    }
    let cas = MemoryCas::default();
    let x = variable("left_display_name");
    let y = variable("right_display_name");
    let first = lambda(&x, x.clone());
    let second = lambda(&y, y.clone());
    let first_cid = special::definition_value(first.clone()).cid().unwrap();
    let second_cid = special::definition_value(second.clone()).cid().unwrap();
    assert_eq!(first_cid, second_cid);
    for body in [first, second] {
        let checked = define(&cas, &decode(&cas, &body)).unwrap();
        assert_eq!(checked.cid, first_cid.into());
    }

    let open = lambda(&x, y.clone());
    assert_ne!(
        special::definition_value(open.clone()).cid().unwrap(),
        first_cid
    );
    assert!(define(&cas, &decode(&cas, &open)).is_err());
    let outer = lambda(&x, lambda(&y, x.clone()));
    let inner = lambda(&x, lambda(&y, y.clone()));
    assert_ne!(
        special::definition_value(outer).cid().unwrap(),
        special::definition_value(inner).cid().unwrap()
    );
}

fn reduces(cas: &MemoryCas, expression: serde_json::Value, expected: Tm) {
    let term = decode(cas, &expression);
    let theorem = Thm::reduce(&term, None)
        .unwrap_or_else(|error| panic!("reduction failed for {expression}: {error:?}"));
    assert_eq!(theorem.seq().lhs, Tm::truth());
    let TmKind::Eq(terms) = theorem.seq().rhs.kind() else {
        panic!("expected checked equality");
    };
    assert_eq!(terms, &[term, expected]);
}

#[test]
fn installed_definition_and_constant_term_addresses_match_the_distinct_registry_domains() {
    let cas = MemoryCas::default();
    let (_, checked) = installed(&cas);
    let addresses = [
        (special::ADD_DEF_CID, special::ADD_TM_CID),
        (special::MUL_DEF_CID, special::MUL_TM_CID),
        (special::EXP_DEF_CID, special::EXP_TM_CID),
        (special::AND_DEF_CID, special::AND_TM_CID),
        (special::IMP_DEF_CID, special::IMP_TM_CID),
        (special::NOT_DEF_CID, special::NOT_TM_CID),
        (special::OR_DEF_CID, special::OR_TM_CID),
        (special::IF_BOOL_DEF_CID, special::IF_BOOL_TM_CID),
        (special::IF_NAT_DEF_CID, special::IF_NAT_TM_CID),
        (special::PRED_DEF_CID, special::PRED_TM_CID),
        (special::SUB_DEF_CID, special::SUB_TM_CID),
        (special::ZERO_TEST_DEF_CID, special::ZERO_TEST_TM_CID),
        (special::DIV_DEF_CID, special::DIV_TM_CID),
    ];
    assert_eq!(checked.len(), addresses.len());
    for (definition, (def_cid, term_cid)) in checked.iter().zip(addresses) {
        assert_eq!(definition.cid, def_cid.into());
        assert_eq!(definition.constant.value().cid().unwrap(), term_cid);
        assert_ne!(def_cid, term_cid);
        assert!(definition.constant.free_vars().is_empty());
        assert_eq!(definition.equation.seq().lhs, Tm::truth());
    }
}

#[test]
fn inclusive_numerals_and_exp_expression_tables_are_canonical_checked_terms() {
    let cas = MemoryCas::default();
    NatDefinitions::install(|body| {
        define(&cas, &decode(&cas, &serde_json::from_str(body).unwrap()))
            .map(|definition| definition.cid.to_string())
    })
    .unwrap();
    assert_eq!(Ty::bool().value().cid().unwrap(), special::BOOL_CID);
    assert_eq!(Ty::nat().value().cid().unwrap(), special::NAT_CID);
    assert_eq!(Tm::bool(true).value().cid().unwrap(), special::TRUE_CID);
    assert_eq!(Tm::bool(false).value().cid().unwrap(), special::FALSE_CID);
    assert_eq!(special::NAT_LITERAL_CIDS.len(), 257);
    assert_eq!(special::POWERS_OF_TWO_CIDS.len(), 257);
    for n in 0..=256_u16 {
        let canonical_literal = special::value(literal(&Nat::from(n)));
        let canonical_power = special::power_of_two(n);
        for (rhs, expected) in [
            (
                &canonical_literal,
                special::NAT_LITERAL_CIDS[usize::from(n)],
            ),
            (
                &canonical_power,
                special::POWERS_OF_TWO_CIDS[usize::from(n)],
            ),
        ] {
            let actual = rhs.cid().unwrap();
            assert_eq!(actual.codec(), special::Multicodec::DAG_CBOR);
            assert_eq!(actual.hash(), special::Multicodec::BLAKE3);
            assert_eq!(actual.digest(), expected.digest());
            assert_eq!(actual, expected, "table index {n}");
        }
        let numeral = Tm::decode(&cas, &canonical_literal).unwrap();
        assert_eq!(
            numeral.value().cid().unwrap(),
            special::numeral_cid(n).unwrap()
        );
        let expression = Tm::decode(&cas, &canonical_power).unwrap();
        assert_eq!(expression.ty(), &Ty::nat());
        assert!(expression.free_vars().is_empty());
        assert_eq!(
            expression.value().cid().unwrap(),
            special::power_of_two_cid(n).unwrap()
        );
        assert!(matches!(expression.kind(), TmKind::App(_, _)));
        assert_ne!(
            special::power_of_two_cid(n).unwrap(),
            Tm::nat(Nat::from(2_u8).pow(u32::from(n)))
                .value()
                .cid()
                .unwrap()
        );
    }
    assert_eq!(special::numeral_cid(257), None);
    assert_eq!(special::power_of_two_cid(257), None);
    assert_ne!(special::NAT_CID, special::NAT_LITERAL_CIDS[0]);
    for n in [0, 256] {
        assert_eq!(
            special::numeral_cid(n),
            Some(special::NAT_LITERAL_CIDS[usize::from(n)])
        );
        assert_eq!(
            special::power_of_two_cid(n),
            Some(special::POWERS_OF_TWO_CIDS[usize::from(n)])
        );
    }
    assert!(Nat::from_canonical_bytes(&[0]).is_err());
    assert!(Nat::from_canonical_bytes(&[0, 1]).is_err());
    for (decimal, expected) in [("000", 0), ("000256", 256)] {
        let normalized: Nat = decimal.parse().unwrap();
        assert_eq!(
            special::value(literal(&normalized)).cid().unwrap(),
            special::numeral_cid(expected).unwrap()
        );
    }
    assert_eq!(Nat::from(0_u8).to_canonical_bytes(), Vec::<u8>::new());
    assert_eq!(Nat::from(256_u16).to_canonical_bytes(), [1, 0]);
}

#[test]
fn selected_power_expressions_reduce_including_two_to_the_256() {
    let cas = MemoryCas::default();
    NatDefinitions::install(|body| {
        define(&cas, &decode(&cas, &serde_json::from_str(body).unwrap()))
            .map(|definition| definition.cid.to_string())
    })
    .unwrap();
    for n in [0, 8, 256] {
        let expression = Tm::decode(&cas, &special::power_of_two(n)).unwrap();
        let theorem =
            Thm::reduce_with_limits(&expression, None, ReductionLimits::default()).unwrap();
        let TmKind::Eq(terms) = theorem.seq().rhs.kind() else {
            panic!("expected equality");
        };
        assert_eq!(
            terms,
            &[expression, Tm::nat(Nat::from(2_u8).pow(u32::from(n)))]
        );
    }
}

#[test]
fn total_arithmetic_and_boolean_definitions_compute_from_their_checked_bodies() {
    let cas = MemoryCas::default();
    let (std, _) = installed(&cas);
    let n = |i: u8| literal(&Nat::from(i));
    for (a, b, result) in [(3, 5, 0_u8), (5, 3, 2), (0, 0, 0)] {
        reduces(&cas, std.sub(&n(a), &n(b)), Tm::nat(Nat::from(result)));
    }
    for (arg, result) in [(0, 0_u8), (1, 0), (7, 6)] {
        reduces(&cas, std.pred(&n(arg)), Tm::nat(Nat::from(result)));
    }
    for (a, b, result) in [
        (7, 3, 2_u8),
        (7, 0, 0),
        (0, 3, 0),
        (7, 1, 7),
        (6, 3, 2),
        (2, 3, 0),
    ] {
        reduces(&cas, std.div(&n(a), &n(b)), Tm::nat(Nat::from(result)));
    }
    reduces(&cas, std.is_zero(&n(0)), Tm::bool(true));
    reduces(&cas, std.is_zero(&n(3)), Tm::bool(false));
    reduces(
        &cas,
        std.naturals.exp(&n(0), &n(0)),
        Tm::nat(Nat::from(1_u8)),
    );
    for p in [false, true] {
        let lhs = bool_literal(p);
        reduces(&cas, std.booleans.not(&lhs), Tm::bool(!p));
        reduces(
            &cas,
            std.booleans.if_nat(&lhs, &n(3), &n(5)),
            Tm::nat(Nat::from(if p { 3_u8 } else { 5_u8 })),
        );
        for q in [false, true] {
            let rhs = bool_literal(q);
            reduces(&cas, std.booleans.and(&lhs, &rhs), Tm::bool(p && q));
            reduces(&cas, std.booleans.or(&lhs, &rhs), Tm::bool(p || q));
            reduces(&cas, std.booleans.imp(&lhs, &rhs), Tm::bool(!p || q));
            reduces(
                &cas,
                std.booleans.if_bool(&lhs, &rhs, &bool_literal(!q)),
                Tm::bool(if p { q } else { !q }),
            );
        }
    }
}

#[test]
fn installation_rejects_changed_and_malformed_callback_identities_before_dependencies() {
    for claimed in ["not a cid".to_owned(), special::MUL_DEF_CID.to_string()] {
        let mut calls = 0;
        let result = NatDefinitions::install(|_| {
            calls += 1;
            Ok::<_, std::convert::Infallible>(claimed.clone())
        });
        assert_eq!(calls, 1);
        assert!(
            matches!(result,Err(InstallError::Identity {expected,actual})
            if expected==special::ADD_DEF_CID && actual==claimed)
        );
    }
    let mut calls = 0;
    let result = BoolDefinitions::install(|_| {
        calls += 1;
        Ok::<_, std::convert::Infallible>(special::OR_DEF_CID.to_string())
    });
    assert_eq!(calls, 1);
    assert!(
        matches!(result,Err(InstallError::Identity {expected,..}) if expected==special::AND_DEF_CID)
    );
}

#[test]
fn insufficient_limits_grant_no_arithmetic_result() {
    let cas = MemoryCas::default();
    let (standard, _) = installed(&cas);
    let expression = decode(
        &cas,
        &standard.div(&literal(&Nat::from(7_u8)), &literal(&Nat::from(3_u8))),
    );
    let too_small = ReductionLimits {
        max_work: 1,
        ..ReductionLimits::default()
    };
    assert!(matches!(
        Thm::reduce_with_limits(&expression, None, too_small),
        Err(covalence_tcb_kernel::Error::Limit)
    ));
}

#[test]
fn successfully_naming_precomputed_ids_does_not_supply_missing_definition_content() {
    let ids = [
        special::ADD_DEF_CID,
        special::MUL_DEF_CID,
        special::EXP_DEF_CID,
    ];
    let mut cursor = 0;
    let standard = NatDefinitions::install(|_| {
        let cid = ids[cursor];
        cursor += 1;
        Ok::<_, std::convert::Infallible>(cid.to_string())
    })
    .unwrap();
    let empty = MemoryCas::default();
    assert!(
        Tm::decode(
            &empty,
            &Value::from_json(&standard.add_symbol.to_string()).unwrap()
        )
        .is_err()
    );
    assert!(
        Tm::decode(
            &empty,
            &Value::from_json(&standard.mul_symbol.to_string()).unwrap()
        )
        .is_err()
    );
    assert!(
        Tm::decode(
            &empty,
            &Value::from_json(&standard.pow_symbol.to_string()).unwrap()
        )
        .is_err()
    );
}
