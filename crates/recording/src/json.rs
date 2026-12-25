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
