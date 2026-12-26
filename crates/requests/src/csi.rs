//! Control sequences of a terminal, taken from bytes that arrive in any pieces.

const MAX_PARAMETER_BYTES: usize = 64;

/// A complete sequence `ESC [ parameters last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Csi<'a> {
    /// Everything between the bracket and the last byte.
    pub parameters: &'a [u8],
    pub last: u8,
}

/// Finds control sequences and skips everything else.
#[derive(Debug)]
pub struct CsiReader {
    state: State,
    parameters: [u8; MAX_PARAMETER_BYTES],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Text,
    Escape,
    /// The number of bytes after the bracket, which may exceed the buffer.
    Parameters(usize),
}

impl CsiReader {
    pub const fn new() -> Self {
        Self {
            state: State::Text,
            parameters: [0; MAX_PARAMETER_BYTES],
        }
    }

    /// Whether the last byte did not belong to a sequence that may still go on.
    pub fn is_between_sequences(&self) -> bool {
        self.state == State::Text
    }

    /// Returns the sequence that `byte` completes.
    pub fn feed(&mut self, byte: u8) -> Option<Csi<'_>> {
        const ESCAPE: u8 = 0x1b;
        self.state = match (self.state, byte) {
            (_, ESCAPE) => State::Escape,
            (State::Escape, b'[') => State::Parameters(0),
            (State::Parameters(length), 0x20..=0x3f) => {
                if let Some(slot) = self.parameters.get_mut(length) {
                    *slot = byte;
                }
                State::Parameters(length.saturating_add(1))
            }
            (State::Parameters(length), 0x40..=0x7e) => {
                self.state = State::Text;
                // A sequence that is too long is not one we know.
                return self.parameters.get(..length).map(|parameters| Csi {
                    parameters,
                    last: byte,
                });
            }
            _ => State::Text,
        };
        None
    }
}

/// A decimal number without a sign.
pub fn number(digits: &[u8]) -> Option<u32> {
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}
