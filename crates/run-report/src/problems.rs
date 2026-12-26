//! What is wrong with a run, in the order in which it was found.

/// Every file and every request keeps its state, however many there are. Only
/// the sentences about them are limited.
const MAX_SENTENCES: usize = 256;
const MAX_CHARACTERS: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    /// Something is damaged, missing or contradicts something else.
    Error,
    /// Something is not known, or worth knowing.
    Warning,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Problems {
    pub(crate) errors: Sentences,
    pub(crate) warnings: Sentences,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sentences {
    pub(crate) kept: Vec<String>,
    pub(crate) omitted: u64,
}

impl Problems {
    pub(crate) fn add(&mut self, severity: Severity, sentence: impl Into<String>) {
        let sentences = match severity {
            Severity::Error => &mut self.errors,
            Severity::Warning => &mut self.warnings,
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

pub(crate) fn shortened(mut text: String) -> String {
    if let Some((end, _)) = text.char_indices().nth(MAX_CHARACTERS) {
        text.truncate(end);
        text.push('…');
    }
    text
}
