//! What the cameras and their connections to the computer can deliver.
//!
//! A check of a session can use this without cameras. Open cameras report
//! [`CameraLimits`], which are more exact than [`check_camera_link`].

use std::{fmt, fs, io, path::Path};

use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, PixelFormat};

/// What one CXP-12 connection carries at most: 12.5 Gbit/s, of which the 8b/10b code
/// leaves 80 %. A camera needs a part of it for its own packets, so it always
/// reaches less.
const CAMERA_LINK_BITS_PER_S: f64 = 10e9;

/// The highest rate of the board with PCIe 3.0 x8, in bytes per second. Basler's
/// documentation of the imaWorx CXP-12 Quad gives 6520 MB/s as "Bandwidth
/// (typ./max.)".
const DOCUMENTED_BYTES_PER_S: f64 = 6520e6;
const DOCUMENTED_WITH: PciLink = PciLink {
    gigatransfers_per_s: 8.0,
    lanes: 8,
};

/// A camera ignores a pulse that comes before it is ready again. So the pulses need a
/// distance that is longer by this share than the shortest one that it reports.
pub const RATE_MARGIN: f64 = 0.005;

/// What a camera reports for the settings in effect.
///
/// The cameras that were measured report the same value for both rates, also if the
/// connection is the reason. So an error cannot say which one it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraLimits {
    /// The highest rate that exposure and readout allow.
    pub sensor_hz: f64,
    /// The highest rate that its connection to the board allows.
    pub link_hz: f64,
    pub exposure_us: f64,
    pub readout_us: f64,
}

impl CameraLimits {
    fn reported_hz(&self) -> f64 {
        self.sensor_hz.min(self.link_hz)
    }

    /// The highest rate for a recording.
    pub fn highest_rate_hz(&self) -> f64 {
        self.reported_hz() / (1.0 + RATE_MARGIN)
    }

    /// Checks the readings independently of the requested rate.
    pub fn check_readings(&self, camera: CameraName) -> Result<(), TooMuchData> {
        for (value, setting) in [
            (self.sensor_hz, "BslResultingAcquisitionFrameRate"),
            (self.link_hz, "BslResultingTransferFrameRate"),
            (self.readout_us, "SensorReadoutTime"),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(TooMuchData(format!(
                    "{camera} reports the unusable {setting} {value}"
                )));
            }
        }
        Ok(())
    }

    /// Refuses a rate that the camera cannot deliver, and limits that nobody can use.
    pub fn check(&self, camera: CameraName, frame_rate_hz: f64) -> Result<(), TooMuchData> {
        self.check_readings(camera)?;
        let highest_hz = self.highest_rate_hz();
        if frame_rate_hz <= highest_hz {
            return Ok(());
        }
        let mut advice = format!("at most {:.2} Hz", round_down(highest_hz, 100.0));
        if let Some(exposure_us) = self.longest_exposure_us(frame_rate_hz) {
            advice +=
                &format!(", or an exposure of at most {exposure_us} us at {frame_rate_hz} Hz");
        } else {
            advice += ". A smaller readout region or a pixel format with fewer bits can allow more";
        }
        Err(TooMuchData(format!(
            "{camera} cannot deliver {frame_rate_hz} Hz: it reports at most {:.2} Hz with an \
             exposure of {} us, a readout of {} us and the other applied settings. With a margin \
             of {} % it allows {advice}",
            self.reported_hz(),
            self.exposure_us,
            self.readout_us,
            RATE_MARGIN * 100.0,
        )))
    }

    /// `None` if a shorter exposure alone does not help.
    fn longest_exposure_us(&self, frame_rate_hz: f64) -> Option<f64> {
        let shortest_us = 1e6 / self.reported_hz();
        let period_us = 1e6 / (frame_rate_hz * (1.0 + RATE_MARGIN));
        // Equal readings can both include the current exposure. A separate
        // transfer rate must allow the requested rate even with less exposure.
        let transfer_too_slow = self.link_hz < self.sensor_hz
            || (self.link_hz > self.sensor_hz
                && frame_rate_hz > self.link_hz / (1.0 + RATE_MARGIN));
        if transfer_too_slow || period_us < self.readout_us {
            return None;
        }
        // The shortest period follows a long exposure one to one.
        let longest_us = (self.exposure_us - (shortest_us - period_us)).floor();
        (longest_us >= 1.0).then_some(longest_us)
    }
}

fn round_down(value: f64, parts: f64) -> f64 {
    (value * parts).floor() / parts
}

/// Speed and width of a PCI Express connection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PciLink {
    pub gigatransfers_per_s: f64,
    pub lanes: u32,
}

