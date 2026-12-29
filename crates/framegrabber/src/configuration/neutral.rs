//! Settings left by another application that would change the timing,
//! field of view or recorded pixel values without appearing in the session.

use super::{Error, FrameGrabber, Parameter, Readable, Result, Run, Settings, Value, p};
use roxmltree::Document;
use std::fmt::Display;

/// Only an absent feature may be skipped. An SDK error reading a declared
/// feature could also mean the camera stopped answering.
pub(super) struct Features {
    binning: Vec<&'static str>,
    horizontal: bool,
    vertical: bool,
    delay: bool,
    shift: bool,
    lut: bool,
    luminance: bool,
}

impl Features {
    pub fn read(grabber: &impl FrameGrabber, channel: u32) -> Result<Self> {
        let xml = grabber.camera_xml(channel)?;
        let invalid = |reason: &str| Error::UnexpectedValue {
            channel,
            parameter: "camera description",
            value: Value::Text(reason.to_owned()),
        };
        let text = std::str::from_utf8(&xml).map_err(|_| invalid("invalid UTF-8"))?;
        let description = Document::parse(text).map_err(|_| invalid("invalid XML"))?;
        let feature = |name| {
            description
                .descendants()
                .find(|node| node.attribute("Name") == Some(name))
        };
        if !description
            .root_element()
            .has_tag_name("RegisterDescription")
            || feature(p::PIXEL_FORMAT.name()).is_none()
        {
            return Err(invalid("missing camera features"));
        }
        let selectors = |name, known: &[&'static str]| -> Result<Vec<&'static str>> {
            let Some(selector) = feature(name) else {
                return Ok(Vec::new());
            };
            let mut entries = Vec::new();
            for node in selector.children().filter(|n| n.has_tag_name("EnumEntry")) {
                let entry = known
                    .iter()
                    .copied()
                    .find(|entry| node.attribute("Name") == Some(*entry));
                let Some(entry) = entry else {
                    return Err(invalid(&format!("unknown {name} entry")));
                };
                if entries.contains(&entry) {
                    return Err(invalid(&format!("duplicate {name} entry")));
                }
                entries.push(entry);
            }
            if entries.is_empty() {
                return Err(invalid(&format!("empty {name}")));
            }
            Ok(entries)
        };
        let mut binning = selectors(p::BINNING_SELECTOR.name(), &["Region1", "Sensor"])?;
        if !binning.is_empty() {
            // Validate every camera before setup. Visiting the original
            // stage last restores the selector on both passes.
            let initial = grabber.read(channel, p::BINNING_SELECTOR)?;
            let Some(index) = binning.iter().position(|&stage| stage == initial.as_str()) else {
                return Err(Error::UnexpectedValue {
                    channel,
                    parameter: p::BINNING_SELECTOR.name(),
                    value: Value::Text(initial),
                });
            };
            let last = binning.len() - 1;
            binning.swap(index, last);
        }
        Ok(Self {
            binning,
            horizontal: feature(p::BINNING_HORIZONTAL.name()).is_some(),
            vertical: feature(p::BINNING_VERTICAL.name()).is_some(),
            delay: feature(p::TRIGGER_DELAY.name()).is_some(),
            shift: feature(p::DIGITAL_SHIFT.name()).is_some(),
            lut: feature(p::LUT_ENABLE.name()).is_some(),
            luminance: !selectors(p::LUT_SELECTOR.name(), &["Luminance"])?.is_empty(),
        })
    }
}

impl<G: FrameGrabber> Settings<'_, G> {
    /// A fixed selector or an already neutral axis may be read-only.
    /// Never correct drift on the final pass.
    fn neutral<T>(&self, parameter: Parameter<T>, value: T) -> Result<()>
    where
        T: Readable + Display,
        T::Reading: PartialEq<T> + Display,
    {
        if matches!(self.run, Run::Write) && self.grabber.read(self.channel, parameter)? == value {
            return Ok(());
        }
        self.set(parameter, value)
    }

    pub(super) fn binning(&self, features: &Features) -> Result<()> {
        let axes = || {
            // The horizontal factor can change the allowed vertical factors.
            if features.horizontal {
                self.neutral(p::BINNING_HORIZONTAL, 1)?;
            }
            if features.vertical {
                self.neutral(p::BINNING_VERTICAL, 1)?;
            }
            Ok(())
        };
        let Some((&original, others)) = features.binning.split_last() else {
            return axes();
        };
        if others.is_empty() {
            self.neutral(p::BINNING_SELECTOR, original.to_owned())?;
        } else {
            let select = |stage: &str| {
                self.grabber
                    .write(self.channel, p::BINNING_SELECTOR, stage.to_owned())
            };
            let result = others.iter().try_for_each(|stage| {
                select(stage)?;
                axes()
            });
            // A failed write may have moved the selector before its
            // readback failed. Restore it even then, and check that write.
            select(original)?;
            result?;
        }
        axes()
    }

    pub(super) fn processing(&self, features: &Features) -> Result<()> {
        if features.lut {
            if features.luminance {
                self.neutral(p::LUT_SELECTOR, "Luminance".to_owned())?;
            }
            self.neutral(p::LUT_ENABLE, false)?;
        }
        if features.shift {
            self.neutral(p::DIGITAL_SHIFT, 0)?;
        }
        Ok(())
    }

    pub(super) fn delay(&self, features: &Features) -> Result<()> {
        if features.delay {
            self.neutral(p::TRIGGER_DELAY, 0.0)?;
        }
        Ok(())
    }
}
