use std::fmt;

/// The rectangle of sensor pixels that a camera reads out.
///
/// It is always replaced as a whole. The width and height are not zero, and
/// every number fits the signed 64-bit integers of TOML and HDF5.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadoutRegion {
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

impl ReadoutRegion {
    const LARGEST: u64 = i64::MAX as u64;

    pub fn new(x: u64, y: u64, width: u64, height: u64) -> Result<Self, InvalidReadoutRegion> {
        let valid = width > 0
            && height > 0
            && [x, y, width, height]
                .into_iter()
                .all(|value| value <= Self::LARGEST);
        if valid {
            Ok(Self {
                x,
                y,
                width,
                height,
            })
        } else {
            Err(InvalidReadoutRegion([x, y, width, height]))
        }
    }

    pub const fn x(self) -> u64 {
        self.x
    }

    pub const fn y(self) -> u64 {
        self.y
    }

    pub const fn width(self) -> u64 {
        self.width
    }

    pub const fn height(self) -> u64 {
        self.height
    }

    /// The order used in session files: x, y, width, height.
    pub const fn to_array(self) -> [u64; 4] {
        [self.x, self.y, self.width, self.height]
    }
}

/// The rejected x, y, width and height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidReadoutRegion(pub [u64; 4]);

impl fmt::Display for InvalidReadoutRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid readout region [x, y, width, height] = {:?}, \
             width and height must be positive and all values below 2^63",
            self.0
        )
    }
}

impl std::error::Error for InvalidReadoutRegion {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_unstorable_regions_do_not_exist() {
        let beyond = 1 << 63;
        for [x, y, width, height] in [
            [3, 5, 0, 7],
            [3, 5, 7, 0],
            [beyond, 5, 7, 9],
            [3, 5, 7, beyond],
        ] {
            assert_eq!(
                ReadoutRegion::new(x, y, width, height),
                Err(InvalidReadoutRegion([x, y, width, height]))
            );
        }
        assert_eq!(
            ReadoutRegion::new(3, 5, 7, beyond - 1).map(ReadoutRegion::to_array),
            Ok([3, 5, 7, beyond - 1])
        );
    }
}
