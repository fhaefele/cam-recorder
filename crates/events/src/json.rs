use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fmt::Write;

pub(crate) type Fields = Map<String, Value>;

/// One line of JSON without a line end, in ASCII.
pub(crate) fn line(value: &impl Serialize) -> String {
    ascii(serde_json::to_string(value).expect(SERIALISABLE))
}

/// A JSON document for people and programs, in ASCII with a final newline.
pub(crate) fn document(value: &impl Serialize) -> String {
    let mut text = ascii(serde_json::to_string_pretty(value).expect(SERIALISABLE));
    text.push('\n');
    text
}

const SERIALISABLE: &str = "events and outcomes have text keys and no failing serialiser";

/// Escapes every character outside printable ASCII. JSON has such characters
/// only inside strings, where an escape means the same.
fn ascii(json: String) -> String {
    let plain = |c: char| matches!(c, ' '..='~' | '\n');
    if json.chars().all(plain) {
        return json;
    }
    let mut text = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if plain(c) {
            text.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(text, "\\u{unit:04x}").expect("a string accepts every write");
            }
        }
    }
    text
}

/// Reads a value that may be `null` but whose key must be there.
pub(crate) fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

/// Keeps `null` apart from a key that is not there.
pub(crate) fn explicit<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn escaped_text_reads_back_unchanged(text in any::<String>()) {
            let json = line(&text);
            prop_assert!(json.bytes().all(|byte| (b' '..=b'~').contains(&byte)));
            prop_assert_eq!(serde_json::from_str::<String>(&json).unwrap(), text);
        }
    }
}
