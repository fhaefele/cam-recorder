//! Numbers exactly as the operator wrote them.
//!
//! A frame rate of `59.9999999999999999` and one of `60` are the same binary
//! float but give different window lengths, so nothing here goes through `f64`
//! before the last step.

use std::fmt;

use num_bigint::{BigInt, BigUint, Sign};

use crate::float_text;

/// Longer literals are refused, which bounds the work spent on one number.
const MAX_LITERAL_CHARACTERS: usize = 4300;

/// The number behind one key of a session file.
#[derive(Clone, Debug)]
pub(crate) enum Number {
    Integer(BigInt),
    Decimal(Decimal),
    /// Not a number, infinite, or another type of value.
    Unusable,
}

impl Number {
    pub(crate) fn from_integer_literal(digits: &str, radix: u32) -> Self {
        if digits.len() > MAX_LITERAL_CHARACTERS {
            return Self::Unusable;
        }
        BigInt::parse_bytes(digits.as_bytes(), radix).map_or(Self::Unusable, Self::Integer)
    }

    pub(crate) fn from_integer(value: i64) -> Self {
        Self::Integer(BigInt::from(value))
    }

    pub(crate) fn from_float_literal(text: &str) -> Self {
        Decimal::parse(text).map_or(Self::Unusable, Self::Decimal)
    }

    /// The exact decimal that the shortest text of `value` shows.
    pub(crate) fn from_float(value: f64) -> Self {
        if value.is_finite() {
            Self::from_float_literal(&float_text::shortest(value))
        } else {
            Self::Unusable
        }
    }

    /// The nearest binary float, if the number is usable and in range.
    pub(crate) fn to_f64(&self) -> Option<f64> {
        let nearest = match self {
            Self::Integer(value) => value.to_string().parse::<f64>().ok()?,
            Self::Decimal(value) => value.to_f64(),
            Self::Unusable => return None,
        };
        nearest.is_finite().then_some(nearest)
    }

    /// The value of an integer that fits. A decimal such as `3.0` is none.
    pub(crate) fn to_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => i64::try_from(value).ok(),
            Self::Decimal(_) | Self::Unusable => None,
        }
    }

    pub(crate) fn is_negative(&self) -> bool {
        match self {
            Self::Integer(value) => value.sign() == Sign::Minus,
            Self::Decimal(value) => value.is_negative(),
            Self::Unusable => false,
        }
    }

    pub(crate) fn is_below_one(&self) -> bool {
        match self {
            Self::Integer(value) => *value < BigInt::from(1),
            Self::Decimal(value) => value.is_below_one(),
            Self::Unusable => false,
        }
    }

    pub(crate) fn to_decimal(&self) -> Option<Decimal> {
        match self {
            Self::Integer(value) => Some(Decimal {
                negative: value.sign() == Sign::Minus,
                coefficient: value.magnitude().clone(),
                exponent: 0,
            }),
            Self::Decimal(value) => Some(value.clone()),
            Self::Unusable => None,
        }
    }
}

/// `coefficient * 10^exponent` with a sign, which may also be that of `-0.0`.
#[derive(Clone, Debug)]
pub(crate) struct Decimal {
    negative: bool,
    coefficient: BigUint,
    exponent: i64,
}

impl Decimal {
    pub(crate) const fn new(coefficient: BigUint, exponent: i64) -> Self {
        Self {
            negative: false,
            coefficient,
            exponent,
        }
    }

