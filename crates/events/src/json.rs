use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value, map::Entry};
use std::fmt::{self, Write};

pub(crate) type Fields = Map<String, Value>;

/// One line of JSON without a line end, in ASCII.
pub(crate) fn line(value: &impl Serialize) -> String {
    ascii(serde_json::to_string(value).expect(SERIALISABLE))
}

/// A JSON document for people and programs, in ASCII with a final newline.
///
/// `value` must have text keys only. A number that is not finite becomes `null`.
pub fn document(value: &impl Serialize) -> String {
    let mut text = ascii(serde_json::to_string_pretty(value).expect(SERIALISABLE));
    text.push('\n');
    text
}

/// The fields of a value that is written as an object.
///
/// They are not read back from the written text, because a parser refuses deep
/// nesting that can be written.
pub(crate) fn fields(value: &impl Serialize) -> Fields {
    match serde_json::to_value(value).expect(SERIALISABLE) {
        Value::Object(fields) => fields,
        other => Fields::from_iter([("value".into(), other)]),
    }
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

/// How deep the lists and objects of a log line may be nested, for its writer
/// and its reader. The parser would take a few levels more.
pub(crate) const MAX_DEPTH: usize = 100;

/// Whether a JSON text is nested deeper than [`MAX_DEPTH`].
pub(crate) fn is_too_deep(text: &[u8]) -> bool {
    let mut depth = 0_usize;
    let (mut in_string, mut is_escaped) = (false, false);
    text.iter().any(|&byte| {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' => is_escaped = in_string,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'[' | b'{' => depth += 1,
            // More of them than before are damage, which the parser finds.
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth > MAX_DEPTH
    })
}

/// Reads one JSON object and refuses a repeated key at any depth, and more than
/// [`MAX_DEPTH`] levels.
///
/// A parser usually keeps the last value of a repeated key. Of two values that
/// contradict each other nobody knows which one is true.
pub(crate) fn object(text: &[u8]) -> Result<Fields, serde_json::Error> {
    if is_too_deep(text) {
        return Err(Error::custom(format_args!(
            "it has more than {MAX_DEPTH} levels"
        )));
    }
    match serde_json::from_slice(text)? {
        Unambiguous(Value::Object(fields)) => Ok(fields),
        _ => Err(Error::custom("not a JSON object")),
    }
}

/// Keys of events are shorter. A longer one is damage and would flood a terminal.
const SHOWN_KEY_CHARS: usize = 80;

/// A value without a repeated key.
struct Unambiguous(Value);

impl<'de> Deserialize<'de> for Unambiguous {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor).map(Self)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut list = Vec::new();
        while let Some(Unambiguous(item)) = items.next_element()? {
            list.push(item);
        }
        Ok(list.into())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        let mut fields = Fields::new();
        while let Some(key) = entries.next_key::<String>()? {
            match fields.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(entries.next_value::<Unambiguous>()?.0);
                }
                Entry::Occupied(entry) => {
                    let key: String = entry.key().chars().take(SHOWN_KEY_CHARS).collect();
                    return Err(Error::custom(format_args!("the key `{key}` is repeated")));
                }
            }
        }
        Ok(fields.into())
    }
}

/// Checks that `source` really said what was read from it.
///
/// Serde reads a missing key of an optional value as nothing, and a list as an
/// object by the order of its fields. A value that contradicts another one can
/// also be dropped while reading. So everything that would be written for
/// `value` has to be in `source`, under the same keys. Other keys are allowed.
/// Numbers can be written in another way than they were read.
pub(crate) fn confirm(value: &impl Serialize, source: &Fields) -> Result<(), String> {
    fn within(written: &Value, source: &Value, key: &str) -> Result<(), String> {
        let same = match (written, source) {
            (Value::Object(written), Value::Object(source)) => return all(written, source),
            (Value::Object(_), _) => return Err(format!("`{key}` is not an object")),
            (Value::Array(written), Value::Array(source)) if written.len() == source.len() => {
                let mut pairs = written.iter().zip(source);
                return pairs.try_for_each(|(written, source)| within(written, source, key));
            }
            (Value::Number(_), Value::Number(_)) => true,
            _ => written == source,
        };
        if same {
            Ok(())
        } else {
            Err(format!("`{key}` contradicts the rest of the event"))
        }
    }
    fn all(written: &Fields, source: &Fields) -> Result<(), String> {
        written.iter().try_for_each(|(key, written)| {
            let source = source
                .get(key)
                .ok_or_else(|| format!("missing field `{key}`"))?;
            within(written, source, key)
        })
    }
    all(&fields(value), source)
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

    #[test]
    fn a_repeated_key_is_refused_at_any_depth() {
        for text in [
            r#"{"a":1,"b":2,"a":1}"#,
            r#"{"a":{"b":{"c":1,"c":2}}}"#,
            r#"{"a":[0,[{"b":1,"b":null}]]}"#,
            // An escape is another way to write the same key.
            r#"{"key":1,"\u006bey":2}"#,
        ] {
            let error = object(text.as_bytes()).unwrap_err().to_string();
            assert!(error.contains("is repeated"), "{text}: {error}");
        }
        let long = "k".repeat(100_000);
        let error = object(format!(r#"{{"{long}":1,"{long}":2}}"#).as_bytes()).unwrap_err();
        assert!(error.to_string().len() < 200);
        assert!(object(b"[1]").is_err());
        assert!(object(b"{} {}").is_err());
        assert!(object(br#"{"a":{"a":[{"a":1},{"a":2}]}}"#).is_ok());
    }

    fn any_json() -> impl Strategy<Value = Value> {
        let scalar = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::from),
            any::<u64>().prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            any::<String>().prop_map(Value::from),
        ];
        scalar.prop_recursive(4, 32, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
                prop::collection::btree_map(any::<String>(), inner, 0..6)
                    .prop_map(|fields| Value::Object(fields.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn every_object_reads_as_with_the_usual_parser(value in any_json()) {
            let text = line(&serde_json::json!({ "value": value }));
            let usual: Fields = serde_json::from_str(&text).unwrap();
            prop_assert_eq!(object(text.as_bytes()).unwrap(), usual);
        }

        #[test]
        fn escaped_text_reads_back_unchanged(text in any::<String>()) {
            let json = line(&text);
            prop_assert!(json.bytes().all(|byte| (b' '..=b'~').contains(&byte)));
            prop_assert_eq!(serde_json::from_str::<String>(&json).unwrap(), text);
        }
    }
}
