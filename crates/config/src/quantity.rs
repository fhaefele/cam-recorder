//! Quoted quantities such as `"25 ms"`.

use num_bigint::BigUint;

use crate::number::{Decimal, Number};

const MAX_CHARACTERS: usize = 128;

/// A suffix and the factor, as `coefficient * 10^exponent`, that converts it
/// to the unit of the key.
///
/// Every factor is a finite decimal, also those between bytes and MiB, so a
/// conversion is always exact.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Unit {
    pub(crate) suffix: &'static str,
    coefficient: u64,
    exponent: i64,
}

const fn unit(suffix: &'static str, coefficient: u64, exponent: i64) -> Unit {
    Unit {
        suffix,
        coefficient,
        exponent,
    }
}

pub(crate) const FRAMES: &str = "frames";

pub(crate) const RATE: &[Unit] = &[unit("Hz", 1, 0), unit("fps", 1, 0)];
pub(crate) const MICROSECONDS: &[Unit] = &[
    unit("ns", 1, -3),
    unit("us", 1, 0),
    unit("µs", 1, 0),
    unit("ms", 1, 3),
    unit("s", 1, 6),
];
pub(crate) const MILLISECONDS: &[Unit] = &[
    unit("ns", 1, -6),
    unit("us", 1, -3),
    unit("µs", 1, -3),
    unit("ms", 1, 0),
    unit("s", 1, 3),
];
/// Frames, or a duration in seconds.
pub(crate) const WINDOW: &[Unit] = &[
    unit(FRAMES, 1, 0),
    unit("ns", 1, -9),
    unit("us", 1, -6),
    unit("µs", 1, -6),
    unit("ms", 1, -3),
    unit("s", 1, 0),
];
pub(crate) const DECIBEL: &[Unit] = &[unit("dB", 1, 0)];
pub(crate) const DEGREES: &[Unit] = &[unit("deg", 1, 0)];
pub(crate) const PIXELS: &[Unit] = &[unit("px", 1, 0)];
pub(crate) const PERCENT: &[Unit] = &[unit("%", 1, 0)];
pub(crate) const MEBIBYTES: &[Unit] = &[
    // 2^-20 = 5^20 * 10^-20
    unit("B", 5_u64.pow(20), -20),
    unit("KiB", 5_u64.pow(10), -10),
    unit("MiB", 1, 0),
    unit("GiB", 1024, 0),
];

/// Reads a decimal number followed by one of `units`, without an exponent and
/// without anything before or after.
pub(crate) fn parse(text: &str, units: &[Unit]) -> Option<(Number, Unit)> {
    if text.chars().count() > MAX_CHARACTERS {
        return None;
    }
    let end = text.find(|c: char| !matches!(c, '0'..='9' | '+' | '-' | '.'))?;
    let (number, rest) = text.split_at(end);
    let suffix = rest.trim_start_matches([' ', '\t']);
    let unit = units.iter().find(|unit| unit.suffix == suffix)?;
    let factor = Decimal::new(BigUint::from(unit.coefficient), unit.exponent);
    let value = Decimal::parse(number)?.times(&factor);
    Some((value.simplified(), *unit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::number::Actual;

    fn actual(text: &str, units: &[Unit]) -> Option<Actual> {
        parse(text, units).map(|(number, _)| Actual::from(&number))
    }

    #[test]
    fn conversions_are_exact() {
        for (text, units, expected) in [
            ("4000 ns", MICROSECONDS, Actual::Integer("4".into())),
            ("0.1 ns", MICROSECONDS, Actual::Float(0.0001)),
            ("7µs", MILLISECONDS, Actual::Float(0.007)),
            (".5\t s", MILLISECONDS, Actual::Integer("500".into())),
            ("+5. Hz", RATE, Actual::Integer("5".into())),
            ("0.75 GiB", MEBIBYTES, Actual::Integer("768".into())),
            ("524289 KiB", MEBIBYTES, Actual::Float(512.0009765625)),
            (
                "536870913 B",
                MEBIBYTES,
                Actual::Decimal("512.00000095367431640625".into()),
            ),
            ("-0 dB", DECIBEL, Actual::Integer("0".into())),
        ] {
            assert_eq!(actual(text, units), Some(expected), "{text}");
        }
    }

    #[test]
    fn anything_but_number_and_suffix_is_refused() {
        for text in [
            "4",
            "us",
            "",
            " 4 us",
            "4 us ",
            "4 us us",
            "4 US",
            "4e1 us",
            "4 min",
            "4,5 us",
            "--4 us",
            "4-4 us",
            "1.2.3 us",
            ". us",
            // GREEK SMALL LETTER MU looks like the micro sign
            "4 \u{3bc}s",
        ] {
            assert_eq!(actual(text, MICROSECONDS), None, "{text:?}");
        }
        let longest = format!("{}4 us", "0".repeat(MAX_CHARACTERS - 4));
        assert!(actual(&longest, MICROSECONDS).is_some());
        assert!(actual(&format!("0{longest}"), MICROSECONDS).is_none());
    }
}
