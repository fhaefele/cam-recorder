//! JSON that is stored inside a recording.

use crate::{budget::MetadataUse, container::Unreadable};
use serde_json::{Map, Value};

pub type Object = Map<String, Value>;

/// The parser itself refuses numbers that are not finite and deep nesting.
pub(crate) fn object(text: &str, used: &mut MetadataUse) -> Result<Object, Unreadable> {
    // A parsed value needs much more memory than its text, such as `0,`.
    used.reserve_parsed(most_values(text) * size_of::<(String, Value)>() as u64)?;
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err("expected a JSON object".into()),
        Err(error) => Err(Unreadable(error.to_string())),
    }
}

/// At least as many values and keys as the parser makes of `text`, also if it
/// finds an error on the way.
fn most_values(text: &str) -> u64 {
    let mut bytes = text.bytes();
    let mut values = 0;
    while let Some(byte) = bytes.next() {
        match byte {
            // Every value and every key follows one of these.
            b'[' | b'{' | b',' | b':' => values += 1,
            b'"' => skip_string(&mut bytes),
            _ => {}
        }
    }
    values
}

/// Takes everything up to the quotation mark at which the parser ends a string.
fn skip_string(bytes: &mut impl Iterator<Item = u8>) {
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => return,
            b'\\' => drop(bytes.next()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_their_last_digit() {
        let text = r#"{"rate":115.33970337159295,"exposure":1452.6206561575161}"#;
        let object = object(text, &mut MetadataUse::default()).unwrap();
        assert_eq!(object["rate"].as_f64(), Some(115.33970337159295));
        assert_eq!(object["exposure"].to_string(), "1452.6206561575161");
    }

    #[test]
    fn many_small_values_are_charged_with_the_memory_that_they_need() {
        let text = format!("{{\"a\":[0{}]}}", ",0".repeat(1 << 21));
        let mut used = MetadataUse::default();
        assert!(object(&text, &mut used).is_err());
        assert!(used.exhausted);
        let mut used = MetadataUse::default();
        object(&text[..100].replace(",0,", ",0]}"), &mut used).unwrap_err();
        assert!((1_000..10_000).contains(&used.bytes_read));
    }

    #[test]
    fn only_characters_outside_of_strings_count_as_values() {
        for (text, values) in [
            (r#"{"a":[1,2]}"#, 4),
            (r#"{"a,:[{":",,,,"}"#, 2),
            (r#"{"ä":"ü,"}"#, 2),
            (r#"{"a":"\",,,","b":[]}"#, 5),
            (r#"{"a":"\\","b":[]}"#, 5),
            (r#"{"a":"\\\",,","b":0}"#, 4),
            // Strings without an end.
            (r#"{"a":",,,"#, 2),
            (r#"{"a":"\"#, 2),
        ] {
            assert_eq!(most_values(text), values, "{text}");
        }
    }

    #[test]
    fn strings_do_not_hide_the_values_between_them() {
        for string in [r#""""#, r#""\"""#, r#""\\""#, r#""\\\"""#] {
            let text = format!("{{\"a\":[{}0]}}", format!("{string},").repeat(2_200_000));
            let mut used = MetadataUse::default();
            assert!(object(&text, &mut used).is_err(), "{string}");
            assert!(used.exhausted, "{string}");
        }
    }
}