    /// Reads digits with an optional sign, decimal point and exponent.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_LITERAL_CHARACTERS {
            return None;
        }
        let (negative, unsigned) = match text.strip_prefix(['+', '-']) {
            Some(rest) => (text.starts_with('-'), rest),
            None => (false, text),
        };
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
            None => (unsigned, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = [whole, fraction].concat();
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            negative,
            coefficient: BigUint::parse_bytes(digits.as_bytes(), 10)?,
            exponent: exponent.checked_sub(fraction.len() as i64)?,
        })
    }

    pub(crate) fn times(&self, other: &Self) -> Self {
        Self {
            negative: self.negative != other.negative,
            coefficient: &self.coefficient * &other.coefficient,
            exponent: self.exponent.saturating_add(other.exponent),
        }
    }

    /// An integer when the value has no fraction, else the shortest decimal.
    ///
    /// Only for values whose exponent is known to be small.
    pub(crate) fn simplified(self) -> Number {
        if self.is_zero() {
            return Number::Integer(BigInt::ZERO);
        }
        let ten = BigUint::from(10_u8);
        let Self {
            negative,
            mut coefficient,
            mut exponent,
        } = self;
        while exponent < 0 && (&coefficient % &ten) == BigUint::ZERO {
            coefficient /= &ten;
            exponent += 1;
        }
        if exponent < 0 {
            return Number::Decimal(Self {
                negative,
                coefficient,
                exponent,
            });
        }
        let sign = if negative { Sign::Minus } else { Sign::Plus };
        let magnitude = coefficient * power_of_ten(exponent);
        Number::Integer(BigInt::from_biguint(sign, magnitude))
    }

    /// The nearest integer of a value that is not negative. Halves go up.
    ///
    /// Only for values whose exponent is known to be small.
    pub(crate) fn rounded_half_up(&self) -> BigUint {
        if self.exponent >= 0 {
            return &self.coefficient * power_of_ten(self.exponent);
        }
        let divisor = power_of_ten(-self.exponent);
        (&self.coefficient * 2_u8 + &divisor) / (divisor * 2_u8)
    }

    fn is_zero(&self) -> bool {
        self.coefficient == BigUint::ZERO
    }

    fn is_negative(&self) -> bool {
        self.negative && !self.is_zero()
    }

    fn is_below_one(&self) -> bool {
        self.negative || self.is_zero() || self.leading_exponent() < 0
    }

    /// The power of ten of the first digit.
    fn leading_exponent(&self) -> i64 {
        let digits = self.coefficient.to_string().len() as i64;
        self.exponent.saturating_add(digits - 1)
    }

    fn to_f64(&self) -> f64 {
        let sign = if self.negative { "-" } else { "" };
        // The standard library rounds decimal text of any length correctly.
        format!("{sign}{}e{}", self.coefficient, self.exponent)
            .parse()
            .expect("digits with an exponent are a float")
    }

    /// The binary float whose shortest text is exactly this decimal.
    fn as_exact_f64(&self) -> Option<f64> {
        let nearest = self.to_f64();
        if !nearest.is_finite() {
            return None;
        }
        let shown = Self::parse(&float_text::shortest(nearest))?;
        (self.normalized() == shown.normalized()).then_some(nearest)
    }

    /// Digits without trailing zeros and the power of ten of the first digit,
    /// equal for equal values.
    fn normalized(&self) -> (bool, String, i64) {
        let digits = self.coefficient.to_string();
        let digits = digits.trim_end_matches('0');
        if digits.is_empty() {
            return (false, String::new(), 0);
        }
        (self.negative, digits.to_owned(), self.leading_exponent())
    }
}

/// Every digit the operator wrote, with an exponent for very large or small
/// values.
impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.negative { "-" } else { "" };
        let digits = self.coefficient.to_string();
        let leading = self.leading_exponent();
        if self.exponent > 0 || leading < -6 {
            let (first, rest) = digits.split_at(1);
            let point = if rest.is_empty() { "" } else { "." };
            return write!(f, "{sign}{first}{point}{rest}E{leading:+}");
        }
        let decimals = self.exponent.unsigned_abs() as usize;
        if decimals == 0 {
            return write!(f, "{sign}{digits}");
        }
        let padded = format!("{digits:0>width$}", width = decimals + 1);
        let (whole, fraction) = padded.split_at(padded.len() - decimals);
        write!(f, "{sign}{whole}.{fraction}")
    }
}

fn power_of_ten(exponent: i64) -> BigUint {
    let exponent = u32::try_from(exponent).expect("callers bound the exponent");
    BigUint::from(10_u8).pow(exponent)
}

