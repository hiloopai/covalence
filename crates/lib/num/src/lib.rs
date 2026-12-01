// SPDX-FileCopyrightText: 2026 Nucleus contributors
// SPDX-License-Identifier: CC0-1.0
// Adapted from imbrem/nucleus crates/data/num; see README.md for provenance.

//! Exact natural and integer values with private arbitrary-precision storage.
//!
//! Canonical bytes are independent of the arithmetic implementation. [`Nat`]
//! uses minimal unsigned big-endian magnitude bytes; zero is empty. [`Int`]
//! uses an empty encoding for zero and a sign byte followed by a nonzero
//! canonical magnitude otherwise: `1` for positive, `2` for negative.
//!
//! Arithmetic is exact. Callers executing untrusted work must separately limit
//! input sizes and computation: decoding limits do not bound multiplication or
//! exponentiation.

#![deny(missing_docs)]

use std::fmt;
use std::ops::{Add, Mul, Neg, Sub};
use std::str::FromStr;

use covalence_lib_error::snafu::{self, Snafu};
use num_bigint::{BigInt, BigUint, Sign};
use num_integer::Integer;
use num_traits::ToPrimitive;

/// Default maximum accepted canonical encoding size: one MiB.
pub const DEFAULT_MAX_BYTES: usize = 1024 * 1024;

/// A byte-length bound checked before constructing an arbitrary-precision value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeLimit {
    max_bytes: usize,
}

impl DecodeLimit {
    /// Creates a byte-length bound, including any sign byte.
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        Self { max_bytes }
    }

    /// Returns the maximum accepted encoding length.
    #[must_use]
    pub const fn max_bytes(self) -> usize {
        self.max_bytes
    }
}

impl Default for DecodeLimit {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BYTES)
    }
}

/// A canonical integer decoding error.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Snafu)]
#[snafu(crate_root(snafu))]
pub enum DecodeError {
    /// Input exceeded the caller's byte limit.
    #[snafu(display("integer encoding is {actual} bytes; limit is {limit}"))]
    LimitExceeded {
        /// Actual encoding length.
        actual: usize,
        /// Maximum accepted encoding length.
        limit: usize,
    },
    /// The representation was not the unique encoding of its value.
    #[snafu(display("integer encoding is not canonical"))]
    NonCanonical,
}

/// A partial arithmetic operation is undefined for these operands.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Snafu)]
#[snafu(crate_root(snafu))]
pub enum ArithmeticError {
    /// Natural-number subtraction would produce a negative value.
    #[snafu(display("natural-number subtraction would be negative"))]
    NegativeResult,
    /// A zero divisor was supplied.
    #[snafu(display("division by zero"))]
    DivisionByZero,
}

/// A value is outside the destination primitive's range or sign domain.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Snafu)]
#[snafu(crate_root(snafu))]
#[snafu(display("value is outside the destination type's range"))]
pub struct PrimitiveConversionError;

/// Text is not decimal ASCII digits, with an optional minus sign for [`Int`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Snafu)]
#[snafu(crate_root(snafu))]
#[snafu(display("expected decimal ASCII digits"))]
pub struct ParseDecimalError;

/// An arbitrary-precision nonnegative mathematical integer.
#[derive(Clone, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Nat(BigUint);

impl Nat {
    /// Zero.
    pub const ZERO: Self = Self(BigUint::ZERO);

    /// Returns whether this value is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == BigUint::ZERO
    }

    /// Number of significant bits; zero has no significant bits.
    #[must_use]
    pub fn bits(&self) -> u64 {
        self.0.bits()
    }

    /// Exact exponentiation. Zero to the zero power is one.
    ///
    /// The primitive exponent is a computation interface, not a bound on the
    /// mathematical value represented by this type.
    #[must_use]
    pub fn pow(&self, exponent: u32) -> Self {
        Self(self.0.pow(exponent))
    }

    /// Returns unique unsigned big-endian magnitude bytes.
    ///
    /// Zero is empty. Nonzero values have no leading zero byte.
    #[must_use]
    pub fn to_canonical_bytes(&self) -> Vec<u8> {
        if self.is_zero() {
            Vec::new()
        } else {
            self.0.to_bytes_be()
        }
    }

    /// Decodes canonical unsigned big-endian magnitude bytes.
    ///
    /// # Errors
    ///
    /// Rejects leading zero bytes and input exceeding [`DEFAULT_MAX_BYTES`].
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        Self::from_canonical_bytes_with_limit(bytes, DecodeLimit::default())
    }

    /// Decodes canonical bytes with a caller-selected resource bound.
    ///
    /// # Errors
    ///
    /// Rejects leading zero bytes and input exceeding the limit.
    pub fn from_canonical_bytes_with_limit(
        bytes: &[u8],
        limit: DecodeLimit,
    ) -> Result<Self, DecodeError> {
        check_limit(bytes, limit)?;
        if bytes.first() == Some(&0) {
            return Err(DecodeError::NonCanonical);
        }
        Ok(Self(BigUint::from_bytes_be(bytes)))
    }

    /// Subtracts exactly, requiring a nonnegative result.
    ///
    /// # Errors
    ///
    /// Returns [`ArithmeticError::NegativeResult`] when `rhs > self`.
    pub fn checked_sub(&self, rhs: &Self) -> Result<Self, ArithmeticError> {
        if self < rhs {
            Err(ArithmeticError::NegativeResult)
        } else {
            Ok(Self(&self.0 - &rhs.0))
        }
    }

    /// Returns the exact quotient and remainder.
    ///
    /// # Errors
    ///
    /// Returns [`ArithmeticError::DivisionByZero`] for a zero divisor.
    pub fn div_rem(&self, rhs: &Self) -> Result<(Self, Self), ArithmeticError> {
        if rhs.is_zero() {
            return Err(ArithmeticError::DivisionByZero);
        }
        let (quotient, remainder) = self.0.div_rem(&rhs.0);
        Ok((Self(quotient), Self(remainder)))
    }
}

