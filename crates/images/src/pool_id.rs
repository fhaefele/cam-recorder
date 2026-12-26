use std::{fmt, io};

use rustix::{
    io::retry_on_intr,
    rand::{GetRandomFlags, getrandom},
};

/// Tells one pool from all others, also from those of other recorder processes.
///
/// It is a random number, because a restarted recorder does not know which
/// numbers the previous one used. Identifiers have no order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PoolId(u128);

impl PoolId {
    pub(crate) fn random() -> io::Result<Self> {
        let mut bytes = [0; size_of::<u128>()];
        let filled = retry_on_intr(|| getrandom(&mut bytes, GetRandomFlags::empty()))?;
        if filled != bytes.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Self(u128::from_le_bytes(bytes)))
    }

    pub(crate) const fn from_bits(bits: u128) -> Self {
        Self(bits)
    }

    pub(crate) const fn to_bits(self) -> u128 {
        self.0
    }
}

impl fmt::Display for PoolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}
