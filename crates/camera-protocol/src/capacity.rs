//! What the cameras and their connections to the computer can deliver.
//!
//! A check of a session can use this without cameras. Open cameras report
//! [`CameraLimits`], which are more exact than [`check_camera_link`].

use std::{fmt, fs, io, path::Path};

use cam_recorder_images::ImageShape;
use cam_recorder_model::CameraName;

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
    /// The highest rate for a recording.
    pub fn highest_rate_hz(&self) -> f64 {
        self.sensor_hz.min(self.link_hz) / (1.0 + RATE_MARGIN)
    }

    pub fn check(&self, camera: CameraName, frame_rate_hz: f64) -> Result<(), TooMuchData> {
        let highest_hz = self.highest_rate_hz();
        if frame_rate_hz <= highest_hz {
            return Ok(());
        }
        let with_margin_hz = frame_rate_hz * (1.0 + RATE_MARGIN);
        let sensor_is_slow = with_margin_hz > self.sensor_hz;
        let link_is_slow = with_margin_hz > self.link_hz;
        let mut reasons = Vec::new();
        if sensor_is_slow {
            reasons.push(format!(
                "its sensor reaches {:.2} Hz with an exposure of {} us and a readout of {} us",
                self.sensor_hz, self.exposure_us, self.readout_us
            ));
        }
        if link_is_slow {
            reasons.push(format!(
                "its connection to the frame grabber carries {:.2} Hz",
                self.link_hz
            ));
        }
        let mut advice = format!("at most {:.2} Hz", round_down(highest_hz, 100.0));
        // The shortest distance follows a long exposure one to one, but a readout that
        // takes too long stays.
        let period_us = 1e6 / with_margin_hz;
        let exposure_us = self.exposure_us - (1e6 / self.sensor_hz - period_us);
        if !link_is_slow && period_us > self.readout_us && exposure_us >= 1.0 {
            advice += &format!(
                ", or an exposure of at most {} us at {frame_rate_hz} Hz",
                exposure_us.floor()
            );
        }
        Err(TooMuchData(format!(
            "{camera} cannot deliver {frame_rate_hz} Hz with the applied settings: {}. With a \
             margin of {} % it allows {advice}",
            reasons.join(", and "),
            RATE_MARGIN * 100.0,
        )))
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
    /// What the board supports.
    pub highest: PciLink,
}

