use std::str::FromStr;

use covalence_lib_num::{
    ArithmeticError, DecodeError, DecodeLimit, Int, Nat, PrimitiveConversionError,
};

#[test]
fn canonical_naturals_cover_zero_and_byte_boundaries() {
    for (number, bytes) in [
        (0_u16, vec![]),
        (1, vec![1]),
        (127, vec![127]),
        (128, vec![128]),
        (255, vec![255]),
        (256, vec![1, 0]),
        (65535, vec![255, 255]),
    ] {
        let value = Nat::from(number);
        assert_eq!(value.to_canonical_bytes(), bytes);
        assert_eq!(Nat::from_canonical_bytes(&bytes).unwrap(), value);
    }
    for bytes in [&[0][..], &[0, 1], &[0, 255], &[0, 0]] {
        assert_eq!(
            Nat::from_canonical_bytes(bytes),
            Err(DecodeError::NonCanonical)
        );
    }
}

#[test]
fn arbitrary_precision_results_have_known_bytes_and_decimal_values() {
    let two = Nat::from(2_u8);
    let power = two.pow(256);
    let mut expected = vec![0; 33];
    expected[0] = 1;
    assert_eq!(power.to_canonical_bytes(), expected);
    assert_eq!(power.bits(), 257);
    assert_eq!(
        power.to_string(),
        "115792089237316195423570985008687907853269984665640564039457584007913129639936"
    );
    assert_eq!(u128::try_from(&power), Err(PrimitiveConversionError));

    let previous = power.checked_sub(&Nat::from(1_u8)).unwrap();
    assert_eq!(previous.to_canonical_bytes(), vec![255; 32]);
    assert_eq!(&previous + &Nat::from(1_u8), power);
    assert_eq!(Nat::from_canonical_bytes(&expected).unwrap(), power);
    assert_eq!(Nat::from_str(&power.to_string()).unwrap(), power);
    let product = &power * &Nat::from(3_u8);
    assert_eq!(
        product.div_rem(&power).unwrap(),
        (Nat::from(3_u8), Nat::ZERO)
    );
}

#[test]
fn canonical_integers_have_one_sign_and_magnitude_encoding() {
    for (number, bytes) in [
        (0_i16, vec![]),
        (1, vec![1, 1]),
        (-1, vec![2, 1]),
        (128, vec![1, 128]),
        (-128, vec![2, 128]),
        (256, vec![1, 1, 0]),
        (-256, vec![2, 1, 0]),
    ] {
        let value = Int::from(number);
        assert_eq!(value.to_canonical_bytes(), bytes);
        assert_eq!(Int::from_canonical_bytes(&bytes).unwrap(), value);
    }
    for bytes in [
        &[0][..],
        &[1],
        &[2],
        &[3, 1],
        &[0, 1],
        &[1, 0],
        &[2, 0],
        &[1, 0, 1],
        &[2, 0, 1],
    ] {
        assert_eq!(
            Int::from_canonical_bytes(bytes),
            Err(DecodeError::NonCanonical)
        );
    }
}

#[test]
fn accepted_short_encodings_are_unique() {
    // Every accepted two-byte signed encoding must preserve its exact bytes;
    // all other sign/magnitude combinations are rejected, never normalized.
    for sign in 0..=u8::MAX {
        for magnitude in 0..=u8::MAX {
            let bytes = [sign, magnitude];
            match Int::from_canonical_bytes(&bytes) {
                Ok(value) => {
                    assert!(sign == 1 || sign == 2);
                    assert_ne!(magnitude, 0);
                    assert_eq!(value.to_canonical_bytes(), bytes);
                }
                Err(error) => {
                    assert!(sign != 1 && sign != 2 || magnitude == 0);
                    assert_eq!(error, DecodeError::NonCanonical);
                }
            }
        }
    }
}

#[test]
fn decode_limits_count_sign_bytes_and_permit_empty_zero() {
    assert_eq!(
        Nat::from_canonical_bytes_with_limit(&[], DecodeLimit::new(0)).unwrap(),
        Nat::ZERO
    );
    assert_eq!(
        Int::from_canonical_bytes_with_limit(&[], DecodeLimit::new(0)).unwrap(),
        Int::ZERO
    );
    assert_eq!(
        Nat::from_canonical_bytes_with_limit(&[0, 1], DecodeLimit::new(1)),
        Err(DecodeError::LimitExceeded {
            actual: 2,
            limit: 1,
        })
    );
    assert_eq!(
        Int::from_canonical_bytes_with_limit(&[1, 1], DecodeLimit::new(1)),
        Err(DecodeError::LimitExceeded {
            actual: 2,
            limit: 1,
        })
    );
}