/// An arbitrary-precision signed mathematical integer.
#[derive(Clone, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Int(BigInt);

impl Int {
    /// Zero.
    pub const ZERO: Self = Self(BigInt::ZERO);

    /// Returns whether this value is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == BigInt::ZERO
    }

    /// Number of significant magnitude bits.
    #[must_use]
    pub fn bits(&self) -> u64 {
        self.0.bits()
    }

    /// Returns the nonnegative magnitude.
    #[must_use]
    pub fn magnitude(&self) -> Nat {
        Nat(self.0.magnitude().clone())
    }

    /// Exact exponentiation by a natural exponent. Zero to the zero is one.
    #[must_use]
    pub fn pow(&self, exponent: u32) -> Self {
        Self(self.0.pow(exponent))
    }

    /// Returns canonical sign-and-magnitude bytes.
    ///
    /// Zero is empty. Otherwise the first byte is `1` for positive or `2` for
    /// negative, followed by a nonempty unsigned big-endian magnitude without
    /// leading zero bytes.
    #[must_use]
    pub fn to_canonical_bytes(&self) -> Vec<u8> {
        let (sign, magnitude) = self.0.to_bytes_be();
        if sign == Sign::NoSign {
            return Vec::new();
        }
        let mut bytes = Vec::with_capacity(magnitude.len() + 1);
        bytes.push(if sign == Sign::Plus { 1 } else { 2 });
        bytes.extend(magnitude);
        bytes
    }

    /// Decodes canonical sign-and-magnitude bytes.
    ///
    /// # Errors
    ///
    /// Rejects invalid sign bytes, zero magnitudes, leading zeros, and input
    /// exceeding [`DEFAULT_MAX_BYTES`].
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        Self::from_canonical_bytes_with_limit(bytes, DecodeLimit::default())
    }

    /// Decodes canonical bytes with a caller-selected resource bound.
    ///
    /// # Errors
    ///
    /// Rejects noncanonical encodings and input exceeding the limit.
    pub fn from_canonical_bytes_with_limit(
        bytes: &[u8],
        limit: DecodeLimit,
    ) -> Result<Self, DecodeError> {
        check_limit(bytes, limit)?;
        let Some((&sign, magnitude)) = bytes.split_first() else {
            return Ok(Self::ZERO);
        };
        if magnitude.is_empty() || magnitude.first() == Some(&0) {
            return Err(DecodeError::NonCanonical);
        }
        let sign = match sign {
            1 => Sign::Plus,
            2 => Sign::Minus,
            _ => return Err(DecodeError::NonCanonical),
        };
        Ok(Self(BigInt::from_bytes_be(sign, magnitude)))
    }

    /// Returns quotient and remainder, truncating the quotient toward zero.
    ///
    /// # Errors
    ///
    /// Returns [`ArithmeticError::DivisionByZero`] for a zero divisor.
    pub fn div_rem(&self, rhs: &Self) -> Result<(Self, Self), ArithmeticError> {
        if rhs.is_zero() {
            return Err(ArithmeticError::DivisionByZero);
        }
        let (quotient, remainder) = self.0.div_rem(&rhs.0);
        Ok((Self(quotient), Self(remainder)))
    }
}

fn check_limit(bytes: &[u8], limit: DecodeLimit) -> Result<(), DecodeError> {
    if bytes.len() > limit.max_bytes {
        Err(DecodeError::LimitExceeded {
            actual: bytes.len(),
            limit: limit.max_bytes,
        })
    } else {
        Ok(())
    }
}

fn decimal_digits(text: &str) -> Result<(), ParseDecimalError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        Err(ParseDecimalError)
    } else {
        Ok(())
    }
}

impl FromStr for Nat {
    type Err = ParseDecimalError;

