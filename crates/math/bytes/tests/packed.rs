use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelLimits, KernelSession, ReductionLimits, Tm, TmKind, Ty, Value};
use covalence_math_bytes::{
    at, byte_literal, byte_type, bytes_literal, bytes_type, cat, len, prove_subtype,
    try_byte_literal, try_bytes_literal,
};
use covalence_math_nat::{Nat, StandardDefinitions, literal};
use serde_json::json;

fn installed(limits: KernelLimits) -> (Arc<MemoryCas>, KernelSession) {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::with_limits(cas.clone(), limits);
    StandardDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string()))
        .unwrap();
    prove_subtype(|step| {
        session
            .submit_json(step)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap();
    (cas, session)
}

fn value(syntax: serde_json::Value) -> Value {
    Value::from_json(&syntax.to_string()).unwrap()
}

fn result(session: &mut KernelSession, syntax: serde_json::Value) -> Tm {
    let proof = session
        .submit_json(&json!({"$type":"vc.cov.proof#termReduce", "term":syntax}).to_string())
        .unwrap()
        .proof;
    let theorem = session.theorem(&proof).unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    let TmKind::Eq(args) = theorem.seq().rhs.kind() else {
        panic!("expected equality");
    };
    args.last().unwrap().clone()
}

#[test]
fn packed_empty_boundaries_and_interpretation_have_byte_type_and_exact_replayed_sequents() {
    let (cas, mut session) = installed(KernelLimits::default());
    let ty = Ty::decode(cas.as_ref(), &value(bytes_type())).unwrap();
    let element = Ty::decode(cas.as_ref(), &value(byte_type())).unwrap();
    let mut proofs = vec![];
    for bytes in [vec![], vec![0], vec![255], vec![0, 255, 1, 254]] {
        let syntax = bytes_literal(&bytes);
        let canonical = value(syntax.clone());
        let text = canonical.to_json().unwrap();
        assert!(text.contains("\"$bytes\""));
        assert!(!text.contains('='));
        let term = Tm::decode(cas.as_ref(), &canonical).unwrap();
        assert_eq!(term.ty(), &ty);
        let TmKind::Bytes { value: payload, .. } = term.kind() else {
            panic!("expected packed payload");
        };
        assert_eq!(payload.as_ref(), bytes.as_slice());
        let proof = session
            .submit_json(&json!({"$type":"vc.cov.proof#packedExpand", "term":syntax}).to_string())
            .unwrap();
        let expected = Tm::list(
            element.clone(),
            bytes
                .iter()
                .map(|byte| Tm::decode(cas.as_ref(), &value(byte_literal(*byte))).unwrap())
                .collect(),
        )
        .unwrap();
        let theorem = session.theorem(&proof.proof).unwrap();
        assert_eq!(theorem.seq().lhs, Tm::truth());
        assert_eq!(theorem.seq().rhs, Tm::eq(vec![term, expected]).unwrap());
        proofs.push((proof.proof, proof.judgment));
        assert_eq!(
            result(&mut session, len(&bytes_literal(&bytes))),
            Tm::nat(Nat::from(bytes.len()))
        );
    }
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        fresh
            .insert_block(
                Value::decode(fact.bytes()).unwrap().cid().unwrap().into(),
                fact.bytes().clone(),
            )
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for (proof, judgment) in proofs {
        assert_eq!(fresh.replay(&proof).unwrap().judgment, judgment);
    }
}

#[test]
fn indexing_cat_and_mixed_list_interpretation_preserve_octets_without_modulo() {
    let (cas, mut session) = installed(KernelLimits::default());
    let left = bytes_literal(&[0, 255]);
    let right = bytes_literal(&[1, 254]);
    for (index, expected) in [(0_u16, 0_u8), (1, 255), (2, 1), (3, 254)] {
        let term = at(&cat(&left, &right), &literal(&Nat::from(index)));
        let actual = result(&mut session, term);
        let expected = Tm::decode(cas.as_ref(), &value(byte_literal(expected))).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            actual.ty(),
            &Ty::decode(cas.as_ref(), &value(byte_type())).unwrap()
        );
    }
    let concatenated = result(&mut session, cat(&left, &right));
    assert_eq!(
        concatenated,
        Tm::decode(cas.as_ref(), &value(bytes_literal(&[0, 255, 1, 254]))).unwrap()
    );
    let ordinary = covalence_math_list::list(&byte_type(), &[byte_literal(1), byte_literal(254)]);
    let mixed = result(&mut session, cat(&left, &ordinary));
    let expected = covalence_math_list::list(
        &byte_type(),
        &[
            byte_literal(0),
            byte_literal(255),
            byte_literal(1),
            byte_literal(254),
        ],
    );
    assert_eq!(mixed, Tm::decode(cas.as_ref(), &value(expected)).unwrap());
    let before = session.checked_len();
    for bad in [
        at(&left, &literal(&Nat::from(2_u8))),
        at(&bytes_literal(&[]), &literal(&Nat::ZERO)),
    ] {
        assert!(
            session
                .submit_json(&json!({"$type":"vc.cov.proof#termReduce", "term":bad}).to_string())
                .is_err()
        );
        assert_eq!(session.checked_len(), before);
    }
    assert!(try_byte_literal(&Nat::from(256_u16)).is_err());
    assert!(try_bytes_literal(&[Nat::ZERO, Nat::from(256_u16)]).is_err());
    assert_eq!(
        try_bytes_literal(&[Nat::ZERO, Nat::from(255_u16)]).unwrap(),
        left
    );
    // The logical abstraction remains total, without converting 256 to zero.
    let arbitrary_abs = covalence_math_bytes::abstraction(&literal(&Nat::from(256_u16)));
    let decoded = Tm::decode(cas.as_ref(), &value(arbitrary_abs)).unwrap();
    assert_ne!(
        decoded,
        Tm::decode(cas.as_ref(), &value(byte_literal(0))).unwrap()
    );
    assert!(covalence_tcb_kernel::Thm::reduce(&decoded, None).is_err());
}

