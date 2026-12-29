use serde::Deserialize;
use serde_json::{Map, Value};
use std::fmt;

/// How an image is shown. The default shows it as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Brightens dark parts, from 1 to 6.
    pub(crate) hdr_level: Option<u8>,
    pub(crate) local_contrast: Option<LocalContrast>,
    /// Marks samples at the upper end.
    pub(crate) clipping: bool,
    pub(crate) peaking: Option<Peaking>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Peaking {
    pub(crate) sensitivity: Sensitivity,
    pub(crate) colour: Colour,
    pub(crate) mode: Mode,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Sensitivity {
    Low,
    #[default]
    Auto,
    High,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Colour {
    #[default]
    Green,
    Cyan,
    Magenta,
    Yellow,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    #[default]
    Overlay,
    Only,
}

/// Contrast-limited adaptive histogram equalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalContrast {
    /// How often a value may occur, relative to an even distribution.
    pub(crate) limit: u8,
    /// Tiles per row and column.
    pub(crate) tiles: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidSettings(String);

impl fmt::Display for InvalidSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidSettings {}

/// The settings as the browser keeps them. A value stays while its switch is
/// off.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Fields {
    hdr_enabled: bool,
    hdr_level: u8,
    clahe_enabled: bool,
    clip_limit: u8,
    tile_grid_size: u16,
    clipping: bool,
    edges: bool,
    edge_sensitivity: Sensitivity,
    edge_color: Colour,
    edge_mode: Mode,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            hdr_enabled: false,
            hdr_level: 5,
            clahe_enabled: false,
            clip_limit: 3,
            tile_grid_size: 8,
            clipping: false,
            edges: false,
            edge_sensitivity: Sensitivity::default(),
            edge_color: Colour::default(),
            edge_mode: Mode::default(),
        }
    }
}

impl Settings {
    /// Reads a JSON object. A setting that is not in it has its default.
    pub fn from_json(text: &str) -> Result<Self, InvalidSettings> {
        // A list would be taken for the fields in their order.
        let fields: serde_json::Result<Map<String, Value>> = serde_json::from_str(text);
        let fields = fields
            .and_then(|fields| Fields::deserialize(Value::Object(fields)))
            .map_err(|error| InvalidSettings(format!("invalid display settings: {error}")))?;
        let problem = if !(1..=6).contains(&fields.hdr_level) {
            "HDR level outside 1..6"
        } else if !(1..=64).contains(&fields.clip_limit) {
            "CLAHE clip limit outside 1..64"
        } else if !matches!(fields.tile_grid_size, 8 | 16 | 32 | 64 | 128 | 256) {
            "invalid CLAHE grid"
        } else {
            return Ok(Self {
                hdr_level: fields.hdr_enabled.then_some(fields.hdr_level),
                local_contrast: fields.clahe_enabled.then_some(LocalContrast {
                    limit: fields.clip_limit,
                    tiles: fields.tile_grid_size,
                }),
                clipping: fields.clipping,
                peaking: fields.edges.then_some(Peaking {
                    sensitivity: fields.edge_sensitivity,
                    colour: fields.edge_color,
                    mode: fields.edge_mode,
                }),
            });
        };
        Err(InvalidSettings(problem.into()))
    }

    /// Clipping and edges mark individual pixels in colour.
    pub fn has_overlay(&self) -> bool {
        self.clipping || self.peaking.is_some()
    }

    /// The same view during a temporary comparison. Clipping still applies.
    pub fn without_peaking(&self) -> Self {
        Self {
            peaking: None,
            ..*self
        }
    }

    pub(crate) fn changes_image(&self) -> bool {
        *self != Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_count_only_while_their_switch_is_on() {
        let off = r#"{"hdrLevel": 2, "clipLimit": 9, "tileGridSize": 64,
                      "edgeSensitivity": "high", "edgeColor": "cyan", "edgeMode": "only"}"#;
        assert_eq!(Settings::from_json(off).unwrap(), Settings::default());
        let on = r#"{"hdrEnabled": true, "claheEnabled": true, "clipLimit": 9, "edges": true}"#;
        let expected = Settings {
            hdr_level: Some(5),
            local_contrast: Some(LocalContrast { limit: 9, tiles: 8 }),
            clipping: false,
            peaking: Some(Peaking::default()),
        };
        assert_eq!(Settings::from_json(on).unwrap(), expected);
        let both = Settings::from_json(r#"{"edges":true,"clipping":true}"#).unwrap();
        let clipping = Settings::from_json(r#"{"clipping":true}"#).unwrap();
        assert_eq!(both.without_peaking(), clipping);
    }

    #[test]
    fn unknown_and_impossible_settings_are_refused() {
        for text in [
            "",
            "[]",
            "null",
            r#"{"other": 1}"#,
            r#"{"hdrEnabled": 1}"#,
            r#"{"hdrLevel": 0}"#,
            r#"{"hdrLevel": 7}"#,
            r#"{"clipLimit": 65}"#,
            r#"{"clipLimit": 300}"#,
            r#"{"tileGridSize": 9}"#,
            r#"{"edgeMode": "other"}"#,
            r#"{"edgeSensitivity": 1}"#,
            r#"{"edgeColor": "red"}"#,
        ] {
            assert!(Settings::from_json(text).is_err(), "{text}");
        }
    }
}