impl PciLink {
    /// The rate of all lanes without the line code.
    fn bytes_per_s(self) -> f64 {
        // PCIe 1 and 2 send 10 bits for each byte, later ones 130 for 16 bytes.
        let code = if self.gigatransfers_per_s < 8.0 {
            8.0 / 10.0
        } else {
            128.0 / 130.0
        };
        self.gigatransfers_per_s * 1e9 * code / 8.0 * f64::from(self.lanes)
    }

    /// What is left for images. The packets of the protocol need the same share of
    /// every connection, so the documented one holds for a slower connection too.
    fn image_bytes_per_s(self) -> f64 {
        self.bytes_per_s() * DOCUMENTED_BYTES_PER_S / DOCUMENTED_WITH.bytes_per_s()
    }
}

impl fmt::Display for PciLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} GT/s x{}", self.gigatransfers_per_s, self.lanes)
    }
}

/// How the board is connected to the computer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoardConnection {
    /// As negotiated.
    pub current: PciLink,
    /// What the board supports, if the system reports both speed and width.
    pub highest: Option<PciLink>,
}

impl BoardConnection {
    /// Neither discovery nor opening can verify capacity without the current link.
    pub const UNKNOWN_WARNING: &str = "the PCIe connection of the frame grabber is \
        unknown. Check the slot speed and lane count before recording to make sure it can \
        carry all images";

    /// Reads what the kernel knows about the first board of the vendor's driver.
    /// This neither opens nor changes the board.
    pub fn read() -> io::Result<Self> {
        Self::read_from(Path::new("/sys/class/menable/menable0/device"))
    }

    fn read_from(device: &Path) -> io::Result<Self> {
        let number = |name: &str| {
            let text = fs::read_to_string(device.join(name))?;
            // A speed is followed by its unit, or is "Unknown".
            let first = text.split_whitespace().next();
            let number = first.and_then(|number| number.parse::<f64>().ok());
            let number = number.filter(|number| number.is_finite() && *number > 0.0);
            number.ok_or_else(|| {
                let text = format!("{name} is {:?}", text.trim());
                io::Error::new(io::ErrorKind::InvalidData, text)
            })
        };
        let link = |which: &str| {
            Ok::<_, io::Error>(PciLink {
                gigatransfers_per_s: number(&format!("{which}_link_speed"))?,
                lanes: number(&format!("{which}_link_width"))? as u32,
            })
        };
        Ok(Self {
            current: link("current")?,
            highest: link("max").ok(),
        })
    }

    /// Warns if the connection is slower than the board allows or cannot be compared.
    pub fn warning(&self) -> Option<String> {
        let current = self.current;
        let Some(highest) = self.highest else {
            return Some(format!(
                "the frame grabber is connected with PCIe {current}, but its maximum link \
                 speed or lane count is unknown"
            ));
        };
        (current.bytes_per_s() < highest.bytes_per_s()).then(|| {
            format!(
                "the frame grabber is connected with PCIe {current}, but supports {highest}, \
                 check its slot and the settings of the computer"
            )
        })
    }

    /// The highest rate at which the board can pass on one of each of these images,
    /// calculated from its documentation.
    pub fn highest_rate_hz(&self, images: &[ImageShape]) -> f64 {
        self.current.image_bytes_per_s() / bytes_of(images)
    }

    /// Refuses images that together need more than the board can pass on.
    pub fn check(&self, images: &[ImageShape], frame_rate_hz: f64) -> Result<(), TooMuchData> {
        let bytes = bytes_of(images);
        let needed = bytes * frame_rate_hz;
        let possible = self.current.image_bytes_per_s();
        if needed <= possible {
            return Ok(());
        }
        let mut text = format!(
            "all cameras together send {:.0} MB/s at {frame_rate_hz} Hz, but the frame grabber \
             passes on at most {:.0} MB/s over PCIe {}, which is enough for about {:.1} Hz. {}",
            needed / 1e6,
            possible / 1e6,
            self.current,
            round_down(self.highest_rate_hz(images), 10.0),
            advice(images),
        );
        if let Some(warning) = self.warning() {
            text = format!("{text}; {warning}");
        }
        Err(TooMuchData(text))
    }
}

fn bytes_of(images: &[ImageShape]) -> f64 {
    images.iter().map(|shape| shape.bytes() as f64).sum()
}

