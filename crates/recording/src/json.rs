//! JSON that is stored inside a recording.

use serde_json::{Map, Value};

pub type Object = Map<String, Value>;

/// The parser itself refuses numbers that are not finite and deep nesting.
pub(crate) fn object(text: &str) -> Result<Object, String> {
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err("expected a JSON object".into()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_their_last_digit() {
        let text = r#"{"rate":115.33970337159295,"exposure":1452.6206561575161}"#;
        let object = object(text).unwrap();
        assert_eq!(object["rate"].as_f64(), Some(115.33970337159295));
        assert_eq!(object["exposure"].to_string(), "1452.6206561575161");
    }
}
