use std::{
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
