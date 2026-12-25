use std::fmt;

/// The random identity of one recorder run, shown as 32 hexadecimal digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunId([u8; 16]);

impl RunId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", u128::from_be_bytes(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_zeros_are_shown() {
        let mut bytes = [0; 16];
        bytes[1] = 0x0a;
        bytes[15] = 0xf1;
        assert_eq!(
            RunId::from_bytes(bytes).to_string(),
            "000a00000000000000000000000000f1"
        );
    }
}
