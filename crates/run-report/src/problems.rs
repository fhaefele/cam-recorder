//! What is wrong with a run, in the order in which it was found.

/// Every file and every request keeps its state, however many there are. Only
/// the sentences about them are limited.
const MAX_SENTENCES: usize = 256;
const MAX_CHARACTERS: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    /// Something is damaged, missing or contradicts something else.
    Error,
    /// Nothing contradicts anything, but only this report says that a recording
    /// may be wrong or is not there. It is shown as an error.
    Unmarked,
    /// Something is not known, so the run is not complete.
    Warning,
    /// Known to be harmless, but worth knowing. It is shown as a warning.
    Note,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Problems {
    pub(crate) errors: Sentences,
    pub(crate) warnings: Sentences,
    /// Whether there was a [`Severity::Error`].
    pub(crate) has_contradiction: bool,
    /// Whether there was a [`Severity::Warning`].
    pub(crate) has_doubt: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sentences {
    pub(crate) kept: Vec<String>,
    pub(crate) omitted: u64,
}

impl Problems {
    pub(crate) fn add(&mut self, severity: Severity, sentence: impl Into<String>) {
        self.has_contradiction |= severity == Severity::Error;
        self.has_doubt |= severity == Severity::Warning;
        let sentences = match severity {
            Severity::Error | Severity::Unmarked => &mut self.errors,
            Severity::Warning | Severity::Note => &mut self.warnings,
        };
        if sentences.kept.len() == MAX_SENTENCES {
            sentences.omitted += 1;
            return;
        }
        sentences.kept.push(shortened(sentence.into()));
    }

    pub(crate) fn error(&mut self, sentence: impl Into<String>) {
        self.add(Severity::Error, sentence);
    }

    pub(crate) fn warning(&mut self, sentence: impl Into<String>) {
        self.add(Severity::Warning, sentence);
    }
}

/// A count with the form of its word that fits.
pub(crate) fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A shortened text is a copy, because the original would keep all its memory.
pub(crate) fn shortened(text: String) -> String {
    match text.char_indices().nth(MAX_CHARACTERS) {
        Some((end, _)) => [&text[..end], "…"].concat(),
        None => text,
    }
}
