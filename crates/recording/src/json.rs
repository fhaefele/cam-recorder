//! JSON that is stored inside a recording.

use crate::{budget::MetadataUse, container::Unreadable};
use serde_json::{Map, Value};

pub type Object = Map<String, Value>;

/// The parser itself refuses numbers that are not finite and deep nesting.
pub(crate) fn object(text: &str, used: &mut MetadataUse) -> Result<Object, Unreadable> {
    // A parsed value needs much more memory than its text, such as `0,`. Every
    // value and every key follows one of these bytes.
    let is_before_value = |byte: &&u8| matches!(byte, b'[' | b'{' | b',' | b':');
    let values = text.as_bytes().iter().filter(is_before_value).count() as u64;
    used.reserve_parsed(values * size_of::<(String, Value)>() as u64)?;
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err("expected a JSON object".into()),
        Err(error) => Err(Unreadable(error.to_string())),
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
}