/// What else than a lower rate helps. The board stores 10 and 12 bits alike, so only 8 bits
/// help everywhere.
fn advice(images: &[ImageShape]) -> &'static str {
    if images
        .iter()
        .all(|shape| shape.format() == PixelFormat::Mono8)
    {
        "A smaller readout region allows more"
    } else {
        "A smaller readout region or Mono8 allows more"
    }
}

/// Cameras send the bits of a sample without gaps.
fn bits_on_link(image: ImageShape) -> f64 {
    let samples = image.width() * image.height();
    samples as f64 * f64::from(image.format().significant_bits())
}

/// The rate that no camera can exceed over one CXP-12 connection, calculated.
pub fn camera_link_rate_hz(image: ImageShape) -> f64 {
    CAMERA_LINK_BITS_PER_S / bits_on_link(image)
}

/// Refuses a rate that no camera can send over one CXP-12 connection.
///
/// A camera that sends less can still be too slow, which only the camera itself can
/// tell.
pub fn check_camera_link(
    camera: CameraName,
    image: ImageShape,
    frame_rate_hz: f64,
) -> Result<(), TooMuchData> {
    let needed = bits_on_link(image) * frame_rate_hz;
    if needed <= CAMERA_LINK_BITS_PER_S {
        return Ok(());
    }
    Err(TooMuchData(format!(
        "{camera} sends {:.1} Gbit/s at {frame_rate_hz} Hz, but its CXP-12 connection carries at \
         most {:.0} Gbit/s, which is enough for about {:.1} Hz. {}",
        needed / 1e9,
        CAMERA_LINK_BITS_PER_S / 1e9,
        round_down(camera_link_rate_hz(image), 10.0),
        advice(&[image]),
    )))
}

/// The settings need more than a connection can carry. The text names the highest
/// possible rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TooMuchData(String);

impl fmt::Display for TooMuchData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TooMuchData {}

#[cfg(test)]
mod tests {
    use cam_recorder_model::{CameraName::Camera3, PixelFormat::*, ReadoutRegion};

    use super::*;

    fn image(width: u64, height: u64, format: PixelFormat) -> ImageShape {
        ImageShape::new(ReadoutRegion::new(0, 0, width, height).unwrap(), format).unwrap()
    }

    #[test]
    fn a_camera_connection_carries_a_whole_sensor_only_with_8_bits() {
        let check = |shape, rate_hz| check_camera_link(Camera3, shape, rate_hz);
        check(image(2448, 2048, Mono8), 210.0).unwrap();
        check(image(2048, 1536, Mono12), 200.0).unwrap();
        assert!(check(image(2448, 2048, Mono10), 210.0).is_err());
        assert_eq!(
            check(image(2448, 2048, Mono12), 200.0)
                .unwrap_err()
                .to_string(),
            "camera3 sends 12.0 Gbit/s at 200 Hz, but its CXP-12 connection carries at most 10 \
             Gbit/s, which is enough for about 166.2 Hz. A smaller readout region or Mono8 \
             allows more"
        );
    }

    #[test]
    fn all_cameras_share_the_connection_to_the_computer() {
        let link = |gigatransfers_per_s, lanes| PciLink {
            gigatransfers_per_s,
            lanes,
        };
        let highest = link(8.0, 8);
        let connected = |current| BoardConnection {
            current,
            highest: Some(highest),
        };
        let full = connected(highest);
        assert_eq!(full.warning(), None);
        full.check(&[image(2448, 2048, Mono8); 4], 210.0).unwrap();
        full.check(&[image(2048, 1536, Mono12); 4], 200.0).unwrap();
        // 1000 x 1000 x 4 bytes at 1630 Hz are 6520 MB/s.
        let small = [image(1000, 1000, Mono8); 4];
        full.check(&small, 1630.0).unwrap();
        assert_eq!(
            full.check(&small, 1631.0).unwrap_err().to_string(),
            "all cameras together send 6524 MB/s at 1631 Hz, but the frame grabber passes on at \
             most 6520 MB/s over PCIe 8 GT/s x8, which is enough for about 1630.0 Hz. A \
             smaller readout region allows more"
        );
        // Half the lanes, and a speed with another line code.
        for (slower, highest_hz) in [(link(8.0, 4), 815.0), (link(5.0, 8), 827.7)] {
            let connection = connected(slower);
            connection.check(&small, highest_hz).unwrap();
            let error = connection.check(&small, highest_hz + 0.5).unwrap_err();
            let warning = connection.warning().unwrap();
            assert!(warning.contains(&format!("PCIe {slower}, but supports 8 GT/s x8")));
            assert!(error.to_string().ends_with(&warning), "{error}");
        }
    }

