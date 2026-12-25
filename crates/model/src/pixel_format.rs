use std::{fmt, str::FromStr};

/// How one camera stores its samples. New sessions use one format for the whole
/// camera group, but older recordings may mix them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Mono8,
    Mono10,
    Mono12,
}

impl PixelFormat {
    pub const ALL: [Self; 3] = [Self::Mono8, Self::Mono10, Self::Mono12];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Mono8 => "Mono8",
            Self::Mono10 => "Mono10",
            Self::Mono12 => "Mono12",
        }
    }

    /// Bits that carry image information.
    pub const fn significant_bits(self) -> u32 {
        match self {
            Self::Mono8 => 8,
            Self::Mono10 => 10,
            Self::Mono12 => 12,
        }
    }

    /// Bytes one sample occupies in memory and in a recording. Samples wider
    /// than a byte are right-aligned in 16 bits.
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Mono8 => 1,
            Self::Mono10 | Self::Mono12 => 2,
        }
    }

    pub const fn max_sample(self) -> u16 {
        (1 << self.significant_bits()) - 1
    }
}

impl fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownPixelFormat(pub String);

impl fmt::Display for UnknownPixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown pixel format {:?}, expected Mono8, Mono10 or Mono12",
            self.0
        )
    }
}

impl std::error::Error for UnknownPixelFormat {}

impl FromStr for PixelFormat {
    type Err = UnknownPixelFormat;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|format| format.name() == name)
            .ok_or_else(|| UnknownPixelFormat(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_layout_matches_each_format() {
        let layout = PixelFormat::ALL.map(|f| (f.name(), f.bytes_per_sample(), f.max_sample()));
        assert_eq!(
            layout,
            [("Mono8", 1, 255), ("Mono10", 2, 1023), ("Mono12", 2, 4095)]
        );
    }

    #[test]
    fn only_exact_names_are_accepted() {
        assert_eq!("Mono12".parse(), Ok(PixelFormat::Mono12));
        for name in ["mono8", "Mono12p", "Mono16", " Mono8", ""] {
            assert_eq!(
                name.parse::<PixelFormat>(),
                Err(UnknownPixelFormat(name.to_owned()))
            );
        }
    }
}