impl BoardConnection {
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
            highest: link("max")?,
        })
    }

    /// A text about a connection that is slower than the board allows.
    pub fn warning(&self) -> Option<String> {
        let Self { current, highest } = self;
        (current.bytes_per_s() < highest.bytes_per_s()).then(|| {
            format!(
                "the frame grabber is connected with PCIe {current}, but supports {highest}, \
                 check its slot and the settings of the computer"
            )
        })
    }

    /// Refuses images that together need more than the board can pass on.
    pub fn check(
        &self,
        images: impl IntoIterator<Item = ImageShape>,
        frame_rate_hz: f64,
    ) -> Result<(), TooMuchData> {
        let bytes: f64 = images.into_iter().map(|shape| shape.bytes() as f64).sum();
        let needed = bytes * frame_rate_hz;
        let possible = self.current.image_bytes_per_s();
        if needed <= possible {
            return Ok(());
        }
        let mut text = format!(
            "all cameras together send {:.0} MB/s at {frame_rate_hz} Hz, but the frame grabber \
             passes on at most {:.0} MB/s over PCIe {}, which is enough for {:.1} Hz",
            needed / 1e6,
            possible / 1e6,
            self.current,
            round_down(possible / bytes, 10.0),
        );
        if let Some(warning) = self.warning() {
            text = format!("{text}; {warning}");
        }
        Err(TooMuchData(text))
    }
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
    // Cameras send the bits of a sample without gaps.
    let format = image.format();
    let samples = image.width() * image.height();
    let bits = samples as f64 * f64::from(format.significant_bits());
    let needed = bits * frame_rate_hz;
    if needed <= CAMERA_LINK_BITS_PER_S {
        return Ok(());
    }
    Err(TooMuchData(format!(
        "{camera} sends {:.1} Gbit/s at {frame_rate_hz} Hz, but its CXP-12 connection carries at \
         most {:.0} Gbit/s, which is enough for {:.1} Hz",
        needed / 1e9,
        CAMERA_LINK_BITS_PER_S / 1e9,
        round_down(CAMERA_LINK_BITS_PER_S / bits, 10.0),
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
    use cam_recorder_model::{CameraName::Camera3, PixelFormat, PixelFormat::*, ReadoutRegion};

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
             Gbit/s, which is enough for 166.2 Hz"
        );
    }

    #[test]
    fn all_cameras_share_the_connection_to_the_computer() {
        let link = |gigatransfers_per_s, lanes| PciLink {
            gigatransfers_per_s,
            lanes,
        };
        let highest = link(8.0, 8);
        let connected = |current| BoardConnection { current, highest };
        let full = connected(highest);
        assert_eq!(full.warning(), None);
        full.check([image(2448, 2048, Mono8); 4], 210.0).unwrap();
        full.check([image(2048, 1536, Mono12); 4], 200.0).unwrap();
        // 1000 x 1000 x 4 bytes at 1630 Hz are 6520 MB/s.
        let small = [image(1000, 1000, Mono8); 4];
        full.check(small, 1630.0).unwrap();
        assert_eq!(
            full.check(small, 1631.0).unwrap_err().to_string(),
            "all cameras together send 6524 MB/s at 1631 Hz, but the frame grabber passes on at \
             most 6520 MB/s over PCIe 8 GT/s x8, which is enough for 1630.0 Hz"
        );
        // Half the lanes, and a speed with another line code.
        for (slower, highest_hz) in [(link(8.0, 4), 815.0), (link(5.0, 8), 827.7)] {
            let connection = connected(slower);
            connection.check(small, highest_hz).unwrap();
            let error = connection.check(small, highest_hz + 0.5).unwrap_err();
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
        assert_eq!(connection.highest.to_string(), "8 GT/s x8");
        write("current_link_speed", "Unknown\n");
        let error = BoardConnection::read_from(device.path()).unwrap_err();
        assert_eq!(error.to_string(), "current_link_speed is \"Unknown\"");
    }

    #[test]
    fn the_rate_stays_below_the_limits_of_the_camera_by_a_margin() {
        // Exposure and 50 us more until the next one.
        let limits = CameraLimits {
            sensor_hz: 200.0,
            link_hz: 240.0,
            exposure_us: 4950.0,
            readout_us: 4100.0,
        };
        limits.check(Camera3, 199.0).unwrap();
        assert_eq!(
            limits.check(Camera3, 200.0).unwrap_err().to_string(),
            "camera3 cannot deliver 200 Hz with the applied settings: its sensor reaches 200.00 \
             Hz with an exposure of 4950 us and a readout of 4100 us. With a margin of 0.5 % it \
             allows at most 199.00 Hz, or an exposure of at most 4925 us at 200 Hz"
        );
        // This exposure works, if the camera behaves like that.
        let shorter = CameraLimits {
            sensor_hz: 1e6 / 4975.0,
            exposure_us: 4925.0,
            ..limits
        };
        shorter.check(Camera3, 200.0).unwrap();

        // No exposure is short enough for the readout or for the link.
        for (rate_hz, names_link) in [(243.0, true), (239.5, true), (230.0, false)] {
            let limits = CameraLimits {
                readout_us: 4400.0,
                ..limits
            };
            let text = limits.check(Camera3, rate_hz).unwrap_err().to_string();
            assert!(!text.contains("or an exposure"), "{text}");
            assert_eq!(text.contains("frame grabber carries 240.00 Hz"), names_link);
        }
    }
}
