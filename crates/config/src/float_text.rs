//! Text forms of binary floats that recordings already in use depend on.

/// The shortest text that reads back as `value`, in the layout of Python.
///
/// The SHA-256 of a session covers this text, so `60.0`, `1e-05` and `1e+16`
/// must not become `60`, `0.00001` or `1e16`. The value must be finite.
pub(crate) fn shortest(value: f64) -> String {
    let (sign, digits, exponent) = parts(&shortest_scientific(value));
    if !(-4..16).contains(&exponent) {
        return scientific(sign, digits, exponent);
    }
    let text = positional(sign, digits, exponent);
    if text.contains('.') {
        text
    } else {
        text + ".0"
    }
}

/// The fewest digits that read back as `value`, and of those the nearest.
///
/// The standard library rounds up when two texts are equally near, as `.2` and
/// `.3` are for 905583741634086.25. Python takes the even digit.
fn shortest_scientific(value: f64) -> String {
    let shortest = format!("{value:e}");
    let decimals = shortest
        .split_once('e')
        .and_then(|(mantissa, _)| mantissa.split_once('.'))
        .map_or(0, |(_, fraction)| fraction.len());
    let nearest = format!("{value:.decimals$e}");
    if nearest.parse() == Ok(value) {
        nearest
    } else {
        shortest
    }
}

/// `value` with at most 15 significant digits and no trailing zeros, such as
/// `60` or `59.94`. The value must be finite.
pub(crate) fn fifteen_digits(value: f64) -> String {
    let (sign, digits, exponent) = parts(&format!("{value:.14e}"));
    let digits = match digits.trim_end_matches('0') {
        "" => "0".to_owned(),
        digits => digits.to_owned(),
    };
    if (-4..15).contains(&exponent) {
        positional(sign, digits, exponent)
    } else {
        scientific(sign, digits, exponent)
    }
}

/// Sign, digits without a point, and the power of ten of the first digit.
fn parts(scientific: &str) -> (&'static str, String, i32) {
    let (sign, unsigned) = match scientific.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", scientific),
    };
    let (mantissa, exponent) = unsigned
        .split_once('e')
        .expect("scientific notation of a finite float has an exponent");
    let exponent = exponent
        .parse()
        .expect("the exponent of a float is a small integer");
    (sign, mantissa.replace('.', ""), exponent)
}

fn scientific(sign: &str, digits: String, exponent: i32) -> String {
    let (first, rest) = digits.split_at(1);
    let point = if rest.is_empty() { "" } else { "." };
    let direction = if exponent < 0 { '-' } else { '+' };
    let exponent = exponent.unsigned_abs();
    format!("{sign}{first}{point}{rest}e{direction}{exponent:02}")
}

fn positional(sign: &str, digits: String, exponent: i32) -> String {
    let Ok(exponent) = usize::try_from(exponent) else {
        let zeros = "0".repeat(exponent.unsigned_abs() as usize - 1);
        return format!("{sign}0.{zeros}{digits}");
    };
    let whole = exponent + 1;
    if digits.len() <= whole {
        return format!("{sign}{digits:0<whole$}");
    }
    let (whole, fraction) = digits.split_at(whole);
    format!("{sign}{whole}.{fraction}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn shortest_text_switches_notation_where_python_does() {
        for (value, text) in [
            (60.0, "60.0"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (59.94, "59.94"),
            (-3.0, "-3.0"),
            (0.0001, "0.0001"),
            (0.00012, "0.00012"),
            (0.00001, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (1e15, "1000000000000000.0"),
            (1_234_567_890_123_456.0, "1234567890123456.0"),
            (1e16, "1e+16"),
            (123_456_789_012_345_680.0, "1.2345678901234568e+17"),
            (1e-310, "1e-310"),
            (5e-324, "5e-324"),
            // The nearest text of 16 digits ends in 4 and is another float.
            (2_f64.powi(-1017), "7.120236347223045e-307"),
            (905_583_741_634_086.0 + 0.25, "905583741634086.2"),
            (905_583_741_634_086.0 + 0.75, "905583741634086.8"),
            (f64::MAX, "1.7976931348623157e+308"),
        ] {
            assert_eq!(shortest(value), text);
        }
    }

    #[test]
    fn fifteen_digits_hide_binary_noise() {
        for (value, text) in [
            (60.0, "60"),
            (100.0, "100"),
            (59.94, "59.94"),
            (0.1 + 0.2, "0.3"),
            (0.00001, "1e-05"),
            (999_999_999_999_999.9, "1e+15"),
            (1_234_567_890_123_456.0, "1.23456789012346e+15"),
            (1_000_000_000_000_005.0, "1e+15"),
        ] {
            assert_eq!(fifteen_digits(value), text);
        }
    }

    proptest! {
        #[test]
        fn shortest_text_reads_back_as_the_same_float(value in proptest::num::f64::ANY) {
            prop_assume!(value.is_finite());
            let read: f64 = shortest(value).parse().unwrap();
            prop_assert_eq!(read.to_bits(), value.to_bits());
        }
    }
}
