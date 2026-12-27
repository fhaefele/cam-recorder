use cam_recorder_recording::stored_text::storable;
use std::{
    borrow::Cow,
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
};

const MAX_CHARACTERS: usize = 2048;

/// The beginning of a text from a file, which can be longer than it is worth
/// keeping. Two excerpts are equal only if the whole texts are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Excerpt {
    shown: String,
    bytes: usize,
    hash: u64,
}

impl Excerpt {
    pub fn new(text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            shown: text.chars().take(MAX_CHARACTERS).collect(),
            bytes: text.len(),
            hash: hasher.finish(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.shown
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.shown.len() + size_of::<Self>()
    }
}

/// A text from the log that a recording repeats. The writer can have shortened it
/// there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoggedText {
    pub(crate) told: Excerpt,
    /// If the file does not have the whole text.
    shortened: Option<Excerpt>,
}

impl LoggedText {
    pub(crate) fn whole(text: &str) -> Self {
        Self {
            told: Excerpt::new(text),
            shortened: None,
        }
    }

    /// The writer stores at most so many bytes of it.
    pub(crate) fn with_limit(text: &str, limit: usize) -> Self {
        let shortened = match storable(text, limit) {
            Cow::Borrowed(_) => None,
            Cow::Owned(shortened) => Some(Excerpt::new(&shortened)),
        };
        Self {
            told: Excerpt::new(text),
            shortened,
        }
    }

    /// What the file has if `stored` is a form of this text.
    pub(crate) fn as_in(&self, stored: Option<&Excerpt>) -> &Excerpt {
        let shortened = self.shortened.as_ref();
        shortened
            .filter(|_| shortened == stored)
            .unwrap_or(&self.told)
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.told.held_bytes() + self.shortened.as_ref().map_or(0, Excerpt::held_bytes)
    }
}

impl fmt::Display for LoggedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.told.fmt(f)
    }
}

impl fmt::Display for Excerpt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)?;
        if self.shown.len() < self.bytes {
            write!(f, "… ({} bytes)", self.bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_that_differ_after_the_part_that_is_kept_are_not_equal() {
        let long = "ä".repeat(5000);
        let [a, b] = ["a", "b"].map(|end| Excerpt::new(&format!("{long}{end}")));
        assert_eq!(a.as_str(), b.as_str());
        assert_ne!(a, b);
        assert_eq!(a, Excerpt::new(&format!("{long}a")));
        assert_eq!(
            a.to_string(),
            format!("{}… (10001 bytes)", "ä".repeat(2048))
        );
    }
}
