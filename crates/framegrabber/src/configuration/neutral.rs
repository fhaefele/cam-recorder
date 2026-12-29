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
        Ok(Self {
            binning: selectors(p::BINNING_SELECTOR.name(), &["Region1", "Sensor"])?,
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
        if features.binning.is_empty() {
            return axes();
        }
        for &stage in &features.binning {
            // On the final pass only the selector can be written. Its own
            // readback must succeed before interpreting either axis.
            if features.binning.len() > 1 {
                self.grabber
                    .write(self.channel, p::BINNING_SELECTOR, stage.to_owned())?;
            } else {
                self.neutral(p::BINNING_SELECTOR, stage.to_owned())?;
            }
            axes()?;
        }
        Ok(())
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
