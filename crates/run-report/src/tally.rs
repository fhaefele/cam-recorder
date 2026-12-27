//! Counts words from a file without trusting how many there are.

use std::collections::BTreeMap;

/// A log can be damaged in every line, and each line can have a word of its own.
const MAX_WORDS: usize = 64;
const MAX_CHARACTERS: usize = 512;
/// The key for all words that have none of their own. A word can be this one.
pub(crate) const OTHERS: &str = "others";

/// How often each word was seen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    counts: BTreeMap<String, u64>,
    others: u64,
}

impl Tally {
    pub(crate) fn add(&mut self, word: &str) {
        if let Some(count) = self.counts.get_mut(word) {
            *count += 1;
        } else if self.counts.len() < MAX_WORDS && word.len() <= MAX_CHARACTERS && word != OTHERS {
            self.counts.insert(word.into(), 1);
        } else {
            self.others += 1;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, u64)> {
        self.counts
            .iter()
            .map(|(word, &count)| (word.as_str(), count))
    }

    pub fn get(&self, word: &str) -> u64 {
        self.counts.get(word).copied().unwrap_or_default()
    }

    /// Those that came after the first 64 different words, are very long or are
    /// the word `others` itself.
    pub fn others(&self) -> u64 {
        self.others
    }

    pub fn total(&self) -> u64 {
        self.counts.values().sum::<u64>() + self.others
    }
}
