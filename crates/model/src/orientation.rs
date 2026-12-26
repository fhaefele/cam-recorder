use std::fmt;

/// How far the stored image is already turned counter-clockwise.
///
/// This follows from the mounting of the camera. Stored samples are never
/// turned. A viewer shows the image upright by turning it clockwise by the same
/// angle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Orientation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Orientation {
    pub const ALL: [Self; 4] = [Self::Deg0, Self::Deg90, Self::Deg180, Self::Deg270];

    pub const fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnsupportedOrientation(pub i64);

impl fmt::Display for UnsupportedOrientation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported orientation of {} degrees, expected 0, 90, 180 or 270",
            self.0
        )
    }
}

impl std::error::Error for UnsupportedOrientation {}

impl TryFrom<i64> for Orientation {
    type Error = UnsupportedOrientation;

    fn try_from(degrees: i64) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|orientation| i64::from(orientation.degrees()) == degrees)
            .ok_or(UnsupportedOrientation(degrees))
    }
}
