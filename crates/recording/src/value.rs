//! Values that a file stores beside its images.

use crate::container::{ByteOrder, Element, Padding, Unreadable};
use std::collections::BTreeMap;

/// The value of an attribute.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Boolean(bool),
    /// Wide enough for all signed and unsigned 64-bit numbers and for the few
    /// counters that are stored as text because they need more.
    Integer(i128),
    Float(f64),
    Text(String),
    List(Vec<Value>),
}

impl Value {
    /// Whether a value in stored JSON is the same.
    pub(crate) fn is(&self, json: &serde_json::Value) -> bool {
        match self {
            Self::Boolean(value) => json.as_bool() == Some(*value),
            Self::Integer(value) => match json.as_i64() {
                Some(json) => i128::from(json) == *value,
                None => json.as_f64() == Some(*value as f64),
            },
            Self::Float(value) => json.as_f64() == Some(*value),
            Self::Text(value) => json.as_str() == Some(value),
            Self::List(values) => json.as_array().is_some_and(|json| {
                json.len() == values.len() && values.iter().zip(json).all(|(v, json)| v.is(json))
            }),
        }
    }
}

/// The attributes of one group, by name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Attributes(BTreeMap<String, Option<Value>>);

impl Attributes {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)?.as_ref()
    }

    /// Whether the file has the attribute, even if its value is not readable.
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub fn boolean(&self, name: &str) -> Option<bool> {
        match self.get(name)? {
            Value::Boolean(value) => Some(*value),
            _ => None,
        }
    }

    pub fn integer(&self, name: &str) -> Option<i128> {
        match self.get(name)? {
            Value::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// Any number, also one that is stored as an integer.
    pub fn number(&self, name: &str) -> Option<f64> {
        match self.get(name)? {
            Value::Integer(value) => Some(*value as f64),
            Value::Float(value) => Some(*value),
            _ => None,
        }
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::Text(value) => Some(value),
            _ => None,
        }
    }

    /// A list of `N` integers.
    pub fn integers<const N: usize>(&self, name: &str) -> Option<[i128; N]> {
        let Value::List(values) = self.get(name)? else {
            return None;
        };
        let integers: Option<Vec<i128>> = values
            .iter()
            .map(|value| match value {
                Value::Integer(value) => Some(*value),
                _ => None,
            })
            .collect();
        integers?.try_into().ok()
    }

    /// All attributes in the order of their names. Unreadable ones have no
    /// value.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Option<&Value>)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_ref()))
    }

    pub(crate) fn insert(&mut self, name: String, value: Option<Value>) {
        self.0.insert(name, value);
    }

    /// The outer `None` is a missing attribute, the inner one an unreadable
    /// value.
    pub(crate) fn remove(&mut self, name: &str) -> Option<Option<Value>> {
        self.0.remove(name)
    }
}

/// Decodes `bytes`, which hold values of type `element` without gaps.
pub(crate) fn decode(element: &Element, bytes: &[u8]) -> Result<Vec<Value>, Unreadable> {
    Ok(match *element {
        Element::Unsigned {
            bytes: width,
            order,
        } => numbers(bytes, width, order, |bits| Value::Integer(bits.into())),
        Element::Signed {
            bytes: width,
            order,
        } => numbers(bytes, width, order, |bits| {
            let unused = 64 - 8 * u32::from(width);
            Value::Integer((((bits << unused) as i64) >> unused).into())
        }),
        Element::Float { bytes: 4, order } => numbers(bytes, 4, order, |bits| {
            Value::Float(f32::from_bits(bits as u32).into())
        }),
        Element::Float {
            bytes: width,
            order,
        } => numbers(bytes, width, order, |bits| {
            Value::Float(f64::from_bits(bits))
        }),
        Element::Boolean => booleans(bytes)?.into_iter().map(Value::Boolean).collect(),
        Element::Text {
            bytes: width,
            padding,
        } => texts(bytes, width, padding)?
            .into_iter()
            .map(Value::Text)
            .collect(),
        Element::Unsupported(ref what) => return Err(unsupported(what)),
    })
}

pub(crate) fn unsupported(what: &str) -> Unreadable {
    Unreadable(format!("recordings do not contain {what}"))
}

/// Numbers of one to eight bytes as the low bits of a `u64`.
pub(crate) fn numbers<T>(
    bytes: &[u8],
    width: u8,
    order: ByteOrder,
    convert: impl Fn(u64) -> T,
) -> Vec<T> {
    bytes
        .chunks_exact(width.into())
        .map(|number| {
            let join = |bits: u64, &byte: &u8| bits << 8 | u64::from(byte);
            convert(match order {
                ByteOrder::Little => number.iter().rev().fold(0, join),
                ByteOrder::Big => number.iter().fold(0, join),
            })
        })
        .collect()
}

pub(crate) fn booleans(bytes: &[u8]) -> Result<Vec<bool>, Unreadable> {
    bytes
        .iter()
        .map(|byte| match byte {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("a Boolean that is neither false nor true".into()),
        })
        .collect()
}

pub(crate) fn texts(bytes: &[u8], width: u32, padding: Padding) -> Result<Vec<String>, Unreadable> {
    bytes
        .chunks_exact(width as usize)
        .map(|text| {
            let trimmed = |fill| {
                let end = text.iter().rposition(|&byte| byte != fill);
                &text[..end.map_or(0, |last| last + 1)]
            };
            let text = match padding {
                Padding::Terminated => text.split(|&byte| byte == 0).next().unwrap_or(text),
                Padding::Zeros => trimmed(0),
                Padding::Spaces => trimmed(b' '),
            };
            match std::str::from_utf8(text) {
                Ok(text) => Ok(text.to_owned()),
                Err(_) => Err("text that is not UTF-8".into()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_sign_and_byte_order() {
        let signed = |order| Element::Signed { bytes: 2, order };
        let bytes = [0xfe, 0xff, 0x02, 0x01];
        assert_eq!(
            decode(&signed(ByteOrder::Little), &bytes).unwrap(),
            [Value::Integer(-2), Value::Integer(0x0102)]
        );
        assert_eq!(
            decode(&signed(ByteOrder::Big), &bytes).unwrap(),
            [Value::Integer(-257), Value::Integer(0x0201)]
        );
        let unsigned = Element::Unsigned {
            bytes: 8,
            order: ByteOrder::Little,
        };
        assert_eq!(
            decode(&unsigned, &u64::MAX.to_le_bytes()).unwrap(),
            [Value::Integer(u64::MAX.into())]
        );
        for value in [-2.5_f32, 0.0] {
            let element = Element::Float {
                bytes: 4,
                order: ByteOrder::Big,
            };
            assert_eq!(
                decode(&element, &value.to_be_bytes()).unwrap(),
                [Value::Float(value.into())]
            );
        }
    }

    #[test]
    fn each_padding_ends_text_in_its_own_way() {
        let read = |padding, bytes: &[u8]| texts(bytes, 4, padding).unwrap();
        assert_eq!(
            read(Padding::Zeros, b"ab\0\0a\0b\0\0\0\0\0"),
            ["ab", "a\0b", ""]
        );
        assert_eq!(read(Padding::Terminated, b"ab\0ca\0b\0"), ["ab", "a"]);
        assert_eq!(read(Padding::Spaces, b"ab   b  "), ["ab", " b"]);
        assert!(texts(b"\xff\0\0\0", 4, Padding::Zeros).is_err());
        assert!(booleans(&[0, 1, 2]).is_err());
    }
}