#[test]
fn primitive_and_cross_domain_conversions_are_exact() {
    let max = Nat::from(u128::MAX);
    assert_eq!(u128::try_from(&max).unwrap(), u128::MAX);
    assert_eq!(u128::try_from(max.clone()).unwrap(), u128::MAX);
    let too_large = &max + &Nat::from(1_u8);
    assert_eq!(u128::try_from(&too_large), Err(PrimitiveConversionError));
    assert_eq!(Nat::try_from(-1_i128), Err(PrimitiveConversionError));
    assert_eq!(
        i8::try_from(&Nat::from(128_u8)),
        Err(PrimitiveConversionError)
    );
    assert_eq!(
        u8::try_from(&Int::from(-1_i8)),
        Err(PrimitiveConversionError)
    );
    assert_eq!(i128::try_from(&Int::from(i128::MIN)).unwrap(), i128::MIN);
    assert_eq!(i128::try_from(&Int::from(i128::MAX)).unwrap(), i128::MAX);
    assert_eq!(
        i128::try_from(&Int::from(u128::MAX)),
        Err(PrimitiveConversionError)
    );
    assert_eq!(Nat::try_from(Int::from(&too_large)).unwrap(), too_large);
    assert_eq!(
        Nat::try_from(Int::from(-1_i8)),
        Err(PrimitiveConversionError)
    );
}

#[test]
fn decimal_text_is_normalized_without_loose_syntax() {
    assert_eq!(Nat::from_str("00000128").unwrap().to_string(), "128");
    assert_eq!(Int::from_str("-00000128").unwrap().to_string(), "-128");
    assert_eq!(Int::from_str("-0").unwrap(), Int::ZERO);
    assert_eq!(Nat::ZERO.to_string(), "0");
    for text in ["", "+1", " 1", "1 ", "1_000", "1.0", "١", "1e2"] {
        assert!(Nat::from_str(text).is_err(), "accepted Nat {text:?}");
        assert!(Int::from_str(text).is_err(), "accepted Int {text:?}");
    }
    for text in ["-", "--1", "-+1", "- 1", "-1_000"] {
        assert!(Int::from_str(text).is_err(), "accepted Int {text:?}");
    }
    assert!(Nat::from_str("-1").is_err());
}

#[test]
fn partial_arithmetic_and_signed_results_are_explicit() {
    let one = Nat::from(1_u8);
    let two = Nat::from(2_u8);
    assert_eq!(one.checked_sub(&two), Err(ArithmeticError::NegativeResult));
    assert_eq!(one.checked_sub(&one).unwrap(), Nat::ZERO);
    assert_eq!(
        one.div_rem(&Nat::ZERO),
        Err(ArithmeticError::DivisionByZero)
    );
    assert_eq!(Nat::ZERO.pow(0), one);

    let large = Int::from(Nat::from(2_u8).pow(256));
    let negative = -&large;
    assert_eq!(&negative + &large, Int::ZERO);
    assert_eq!(negative.pow(2), large.pow(2));
    assert_eq!(&Int::from(1_i8) - &large, -&(&large - &Int::from(1_i8)));
    assert_eq!(negative.magnitude(), Nat::from(2_u8).pow(256));
    assert_eq!(
        Int::from(-7_i8).div_rem(&Int::from(3_i8)).unwrap(),
        (Int::from(-2_i8), Int::from(-1_i8))
    );
    assert_eq!(
        large.div_rem(&Int::ZERO),
        Err(ArithmeticError::DivisionByZero)
    );
}

#[test]
fn multi_limb_division_preserves_quotient_remainder_and_truncation_signs() {
    let two = Nat::from(2_u8);
    let divisor = &two.pow(257) + &Nat::from(12345_u16);
    let quotient = &two.pow(193) + &Nat::from(987_u16);
    let remainder = &two.pow(128) + &Nat::from(35_u8);
    let dividend = &(&divisor * &quotient) + &remainder;
    assert_eq!(
        dividend.div_rem(&divisor).unwrap(),
        (quotient.clone(), remainder.clone())
    );
    assert_eq!(
        remainder.div_rem(&divisor).unwrap(),
        (Nat::ZERO, remainder.clone())
    );

    let dividend = Int::from(dividend);
    let divisor = Int::from(divisor);
    let quotient = Int::from(quotient);
    let remainder = Int::from(remainder);
    for negative_dividend in [false, true] {
        for negative_divisor in [false, true] {
            let lhs = if negative_dividend {
                -&dividend
            } else {
                dividend.clone()
            };
            let rhs = if negative_divisor {
                -&divisor
            } else {
                divisor.clone()
            };
            let expected_quotient = if negative_dividend != negative_divisor {
                -&quotient
            } else {
                quotient.clone()
            };
            let expected_remainder = if negative_dividend {
                -&remainder
            } else {
                remainder.clone()
            };
            let (actual_quotient, actual_remainder) = lhs.div_rem(&rhs).unwrap();
            assert_eq!(actual_quotient, expected_quotient);
            assert_eq!(actual_remainder, expected_remainder);
            assert_eq!(&(&actual_quotient * &rhs) + &actual_remainder, lhs);
            assert!(actual_remainder.magnitude() < rhs.magnitude());
        }
    }
}
