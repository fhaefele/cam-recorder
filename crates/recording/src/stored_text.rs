//! Limits of the texts that come up during a session.
//!
//! A long or strange message must not cost the recording, so such texts are cut
//! or changed once, before anything is written or compared. The log of a session
//! can have the whole text. Whoever compares it with a file needs the same rule.

use std::borrow::Cow;

/// In the file format that all readers know, an attribute with its name and
/// type has to fit into 64 KiB.
pub const MAX_ATTRIBUTE_BYTES: usize = 64_000;
/// The same for the reason why a capture ended early. The HDF5 library moves this
/// text when it changes the completion state. A longer one could reach into
/// another page, and the writer refuses such a change.
pub const MAX_CAUSE_BYTES: usize = 500;

const CUT: &str = " [cut]";

/// The text without zero bytes, which end a stored text, and with at most
/// `limit` bytes.
pub fn storable(text: &str, limit: usize) -> Cow<'_, str> {
    if text.len() <= limit && !text.contains('\0') {
        return text.into();
    }
    // The replacement is longer than the zero byte, so it has to come first.
    let mut text = text.replace('\0', "\u{fffd}");
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit - CUT.len()));
        text += CUT;
    }
    text.into()
}

/// Why a capture ended early. Readers take a recording without a reason for
/// one that did not end early.
pub fn storable_cause(cause: &str, limit: usize) -> Cow<'_, str> {
    if cause.trim().is_empty() {
        return "unknown reason".into();
    }
    storable(cause, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_long_texts_and_zero_bytes_are_changed() {
        assert_eq!(storable("kälte", 6), "kälte");
        assert_eq!(storable("a\0b\0", 10), "a\u{fffd}b\u{fffd}");
        assert_eq!(storable("ääääää", 11), "ää [cut]");
        assert_eq!(storable(&"x".repeat(12), 11), "xxxxx [cut]");
    }
}