    /// Parses decimal ASCII digits. Leading zeros are accepted and normalized.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        decimal_digits(text)?;
        BigUint::parse_bytes(text.as_bytes(), 10)
            .map(Self)
            .ok_or(ParseDecimalError)
    }
}

impl FromStr for Int {
    type Err = ParseDecimalError;

    /// Parses decimal ASCII digits with an optional minus sign.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let magnitude = text.strip_prefix('-').unwrap_or(text);
        decimal_digits(magnitude)?;
        BigInt::parse_bytes(text.as_bytes(), 10)
            .map(Self)
            .ok_or(ParseDecimalError)
    }
}

macro_rules! impl_format {
    ($($type:ty),+ $(,)?) => {$(
        impl fmt::Display for $type {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, formatter)
            }
        }

        impl fmt::Debug for $type {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, formatter)
            }
        }
    )+};
}
impl_format!(Nat, Int);

macro_rules! impl_unsigned {
    ($(($type:ty, $method:ident)),+ $(,)?) => {$(
        impl From<$type> for Nat {
            fn from(value: $type) -> Self {
                Self(BigUint::from(value))
            }
        }

        impl From<$type> for Int {
            fn from(value: $type) -> Self {
                Self(BigInt::from(value))
            }
        }

        impl TryFrom<&Nat> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: &Nat) -> Result<Self, Self::Error> {
                value.0.$method().ok_or(PrimitiveConversionError)
            }
        }

        impl TryFrom<Nat> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: Nat) -> Result<Self, Self::Error> {
                Self::try_from(&value)
            }
        }

        impl TryFrom<&Int> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: &Int) -> Result<Self, Self::Error> {
                value.0.$method().ok_or(PrimitiveConversionError)
            }
        }

        impl TryFrom<Int> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: Int) -> Result<Self, Self::Error> {
                Self::try_from(&value)
            }
        }
    )+};
}
impl_unsigned!(
    (u8, to_u8),
    (u16, to_u16),
    (u32, to_u32),
    (u64, to_u64),
    (u128, to_u128),
    (usize, to_usize),
);

macro_rules! impl_signed {
    ($(($type:ty, $method:ident)),+ $(,)?) => {$(
        impl From<$type> for Int {
            fn from(value: $type) -> Self {
                Self(BigInt::from(value))
            }
        }

        impl TryFrom<$type> for Nat {
            type Error = PrimitiveConversionError;

            fn try_from(value: $type) -> Result<Self, Self::Error> {
                BigUint::try_from(value)
                    .map(Self)
                    .map_err(|_| PrimitiveConversionError)
            }
        }

        impl TryFrom<&Nat> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: &Nat) -> Result<Self, Self::Error> {
                value.0.$method().ok_or(PrimitiveConversionError)
            }
        }

        impl TryFrom<Nat> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: Nat) -> Result<Self, Self::Error> {
                Self::try_from(&value)
            }
        }

        impl TryFrom<&Int> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: &Int) -> Result<Self, Self::Error> {
                value.0.$method().ok_or(PrimitiveConversionError)
            }
        }

        impl TryFrom<Int> for $type {
            type Error = PrimitiveConversionError;

            fn try_from(value: Int) -> Result<Self, Self::Error> {
                Self::try_from(&value)
            }
        }
    )+};
}
impl_signed!(
    (i8, to_i8),
    (i16, to_i16),
    (i32, to_i32),
    (i64, to_i64),
    (i128, to_i128),
    (isize, to_isize),
);

impl From<Nat> for Int {
    fn from(value: Nat) -> Self {
        Self(BigInt::from(value.0))
    }
}

impl From<&Nat> for Int {
    fn from(value: &Nat) -> Self {
        Self(BigInt::from(value.0.clone()))
    }
}

impl TryFrom<Int> for Nat {
    type Error = PrimitiveConversionError;

    fn try_from(value: Int) -> Result<Self, Self::Error> {
        Self::try_from(&value)
    }
}

impl TryFrom<&Int> for Nat {
    type Error = PrimitiveConversionError;

    fn try_from(value: &Int) -> Result<Self, Self::Error> {
        value
            .0
            .to_biguint()
            .map(Self)
            .ok_or(PrimitiveConversionError)
    }
}

macro_rules! impl_arithmetic {
    ($type:ident) => {
        impl Add for &$type {
            type Output = $type;

            fn add(self, rhs: Self) -> Self::Output {
                $type(&self.0 + &rhs.0)
            }
        }

        impl Mul for &$type {
            type Output = $type;

            fn mul(self, rhs: Self) -> Self::Output {
                $type(&self.0 * &rhs.0)
            }
        }
    };
}
impl_arithmetic!(Nat);
impl_arithmetic!(Int);

impl Sub for &Int {
    type Output = Int;

    fn sub(self, rhs: Self) -> Self::Output {
        Int(&self.0 - &rhs.0)
    }
}

impl Neg for &Int {
    type Output = Int;

    fn neg(self) -> Self::Output {
        Int(-&self.0)
    }
}