#[test]
fn big_buffers_stay_packed_and_have_bounded_operations_and_expansion() {
    let (_, mut session) = installed(KernelLimits::default());
    let bytes = (0..131_072).map(|i| (i % 256) as u8).collect::<Vec<_>>();
    let packed = bytes_literal(&bytes);
    assert_eq!(
        result(&mut session, len(&packed)),
        Tm::nat(Nat::from(bytes.len()))
    );
    let final_byte = result(
        &mut session,
        at(&packed, &literal(&Nat::from(bytes.len() - 1))),
    );
    assert_eq!(final_byte, session.term(&value(byte_literal(255))).unwrap());
    let both = result(&mut session, cat(&packed, &packed));
    let TmKind::Bytes { value, .. } = both.kind() else {
        panic!("cat should retain packed payload");
    };
    assert_eq!(value.len(), bytes.len() * 2);
    let before = session.checked_len();
    assert!(
        session
            .submit_json(&json!({"$type":"vc.cov.proof#packedExpand", "term":packed}).to_string())
            .is_err()
    );
    assert_eq!(session.checked_len(), before);
    let profile = KernelLimits {
        reduction: ReductionLimits {
            max_list_elements: 200_000,
            ..ReductionLimits::default()
        },
        ..KernelLimits::default()
    };
    let (_, mut bounded) = installed(profile);
    assert!(
        bounded
            .submit_json(
                &json!({"$type":"vc.cov.proof#termReduce", "term":cat(&packed, &packed)})
                    .to_string()
            )
            .is_err()
    );
}

#[test]
fn packed_interpretation_rejects_wrong_function_types_free_interpretations_and_malformed_payloads()
{
    let (_, session) = installed(KernelLimits::default());
    let valid = bytes_literal(&[0, 255]);
    let mut wrong = valid.clone();
    wrong["value"] = json!([0, 255]);
    assert!(session.term(&value(wrong)).is_err());
    let mut wrong = valid.clone();
    wrong["abs"] = covalence_math_nat::typed_variable(
        "untrusted",
        covalence_math_nat::arrow(covalence_math_nat::nat_type(), byte_type()),
    );
    assert!(session.term(&value(wrong)).is_err());
    let mut wrong = valid;
    wrong["abs"] = covalence_math_nat::typed_variable(
        "wrong_domain",
        covalence_math_nat::arrow(covalence_math_nat::bool_type(), byte_type()),
    );
    assert!(session.term(&value(wrong)).is_err());
    assert!(Value::from_json("{\"$bytes\":\"AA==\"}").is_err());
}