    #[test]
    fn the_connection_is_read_as_the_kernel_writes_it() {
        let device = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| fs::write(device.path().join(name), text).unwrap();
        assert!(BoardConnection::read_from(device.path()).is_err());
        write("current_link_speed", "5.0 GT/s PCIe\n");
        write("current_link_width", "4\n");
        write("max_link_speed", "8.0 GT/s PCIe\n");
        write("max_link_width", "8\n");
        let connection = BoardConnection::read_from(device.path()).unwrap();
        assert_eq!(connection.current.to_string(), "5 GT/s x4");
        assert_eq!(connection.highest.unwrap().to_string(), "8 GT/s x8");
        write("current_link_speed", "Unknown\n");
        let error = BoardConnection::read_from(device.path()).unwrap_err();
        assert_eq!(error.to_string(), "current_link_speed is \"Unknown\"");
    }

    #[test]
    fn the_negotiated_link_limits_the_rate_even_if_the_maximum_is_unknown() {
        for (name, value) in [
            ("max_link_speed", "8.0 GT/s PCIe\n"),
            ("max_link_width", "8\n"),
        ] {
            let device = tempfile::tempdir().unwrap();
            let write = |name: &str, text: &str| fs::write(device.path().join(name), text).unwrap();
            write("current_link_speed", "8.0 GT/s PCIe\n");
            write("current_link_width", "1\n");
            write(name, value);
            let connection = BoardConnection::read_from(device.path()).unwrap();
            let warning = connection.warning().unwrap();
            assert!(
                warning.contains("PCIe 8 GT/s x1") && warning.contains("unknown"),
                "{warning}"
            );

            // One of eight lanes carries 815 MB/s.
            let images = [image(1000, 1000, Mono8); 2];
            connection.check(&images, 407.5).unwrap();
            let error = connection.check(&images, 408.0).unwrap_err();
            assert!(error.to_string().contains("at most 815 MB/s"), "{error}");
        }
    }

    #[test]
    fn a_shorter_exposure_also_needs_a_fast_enough_connection() {
        // At 300 Hz there are 3316.7 us available. Both transfers are
        // faster than the sensor, but only one fits in that time.
        for (link_us, helps) in [(3330.0, false), (3310.0, true)] {
            let limits = CameraLimits {
                sensor_hz: 1e6 / 3363.0,
                link_hz: 1e6 / link_us,
                exposure_us: 3100.0,
                readout_us: 1754.0,
            };
            let text = limits.check(Camera3, 300.0).unwrap_err().to_string();
            assert_eq!(text.contains("or an exposure"), helps, "{text}");
            if helps {
                assert!(text.contains("at most 3053 us at 300 Hz"), "{text}");
            }
        }
    }

    #[test]
    fn the_rate_stays_below_the_limits_of_the_camera_by_a_margin() {
        // As measured: both rates are the same, and the shortest period is 263 us longer
        // than a long exposure.
        let reported = |exposure_us: f64, readout_us: f64| {
            let highest_hz = 1e6 / (exposure_us + 263.0).max(readout_us);
            CameraLimits {
                sensor_hz: highest_hz,
                link_hz: highest_hz,
                exposure_us,
                readout_us,
            }
        };
        let limits = reported(4500.0, 4680.0);
        limits.check(Camera3, 208.0).unwrap();
        assert_eq!(
            limits.check(Camera3, 210.0).unwrap_err().to_string(),
            "camera3 cannot deliver 210 Hz: it reports at most 209.95 Hz with an exposure of \
             4500 us, a readout of 4680 us and the other applied settings. With a margin of 0.5 % \
             it allows at most 208.90 Hz, or an exposure of at most 4475 us at 210 Hz"
        );
        reported(4475.0, 4680.0).check(Camera3, 210.0).unwrap();
        assert!(reported(4476.0, 4680.0).check(Camera3, 210.0).is_err());

        // No exposure is short enough for a longer readout, or for a connection that
        // is slower than the sensor.
        let slow_link = CameraLimits {
            link_hz: 200.0,
            ..reported(4400.0, 4000.0)
        };
        for limits in [
            reported(1000.0, 6875.0),
            reported(4700.0, 4800.0),
            slow_link,
        ] {
            let text = limits.check(Camera3, 210.0).unwrap_err().to_string();
            assert!(!text.contains("or an exposure"), "{text}");
            let advice = " Hz. A smaller readout region or a pixel format with fewer bits can \
                          allow more";
            assert!(text.ends_with(advice), "{text}");
        }
        assert!(slow_link.check(Camera3, 199.5).is_err());
        slow_link.check(Camera3, 199.0).unwrap();
    }
}
