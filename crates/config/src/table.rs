//! Typed access to the tables of a session file, with the path of every key.

use num_bigint::BigInt;
use toml::de::{DeTable, DeValue};

use crate::{
    error::{Bounds, ConfigError},
    json,
    number::{Actual, Decimal, Number},
    quantity::{self, Unit},
};

const MAX_SHOWN_KEYS: usize = 10;
const MAX_SHOWN_CHARACTERS: usize = 64;

/// A table and its name, also if the document leaves the table out. The
/// document itself has an empty name.
#[derive(Clone, Copy)]
pub(crate) struct Table<'a> {
    name: &'a str,
    entries: Option<&'a DeTable<'a>>,
}

impl<'a> Table<'a> {
    pub(crate) const fn document(entries: &'a DeTable<'a>) -> Self {
        Self {
            name: "",
            entries: Some(entries),
        }
    }

    pub(crate) fn table(&self, name: &'a str) -> Result<Table<'a>, ConfigError> {
        let entries = match self.get(name) {
            None => None,
            Some(DeValue::Table(entries)) => Some(entries),
            Some(_) => return Err(self.not_a_table(name)),
        };
        Ok(Table { name, entries })
    }

    pub(crate) fn required_table(&self, name: &'a str) -> Result<Table<'a>, ConfigError> {
        let table = self.table(name)?;
        if table.is_present() {
            Ok(table)
        } else {
            Err(self.not_a_table(name))
        }
    }

    pub(crate) const fn is_present(&self) -> bool {
        self.entries.is_some()
    }

    fn not_a_table(&self, name: &str) -> ConfigError {
        ConfigError::new(self.path(name), "must be a TOML table")
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub(crate) fn entry(&self, key: &str) -> Entry<'a> {
        Entry {
            path: self.path(key),
            value: self.get(key),
        }
    }

    /// The full path of `key`. A key too long to be any supported one is cut.
    fn path(&self, key: &str) -> String {
        if key.chars().nth(MAX_SHOWN_CHARACTERS).is_some() {
            let start: String = key.chars().take(MAX_SHOWN_CHARACTERS - 1).collect();
            return self.path(&(start + "…"));
        }
        let bare = !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        let key = if bare {
            key.to_owned()
        } else {
            json::string(key)
        };
        if self.name.is_empty() {
            key
        } else {
            format!("{}.{key}", self.name)
        }
    }

    pub(crate) fn refuse_unknown_keys(&self, supported: &[&str]) -> Result<(), ConfigError> {
        let mut unknown: Vec<&str> = self
            .entries
            .into_iter()
            .flat_map(DeTable::keys)
            .map(|key| key.get_ref().as_ref())
            .filter(|key| !supported.contains(key))
            .collect();
        unknown.sort_unstable();
        let shown = unknown.len().min(MAX_SHOWN_KEYS);
        let paths: Vec<String> = unknown[..shown].iter().map(|key| self.path(key)).collect();
        match paths.as_slice() {
            [] => Ok(()),
            [path] => Err(ConfigError::new(path, "is not a supported key")),
            [first, ..] => {
                let more = match unknown.len() - shown {
                    0 => String::new(),
                    more => format!(" and {more} more"),
                };
                Err(ConfigError::with_message(
                    first,
                    format!("{}{more} are not supported keys", paths.join(", ")),
                ))
            }
        }
    }

    fn get(&self, key: &str) -> Option<&'a DeValue<'a>> {
        self.entries?
            .iter()
            .find(|(name, _)| name.get_ref() == key)
            .map(|(_, value)| value.get_ref())
    }
}

/// A key that may be present, with its full path.
pub(crate) struct Entry<'a> {
    path: String,
    value: Option<&'a DeValue<'a>>,
}

impl<'a> Entry<'a> {
    /// This key, or `other` if this one is absent.
    pub(crate) fn or(self, other: Entry<'a>) -> Self {
        if self.value.is_none() && other.value.is_some() {
            other
        } else {
            self
        }
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn refuse(&self, problem: &str) -> ConfigError {
        ConfigError::new(&self.path, problem)
    }

    /// A string with at least one character. Without a default it is required.
    pub(crate) fn text(&self, default: Option<&str>) -> Result<String, ConfigError> {
        let text = match self.value {
            None => default,
            Some(DeValue::String(text)) => Some(text.as_ref()),
            Some(_) => None,
        };
        match text {
            Some(text) if !text.is_empty() => Ok(text.to_owned()),
            _ => Err(self.refuse("must be a non-empty string")),
        }
    }

    pub(crate) fn flag(&self, default: bool) -> Result<bool, ConfigError> {
        match self.value {
            None => Ok(default),
            Some(DeValue::Boolean(flag)) => Ok(*flag),
            Some(_) => Err(self.refuse("must be a boolean")),
        }
    }

    pub(crate) fn array(&self) -> Option<Vec<Number>> {
        let values = self.value?.as_array()?;
        Some(
            values
                .iter()
                .map(|value| literal(value.get_ref()))
                .collect(),
        )
    }

    pub(crate) fn float(
        &self,
        units: &[Unit],
        limits: FloatLimits,
        default: f64,
    ) -> Result<f64, ConfigError> {
        match self.number(units)? {
            None => Ok(default),
            Some(number) => limits.check(&self.path, &number),
        }
    }

    pub(crate) fn integer(
        &self,
        units: &[Unit],
        limits: IntegerLimits,
        default: i64,
    ) -> Result<i64, ConfigError> {
        match self.number(units)? {
            None => Ok(default),
            Some(number) => limits.check(&self.path, &number),
        }
    }

    /// A window given in frames or as a duration at the exact declared rate.
    ///
    /// Durations are the only values that are ever rounded, to the nearest
    /// frame with halves going up.
    pub(crate) fn frames(&self, frame_rate: &Decimal, minimum: i64) -> Result<i64, ConfigError> {
        let limits = IntegerLimits::at_least(minimum, quantity::FRAMES);
        let Some(DeValue::String(text)) = self.value else {
            let number = self.value.map_or(Number::Unusable, literal);
            return limits.check(&self.path, &number);
        };
        let (number, unit) = self.quantity(text, quantity::WINDOW)?;
        let in_frames = unit.suffix == quantity::FRAMES;
        if number.is_negative() {
            let unit = if in_frames { quantity::FRAMES } else { "s" };
            let bounds = Bounds {
                minimum: Some(0),
                ..Bounds::default()
            };
            return Err(self.refuse("must not be negative").measured(
                Actual::from(&number),
                unit,
                bounds,
            ));
        }
        let number = match number.to_decimal() {
            Some(duration) if !in_frames => {
                Number::Integer(BigInt::from(duration.times(frame_rate).rounded_half_up()))
            }
            _ => number,
        };
        limits.check(&self.path, &number)
    }

    /// The number in the unit of the key. Without `units` a string is not a
    /// number.
    pub(crate) fn number(&self, units: &[Unit]) -> Result<Option<Number>, ConfigError> {
        match self.value {
            None => Ok(None),
            Some(DeValue::String(text)) if !units.is_empty() => {
                Ok(Some(self.quantity(text, units)?.0))
            }
            Some(value) => Ok(Some(literal(value))),
        }
    }

    fn quantity(&self, text: &str, units: &[Unit]) -> Result<(Number, Unit), ConfigError> {
        quantity::parse(text, units).ok_or_else(|| {
            let suffixes: Vec<&str> = units.iter().map(|unit| unit.suffix).collect();
            self.refuse(&format!(
                "requires a number with one of: {}",
                suffixes.join(", ")
            ))
        })
    }
}

fn literal(value: &DeValue<'_>) -> Number {
    match value {
        DeValue::Integer(integer) => {
            Number::from_integer_literal(integer.as_str(), integer.radix())
        }
        DeValue::Float(float) => Number::from_float_literal(float.as_str()),
        _ => Number::Unusable,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FloatRange {
    Any,
    NotNegative,
    Positive,
}

#[derive(Clone, Copy)]
pub(crate) struct FloatLimits {
    pub(crate) range: FloatRange,
    pub(crate) unit: &'static str,
}

impl FloatLimits {
    pub(crate) fn check(self, path: &str, number: &Number) -> Result<f64, ConfigError> {
        let (allowed, bounds) = match self.range {
            FloatRange::Any => ("finite number", Bounds::default()),
            FloatRange::NotNegative => (
                "finite nonnegative number",
                Bounds {
                    minimum: Some(0),
                    ..Bounds::default()
                },
            ),
            FloatRange::Positive => (
                "finite positive number",
                Bounds {
                    exclusive_minimum: Some(0),
                    ..Bounds::default()
                },
            ),
        };
        let error = ConfigError::new(path, format_args!("must be a {allowed}"));
        let Some(value) = number.to_f64() else {
            return Err(error);
        };
        let inside = match self.range {
            FloatRange::Any => true,
            FloatRange::NotNegative => !number.is_negative(),
            // Also refuses a positive number too small for a binary float.
            FloatRange::Positive => value > 0.0,
        };
        if inside {
            Ok(value)
        } else {
            Err(error.measured(Actual::from(number), self.unit, bounds))
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct IntegerLimits {
    minimum: i64,
    maximum: Option<i64>,
    increment: i64,
    unit: &'static str,
}

impl IntegerLimits {
    pub(crate) const fn at_least(minimum: i64, unit: &'static str) -> Self {
        Self {
            minimum,
            maximum: None,
            increment: 1,
            unit,
        }
    }

    pub(crate) const fn between(minimum: i64, maximum: i64, unit: &'static str) -> Self {
        Self {
            minimum,
            maximum: Some(maximum),
            increment: 1,
            unit,
        }
    }

    pub(crate) const fn in_steps_of(self, increment: i64) -> Self {
        Self { increment, ..self }
    }

    pub(crate) fn check(self, path: &str, number: &Number) -> Result<i64, ConfigError> {
        if let Some(value) = number.to_i64() {
            let in_range =
                value >= self.minimum && self.maximum.is_none_or(|maximum| value <= maximum);
            if in_range && (value - self.minimum) % self.increment == 0 {
                return Ok(value);
            }
        } else if matches!(number, Number::Integer(_))
            && !number.is_negative()
            && self.maximum.is_none()
        {
            return Err(beyond_64_bits(path, number, self.unit));
        }
        let mut problem = match self.maximum {
            Some(maximum) => format!("must be an integer between {} and {maximum}", self.minimum),
            None => format!("must be an integer >= {}", self.minimum),
        };
        if self.increment != 1 {
            problem += &format!(" in steps of {} {}", self.increment, self.unit);
        }
        let shows_increment = self.increment != 1 || !matches!(number, Number::Integer(_));
        let bounds = Bounds {
            minimum: Some(self.minimum),
            maximum: self.maximum,
            increment: shows_increment.then_some(self.increment),
            ..Bounds::default()
        };
        Err(ConfigError::new(path, problem).measured(Actual::from(number), self.unit, bounds))
    }
}

pub(crate) fn beyond_64_bits(path: &str, number: &Number, unit: &'static str) -> ConfigError {
    let bounds = Bounds {
        maximum: Some(i64::MAX),
        ..Bounds::default()
    };
    ConfigError::new(path, "exceeds the 64-bit integers of TOML").measured(
        Actual::from(number),
        unit,
        bounds,
    )
}
