//! The session file in a recording, with which the recording can be repeated.

use crate::{
    budget::MetadataUse, consistency::slot, container::Unreadable, json::Object, value::Value,
};
use toml::de::{DeTable, DeValue};

const DEFAULTS: &str = "camera";
/// What the parser needs at most for each byte of the text, even for line
/// breaks.
const PARSER_BYTES: u64 = 100;

/// Why the session file cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    Invalid(Unreadable),
    /// This setting has another value than the applied one.
    Contradiction(String),
    UnsupportedSchema,
}

impl Problem {
    /// The problem without the name of the file.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Invalid(error) => error.to_string(),
            Self::Contradiction(setting) => {
                format!("{setting} contradicts the applied configuration")
            }
            Self::UnsupportedSchema => self.to_string(),
        }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(_) | Self::Contradiction(_) => {
                write!(
                    f,
                    "invalid embedded effective-session.toml: {}",
                    self.reason()
                )
            }
            Self::UnsupportedSchema => f.write_str("unsupported effective-session.toml schema"),
        }
    }
}

impl<T: Into<Unreadable>> From<T> for Problem {
    fn from(error: T) -> Self {
        Self::Invalid(error.into())
    }
}

/// Fails unless the text is a session file with the `applied` settings.
pub(crate) fn check(
    text: &str,
    applied: Option<&Object>,
    used: &mut MetadataUse,
) -> Result<(), Problem> {
    used.reserve_parsed(PARSER_BYTES * text.len() as u64)?;
    let table = DeTable::parse(text).map_err(|error| {
        // Without a copy of the line, which can be long.
        let start = error.span().map_or(0, |span| span.start);
        let before = text.bytes().take(start);
        let line = 1 + before.filter(|&byte| byte == b'\n').count();
        Unreadable(format!("line {line}: {}", error.message()))
    })?;
    let table = table.get_ref();
    let version = table.get("schema_version");
    if version.and_then(|version| value(version.get_ref())) != Some(Value::Integer(2)) {
        return Err(Problem::UnsupportedSchema);
    }
    match applied.and_then(|applied| difference(table, applied)) {
        Some(setting) => Err(Problem::Contradiction(setting)),
        None => Ok(()),
    }
}

/// The first setting with another value than the applied one. The applied
/// settings do not repeat all of the file. They have a default of the cameras
/// only as the value of each camera that uses it.
fn difference(file: &DeTable, applied: &Object) -> Option<String> {
    let cameras: Vec<_> = applied
        .iter()
        .filter(|(name, _)| slot(name, "camera").flatten().is_some())
        .map(|(name, applied)| {
            let own = file.get(name.as_str());
            (own.and_then(|own| own.get_ref().as_table()), applied)
        })
        .collect();
    for (section, settings) in file {
        let section = section.get_ref().as_ref();
        let of_section = applied.get(section);
        let Some(settings) = settings.get_ref().as_table() else {
            if of_section.is_some_and(|applied| !is_same(settings.get_ref(), applied)) {
                return Some(section.to_owned());
            }
            continue;
        };
        for (key, setting) in settings {
            let key = key.get_ref().as_ref();
            let is_applied = match of_section.and_then(|applied| applied.get(key)) {
                Some(applied) => is_same(setting.get_ref(), applied),
                None if section == DEFAULTS => cameras
                    .iter()
                    .filter(|(own, _)| own.is_none_or(|own| !own.contains_key(key)))
                    .filter_map(|(_, applied)| applied.get(key))
                    .all(|applied| is_same(setting.get_ref(), applied)),
                None => true,
            };
            if !is_applied {
                return Some(format!("{section}.{key}"));
            }
        }
    }
    None
}

fn is_same(setting: &DeValue, applied: &serde_json::Value) -> bool {
    value(setting).is_some_and(|setting| setting.is(applied))
}

/// `None` for dates and tables, which no setting is.
fn value(setting: &DeValue) -> Option<Value> {
    Some(match setting {
        DeValue::Boolean(value) => Value::Boolean(*value),
        DeValue::Integer(value) => {
            Value::Integer(i128::from_str_radix(value.as_str(), value.radix()).ok()?)
        }
        DeValue::Float(value) => Value::Float(value.as_str().parse().ok()?),
        DeValue::String(value) => Value::Text(value.as_ref().to_owned()),
        DeValue::Array(values) => {
            let values = values.iter().map(|setting| value(setting.get_ref()));
            Value::List(values.collect::<Option<_>>()?)
        }
        DeValue::Datetime(_) | DeValue::Table(_) => return None,
    })
}