/// The value reported with a refused setting.
#[derive(Clone, Debug, PartialEq)]
pub enum Actual {
    /// The key is missing or holds something that is not a finite number.
    Unusable,
    /// An integer in decimal digits, which may exceed 64 bits.
    Integer(String),
    Float(f64),
    /// A decimal that no binary float shows exactly.
    Decimal(String),
    /// An integer too long to print.
    WideInteger {
        bits: u64,
    },
}

impl Actual {
    const MAX_PRINTED_BITS: u64 = 2048;
}

impl From<&Number> for Actual {
    fn from(number: &Number) -> Self {
        match number {
            Number::Unusable => Self::Unusable,
            Number::Integer(value) if value.bits() > Self::MAX_PRINTED_BITS => {
                Self::WideInteger { bits: value.bits() }
            }
            Number::Integer(value) => Self::Integer(value.to_string()),
            Number::Decimal(value) => match value.as_exact_f64() {
                Some(float) => Self::Float(float),
                None => Self::Decimal(value.to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn decimal(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    #[test]
    fn literals_keep_every_digit() {
        assert_eq!(
            decimal("0.99999999999999999").to_string(),
            "0.99999999999999999"
        );
        assert_eq!(decimal("-12.50").to_string(), "-12.50");
        assert_eq!(decimal("+3E+5").to_string(), "3E+5");
        assert_eq!(decimal("1.25e-9").to_string(), "1.25E-9");
        assert!(decimal("0.99999999999999999").is_below_one());
        assert!(!decimal("1.00").is_below_one());
        for text in ["", ".", "-", "1e", "e5", "1.2.3", "1 ", "inf", "nan", "0x1"] {
            assert!(Decimal::parse(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn extreme_exponents_cost_nothing_and_keep_their_sign() {
        let tiny = decimal("-1e-999999999999999999");
        assert!(tiny.is_negative() && tiny.is_below_one());
        assert_eq!(tiny.to_f64(), 0.0);
        let huge = decimal("1e999999999999999999");
        assert!(!huge.is_below_one());
        assert_eq!(Number::Decimal(huge.clone()).to_f64(), None);
        assert_eq!(
            Actual::from(&Number::Decimal(huge)),
            Actual::Decimal("1E+999999999999999999".to_owned())
        );
        assert!(Decimal::parse("1e99999999999999999999").is_none());
        assert!(Decimal::parse(&"9".repeat(MAX_LITERAL_CHARACTERS + 1)).is_none());
    }

    #[test]
    fn reported_values_are_exact() {
        for (text, actual) in [
            ("90.0", Actual::Float(90.0)),
            ("1e-310", Actual::Float(1e-310)),
            (
                "0.999999999999999999",
                Actual::Decimal("0.999999999999999999".to_owned()),
            ),
        ] {
            assert_eq!(Actual::from(&Number::from_float_literal(text)), actual);
        }
        let wide = Number::from_integer_literal(&"f".repeat(600), 16);
        assert_eq!(Actual::from(&wide), Actual::WideInteger { bits: 2400 });
    }

    proptest! {
        #[test]
        fn products_and_rounding_match_integer_arithmetic(
            left in 0_u64..10_u64.pow(12),
            right in 0_u64..10_u64.pow(12),
            left_places in 0_usize..10,
            right_places in 0_usize..10,
        ) {
            let with_point = |value: u64, places: usize| {
                let digits = format!("{value:0>width$}", width = places + 1);
                let (whole, fraction) = digits.split_at(digits.len() - places);
                decimal(&format!("{whole}.{fraction}"))
            };
            let product = with_point(left, left_places).times(&with_point(right, right_places));
            let scale = 10_u128.pow((left_places + right_places) as u32);
            let expected = (2 * u128::from(left) * u128::from(right) + scale) / (2 * scale);
            prop_assert_eq!(product.rounded_half_up(), BigUint::from(expected));
        }
    }
}
